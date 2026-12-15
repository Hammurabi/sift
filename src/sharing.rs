//! Factor repeated spans of body tokens into virtual postings. Virtual IDs start
//! immediately above real segment ordinals. The lexicon always stores real DF.
//! Offsets are relative only inside the virtual posting. Placements are shared
//! across all terms of the chunk and expanded before matching or compaction.
use crate::{lexicon, posting::{self, Posting}, routing};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};
use std::{cell::{OnceCell,RefCell},rc::Rc};

#[path = "ordering.rs"]
mod ordering;
#[path = "forward.rs"]
pub(crate) mod forward;

const DOCS: usize = 65_536;
const TOKENS: usize = 4 * 1024 * 1024;
const MIN: usize = 32;
const MAX: usize = 256;
const MAX_REFS: usize = TOKENS / MIN;
const STAGING: usize = 32 * 1024 * 1024;
const TAG: usize = 16;

#[derive(Debug, PartialEq, Eq)]
struct Chunk {
    len: u32,
    placements: Vec<(u32,u32)>,
}

#[derive(Default)]
struct Corpus {
    base: Vec<usize>,
    tokens: Vec<u32>,
    term: u32,
}

impl Corpus {
    fn new(lengths: &[u32]) -> Self {
        let mut base = vec![0];
        for &n in lengths { base.push(base.last().unwrap() + n as usize); }
        Self { tokens: vec![0; *base.last().unwrap()], base, term: 0 }
    }

    fn record(&mut self, posts: &[Posting]) -> Result<()> {
        self.term += 1;
        for p in posts {
            let d = p.doc as usize;
            let body = &mut self.tokens[self.base[d]..self.base[d+1]];
            for &pos in &p.positions {
                if pos >> 30 != 0 { break; }
                let slot = body.get_mut(pos as usize).context("body offset outside document")?;
                ensure!(*slot == 0, "two terms at a body position");
                *slot = self.term;
            }
        }
        Ok(())
    }

    fn slice(&self, doc: u32, offset: u32, n: u32) -> &[u32] {
        let start = self.base[doc as usize] + offset as usize;
        &self.tokens[start..start+n as usize]
    }

    fn groups(&self) -> Vec<Chunk> {
        // Shifting by two forgets the prefix after 16 tokens. A small edit
        // can move the next boundary but distant equal text realigns.
        let mut spans = Vec::with_capacity(self.tokens.len()/80);
        for (doc,pair) in self.base.windows(2).enumerate() {
            let row = &self.tokens[pair[0]..pair[1]];
            let (mut start,mut roll) = (0,0u32);
            for (i,&term) in row.iter().enumerate() {
                if term == 0 { break; }
                let hash = term.wrapping_mul(0x9e37_79b9);
                roll = (roll << 2).wrapping_add(hash ^ (hash >> 16));
                let n = i+1-start;
                if n>=MIN && (roll>>26==0 || n==MAX || row.get(i+1).copied().unwrap_or(0)==0) {
                    // Hash is only a partition key. The token sequence is
                    // always compared in full before any positions are shared.
                    let key = row[start..=i].iter().fold(0u64, |h,&v|
                        h.wrapping_mul(0x9e37_79b1_85eb_ca87).wrapping_add(u64::from(v)));
                    spans.push((key,n as u32,doc as u32,start as u32));
                    start = i+1;
                }
            }
        }
        spans.sort_unstable();
        let mut groups = Vec::new();
        let mut i=0;
        while i<spans.len() {
            let (key,len,d,p) = spans[i];
            let mut end = i+1;
            while end<spans.len() && spans[end].0==key && spans[end].1==len { end+=1; }
            if end-i>=3 && spans[end-1].2!=d {
                let original = self.slice(d,p,len);
                let placements:Vec<_> = spans[i..end].iter()
                    .filter(|&&(_,_,doc,pos)| self.slice(doc,pos,len)==original)
                    .map(|&(_,_,doc,pos)| (doc,pos)).collect();
                if placements.len()>=3 && placements.last().unwrap().0!=d {
                    groups.push(Chunk {len,placements});
                }
            }
            i=end;
        }
        groups.sort_unstable_by_key(|g| std::cmp::Reverse((g.placements.len()-1)*g.len as usize));
        groups.truncate(DOCS-(self.base.len()-1));
        groups.sort_unstable_by_key(|g| g.placements[0]);
        groups
    }
}

fn put(raw: &mut Vec<u8>, n:u32) { raw.extend_from_slice(&n.to_le_bytes()); }

fn encode(groups:&[Chunk]) -> Result<Vec<u8>> {
    let mut raw=Vec::new();
    for g in groups {
        put(&mut raw,g.len);
        put(&mut raw,g.placements.len() as u32);
        for &(doc,pos) in &g.placements { put(&mut raw,doc); put(&mut raw,pos); }
    }
    let mut data=zstd::bulk::compress(&raw,5)?;
    let tag=blake3::hash(&data);
    data.extend_from_slice(&tag.as_bytes()[..TAG]);
    Ok(data)
}

fn decode(bytes:&[u8], docs:usize) -> Result<Vec<Chunk>> {
    ensure!(bytes.len()>TAG && docs<=DOCS,"bad sharing header");
    let (frame,tag)=bytes.split_at(bytes.len()-TAG);
    ensure!(&blake3::hash(frame).as_bytes()[..TAG]==tag,"bad sharing checksum");
    let raw=zstd::bulk::decompress(frame,16*MAX_REFS)?;
    ensure!(raw.len()%8==0 && !raw.is_empty(),"bad sharing table");
    let mut words=raw.chunks_exact(4).map(|w|u32::from_le_bytes(w.try_into().unwrap()));
    let mut result=Vec::new();
    let mut used=0usize;
    while let Some(len)=words.next() {
        let n=words.next().context("truncated placement list")? as usize;
        ensure!((MIN..=MAX).contains(&(len as usize)) && n>=3 && n<=MAX_REFS &&
                words.len()>=2*n && result.len()<DOCS-docs,"invalid sharing bounds");
        used+=n*len as usize;
        ensure!(used<=TOKENS,"excessive sharing expansion");
        let mut placements=Vec::with_capacity(n);
        for _ in 0..n {
            let pair=(words.next().unwrap(),words.next().unwrap());
            ensure!((pair.0 as usize)<docs && pair.1 as usize+len as usize<=TOKENS &&
                    placements.last().is_none_or(|&prev|prev<pair),"invalid placement");
            placements.push(pair);
        }
        result.push(Chunk{len,placements});
    }
    Ok(result)
}

// A document can contain the same chunk more than once. Retain only the
// first copy, moving it to a virtual ordinal after the real documents.
struct Plan {
    terms: Vec<bool>,
    spans: Vec<Vec<(u32,u32,u32,bool)>>,
}

impl Plan {
    fn new(corpus:&Corpus, groups:&[Chunk]) -> Self {
        let mut terms=vec![false;corpus.term as usize+1];
        let docs=corpus.base.len()-1;
        let mut spans=vec![Vec::new();docs];
        for (i,g) in groups.iter().enumerate() {
            let (d,p)=g.placements[0];
            for &id in corpus.slice(d,p,g.len) { terms[id as usize]=true; }
            for (j,&(doc,offset)) in g.placements.iter().enumerate() {
                spans[doc as usize].push((offset,offset+g.len,(docs+i) as u32,j==0));
            }
        }
        for row in &mut spans { row.sort_unstable(); }
        Self {terms,spans}
    }

    fn factor(&self, data:&[u8])->Result<Vec<u8>> {
        let mut posts=posting::decode(data,self.spans.len())?;
        let mut shared:Vec<Posting>=Vec::new();
        for post in &mut posts {
            let spans=&self.spans[post.doc as usize];
            if spans.is_empty() { continue; }
            post.positions.retain(|&pos| {
                let i=spans.partition_point(|s|s.1<=pos);
                let Some(&(start,_,doc,first))=spans.get(i) else {return true;};
                if pos<start {return true;}
                if first {
                    if shared.last().is_none_or(|p|p.doc!=doc) {
                        shared.push(Posting{doc,positions:Vec::new()});
                    }
                    shared.last_mut().unwrap().positions.push(pos-start);
                }
                false
            });
        }
        posts.retain(|p|!p.positions.is_empty());
        posts.append(&mut shared);
        posting::encode(&posts)
    }
}

// Private in-memory tape of the already encoded lists. No WET bytes, input
// strings or scratch files survive publication. Oversize runs stream directly.
#[derive(Default)]
struct Tape(Vec<u8>);

impl Tape {
    fn push(&mut self, term:&str, df:u32, bytes:&[u8]) {
        put(&mut self.0,term.len() as u32);
        put(&mut self.0,df);
        put(&mut self.0,bytes.len() as u32);
        self.0.extend_from_slice(term.as_bytes());
        self.0.extend_from_slice(bytes);
    }

    fn visit(&self, mut visitor:impl FnMut(usize,&str,u32,&[u8])->Result<()>) -> Result<()> {
        let mut tape=self.0.as_slice();
        let mut id=0;
        while !tape.is_empty() {
            let n=u32::from_le_bytes(tape[..4].try_into()?) as usize;
            let df=u32::from_le_bytes(tape[4..8].try_into()?);
            let k=u32::from_le_bytes(tape[8..12].try_into()?) as usize;
            tape=&tape[12..];
            id+=1;
            visitor(id,std::str::from_utf8(&tape[..n])?,df,&tape[n..n+k])?;
            tape=&tape[n+k..];
        }
        Ok(())
    }
}

pub(crate) struct Builder<'a> {
    db:&'a Connection,
    seg:i64,
    lengths:Vec<u32>,
    staging_limit:usize,
    index:lexicon::Builder<'a>,
    routes:routing::Builder,
    staging:Option<(Corpus,Tape)>,
}

impl<'a> Builder<'a> {
    pub(crate) fn new(db:&'a Connection,seg:i64,lengths:&[u32])->Result<Self> {
        let staging_limit=crate::memory::tape_bytes().min(STAGING);
        // The staging tape is bounded separately. Don't allocate the
        // entire token tensor when a low-memory budget cannot support it.
        let tokens=lengths.iter().map(|&n|n as usize).sum::<usize>();
        let eligible=(3..=DOCS).contains(&lengths.len()) &&
            staging_limit>0 && tokens>=2048 &&
            tokens<=((staging_limit + 2 * 1024 * 1024) / 4);
        Ok(Self{db,seg,index:lexicon::Builder::new(db,seg)?,routes:routing::Builder::new(),
            lengths:lengths.to_vec(),staging_limit,
            staging:eligible.then(||(Corpus::new(lengths),Tape::default()))})
    }
    pub(crate) fn push(&mut self,term:&str,posts:&[Posting],bytes:&[u8])->Result<()> {
        let split=posting::streams::adapt(posts,bytes,&self.lengths)?;
        let bytes=split.as_deref().unwrap_or(bytes);
        let df=posts.len() as u32;
        self.routes.add(term);
        if let Some((corpus,tape))=&mut self.staging {
            if tape.0.len()+term.len()+bytes.len()+12<=self.staging_limit {
                corpus.record(posts)?;
                tape.push(term,df,bytes);
                return Ok(());
            }
            tape.visit(|_,t,d,b|self.index.push(t,d,b))?;
            self.staging=None;
        }
        self.index.push(term,df,bytes)
    }

    pub(crate) fn finish(mut self, map:&crate::packed::Map)->Result<(routing::Builder,Vec<u8>)> {
        let mut stored=map.pack()?;
        if let Some((corpus,tape))=self.staging.take() {
            let mut buffered=false;
            // A full segment can still benefit from reordering, but there
            // are no free virtual ordinals for additional shared copies.
            let groups=if self.lengths.len()==DOCS {Vec::new()} else {corpus.groups()};
            let reused:usize=groups.iter().map(|g|(g.placements.len()-1)*g.len as usize).sum();
            let mut edits=Vec::new();
            if reused>=512 && reused*128>=corpus.tokens.len() {
                let plan=Plan::new(&corpus,&groups);
                let meta=encode(&groups)?;
                let mut saving=0i64;
                let mut replacement_bytes=0usize;
                tape.visit(|id,_,_,bytes| {
                    if plan.terms[id] && replacement_bytes<self.staging_limit {
                        let alt=plan.factor(bytes)?;
                        replacement_bytes+=alt.len();
                        saving+=bytes.len() as i64-alt.len() as i64;
                        edits.push((id,alt));
                    }
                    Ok(())
                })?;
                if replacement_bytes<self.staging_limit && saving>meta.len() as i64+256+(tape.0.len()/256) as i64 {
                    // Position gaps in highly regular templates can be very
                    // compressible on their own. Measure both complete page
                    // streams before paying for any placement metadata.
                    let mut alternate=lexicon::Builder::new(self.db,self.seg)?;
                    self.index.buffer();
                    alternate.buffer();
                    let mut changes=edits.drain(..).peekable();
                    tape.visit(|id,t,df,bytes| {
                        self.index.push(t,df,bytes)?;
                        if changes.peek().is_some_and(|v|v.0==id) {
                            let (_,alt)=changes.next().unwrap();
                            alternate.push(t,df,&alt)
                        } else {alternate.push(t,df,bytes)}
                    })?;
                    let plain=self.index.footprint()?;
                    let candidate=alternate.footprint()?+meta.len()+256;
                    if candidate+plain/256<plain {
                        let n:usize=groups.iter().map(|g|g.placements.len()).sum();
                        self.db.execute("INSERT INTO packed_shared(seg,chunks,placements,reused,data) VALUES(?,?,?,?,?)",
                            params![self.seg,groups.len() as i64,n as i64,reused as i64,meta])?;
                        self.index=alternate;
                        // Placements use the original local ordinals. Keep
                        // their order whenever sharing wins its size trial.
                        self.index.finish()?;
                        return Ok((self.routes,stored));
                    }
                    buffered=true;
                }
            }
            drop(edits);
            drop(groups);
            if !self.forward(&corpus,&tape,&mut buffered)? {
                stored=self.choose_order(&corpus,&tape,map,stored,buffered)?;
            }
        }
        self.index.finish()?;
        Ok((self.routes,stored))
    }
}

// Lazy per-segment expansion. A listing of ordinary documents never needs
// a placement-table lookup, even when its segment also shares other terms.
type CacheEntry = (blake3::Hash,usize,Rc<Vec<Chunk>>);
thread_local! {
    // At most sixteen budgeted placement directories per worker. Key by stored
    // bytes and slot count, including across multiple database snapshots.
    static HOT: RefCell<Vec<CacheEntry>> = const {RefCell::new(Vec::new())};
}

pub(crate) struct Reader {
    seg:i64,
    docs:usize,
    chunks:OnceCell<Rc<Vec<Chunk>>>,
    forward:OnceCell<forward::Index>,
}

impl Reader {
    pub(crate) fn new(seg:i64,docs:usize)->Self {
        Self {seg,docs,chunks:OnceCell::new(),forward:OnceCell::new()}
    }

    fn chunk(&self,db:&Connection,doc:u32)->Result<&Chunk> {
        if self.chunks.get().is_none() {
            let mut stmt=db.prepare_cached("SELECT data,chunks,placements,reused FROM packed_shared WHERE seg=?")?;
            let mut rows=stmt.query([self.seg])?;
            let r=rows.next()?.context("missing shared passage directory")?;
            let data=r.get_ref(0)?.as_blob()?;
            let hash=blake3::hash(data);
            let hit=HOT.with(|cell| {
                let cache=cell.borrow();
                cache.iter().rev().find(|(key,docs,_)|*key==hash && *docs==self.docs)
                    .map(|entry|Rc::clone(&entry.2))
            });
            let fresh=hit.is_none();
            let groups=match hit {
                Some(chunks)=>chunks,
                None=>Rc::new(decode(data,self.docs)?),
            };
            let n:usize=groups.iter().map(|g|g.placements.len()).sum();
            let reused:usize=groups.iter().map(|g|(g.placements.len()-1)*g.len as usize).sum();
            ensure!(groups.len() as i64==r.get::<_,i64>(1)? && n as i64==r.get::<_,i64>(2)?
                && reused as i64==r.get::<_,i64>(3)?,"shared directory counts disagree");
            let budget=crate::memory::placement_bytes();
            // Charge vector capacity, including the per-chunk placement arrays.
            let bytes=|v:&Vec<Chunk>| v.capacity()*std::mem::size_of::<Chunk>()
                + v.iter().map(|g|g.placements.capacity()*8).sum::<usize>() + 128;
            if fresh && n<=16_384 && bytes(&groups)<=budget {
                HOT.with(|cell| {
                    let mut cache=cell.borrow_mut();
                    let mut size=bytes(&groups)+cache.iter().map(|e|bytes(&e.2)).sum::<usize>();
                    while cache.len()>=16 || size>budget {
                        size-=bytes(&cache.remove(0).2);
                    }
                    cache.push((hash,self.docs,Rc::clone(&groups)));
                });
            }
            let _=self.chunks.set(groups);
        }
        self.chunks.get().unwrap().get(doc as usize-self.docs).context("unknown shared passage")
    }

    pub(crate) fn positions(&self,db:&Connection,data:&[u8])->Result<Vec<Posting>> {
        if forward::marked(data) {return self.forward_positions(db,data);}
        let mut rows=posting::decode(data,DOCS)?;
        if rows.last().is_none_or(|p|(p.doc as usize)<self.docs) {return Ok(rows);}
        let virtuals=rows.split_off(rows.partition_point(|p|(p.doc as usize)<self.docs));
        let mut expanded:usize=rows.iter().map(|p|p.positions.len()).sum();
        // Keep appending sparse or already ordered postings. For dense,
        // interleaved copies, move each position list into a document slot
        // once and append subsequent spans there without temporary vectors.
        let mut slots: Option<Vec<Vec<u32>>> = None;
        let mut overlap=false;
        for p in virtuals {
            let chunk=self.chunk(db,p.doc)?;
            ensure!(p.positions.last().is_some_and(|&n|n<chunk.len),"invalid shared offset");
            expanded+=chunk.placements.len()*p.positions.len();
            ensure!(expanded<=TOKENS,"impossible passage expansion");
            if slots.is_none() {
                let count=rows.len()+chunk.placements.len();
                overlap|=rows.last().is_some_and(|r|r.doc>=chunk.placements[0].0);
                if count>=64 && count*2>=self.docs && (overlap || count>self.docs) {
                    let mut dense=vec![Vec::<u32>::new();self.docs];
                    for mut row in rows.drain(..) {
                        let dest=&mut dense[row.doc as usize];
                        if dest.is_empty() { *dest=row.positions; }
                        else { dest.append(&mut row.positions); }
                    }
                    slots=Some(dense);
                }
            }
            if let Some(dense)=&mut slots {
                for &(doc,start) in &chunk.placements {
                    dense[doc as usize].extend(p.positions.iter().map(|&n|start+n));
                }
            } else {
                for &(doc,start) in &chunk.placements {
                    rows.push(Posting{doc,positions:p.positions.iter().map(|n|start+n).collect()});
                }
            }
        }
        if let Some(dense)=slots {
            rows.extend(dense.into_iter().enumerate().filter_map(|(doc,positions)|
                (!positions.is_empty()).then_some(Posting{doc:doc as u32,positions})));
        } else {
            if rows.windows(2).all(|w|w[0].doc<w[1].doc) {return Ok(rows);}
            rows.sort_unstable_by_key(|p|p.doc);
            let mut merged:Vec<Posting>=Vec::with_capacity(rows.len().min(self.docs));
            for mut p in rows {
                if let Some(prev)=merged.last_mut().filter(|r|r.doc==p.doc) {
                    prev.positions.append(&mut p.positions);
                } else { merged.push(p); }
            }
            rows=merged;
        }
        for p in &mut rows {
            if !p.positions.is_sorted() { p.positions.sort_unstable(); }
            ensure!(p.positions.windows(2).all(|w|w[0]<w[1]),"overlapping shared terms");
        }
        Ok(rows)
    }

    pub(crate) fn frequencies(&self,db:&Connection,data:&[u8],field:Option<u32>)->Result<Vec<(u32,u32)>> {
        let mut rows=posting::frequencies(forward::frequencies(data)?,DOCS,field)?;
        if rows.last().is_none_or(|p|(p.0 as usize)<self.docs) {return Ok(rows);}
        let virtuals=rows.split_off(rows.partition_point(|p|(p.0 as usize)<self.docs));
        let mut slots: Option<Vec<u32>> = None;
        let mut overlap=false;
        for (id,weight) in virtuals {
            let chunk=self.chunk(db,id)?;
            ensure!(weight<=5*chunk.len,"invalid shared term weight");
            if slots.is_none() {
                let count=rows.len()+chunk.placements.len();
                overlap|=rows.last().is_some_and(|r|r.0>=chunk.placements[0].0);
                if count>=64 && count*2>=self.docs && (overlap || count>self.docs) {
                    let mut dense=vec![0u32;self.docs];
                    for (doc,n) in rows.drain(..) {
                        let dest=&mut dense[doc as usize];
                        *dest=dest.checked_add(n).context("frequency overflow")?;
                    }
                    slots=Some(dense);
                }
            }
            if let Some(dense)=&mut slots {
                for &(doc,_) in &chunk.placements {
                    let dest=&mut dense[doc as usize];
                    *dest=dest.checked_add(weight).context("frequency overflow")?;
                }
            } else {
                rows.extend(chunk.placements.iter().map(|&(d,_)|(d,weight)));
            }
        }
        if let Some(dense)=slots {
            rows.extend(dense.into_iter().enumerate().filter_map(|(doc,weight)|
                (weight!=0).then_some((doc as u32,weight))));
            return Ok(rows);
        }
        if rows.windows(2).all(|w|w[0].0<w[1].0) {return Ok(rows);}
        rows.sort_unstable_by_key(|p|p.0);
        let mut size=0;
        for i in 0..rows.len() {
            let (d,n)=rows[i];
            if size>0 && rows[size-1].0==d {
                rows[size-1].1=rows[size-1].1.checked_add(n).context("frequency overflow")?;
            } else {
                rows[size]=(d,n);
                size+=1;
            }
        }
        rows.truncate(size);
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_only_equal_sequences_and_keeps_shifted_offsets()->Result<()> {
        let mut corpus=Corpus::new(&[1200;12]);
        for d in 0..12 {
            let start=corpus.base[d];
            corpus.tokens[start..start+d].fill(500);
            for i in 0..1100 {
                corpus.tokens[start+d+i]=1+(i%157) as u32;
            }
            if d==7 { corpus.tokens[start+d+510]=777; }
        }
        let groups=corpus.groups();
        assert!(!groups.is_empty());
        for g in &groups {
            let (a,b)=g.placements[0];
            for &(d,p) in &g.placements {
                assert_eq!(corpus.slice(a,b,g.len),corpus.slice(d,p,g.len));
            }
        }
        let mut packed=encode(&groups)?;
        assert_eq!(decode(&packed,12)?,groups);
        packed[0]^=1;
        assert!(decode(&packed,12).is_err());
        Ok(())
    }

    #[test]
    fn frequencies_expand_repetitions_and_field_hits()->Result<()> {
        let db=Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE packed_shared(seg INTEGER,data BLOB,chunks INTEGER,placements INTEGER,reused INTEGER)")?;
        let groups=[Chunk{len:64,placements:vec![(0,1),(0,80),(1,3),(2,0)]}];
        db.execute("INSERT INTO packed_shared VALUES(7,?,1,4,192)",[encode(&groups)?])?;
        let data=posting::encode(&[Posting{doc:0,positions:vec![0,1<<30]},Posting{doc:3,positions:vec![0,9]}])?;
        let reader=Reader::new(7,3);
        assert_eq!(reader.positions(&db,&data)?[0].positions,[0,1,10,80,89,1<<30]);
        assert_eq!(reader.frequencies(&db,&data,None)?,[(0,50),(1,10),(2,10)]);
        assert_eq!(reader.frequencies(&db,&data,Some(1))?,[(0,25)]);
        assert_eq!(reader.frequencies(&db,&data,Some(0))?,[(0,25),(1,10),(2,10)]);
        Ok(())
    }

    #[test]
    fn dense_expansion_preserves_direct_rows_and_earlier_sparse_copies()->Result<()> {
        let db=Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE packed_shared(seg INTEGER,data BLOB,chunks INTEGER,placements INTEGER,reused INTEGER)")?;
        // Begin with a few overlapping lists, then promote to direct slots
        // midway through expansion. Some documents never contain the term.
        let groups=[
            Chunk{len:32,placements:(0..20).flat_map(|d|[(d,0),(d,100)]).collect()},
            Chunk{len:32,placements:(10..100).map(|d|(d,60)).collect()},
            Chunk{len:32,placements:(0..12).map(|d|(d,150)).collect()},
        ];
        let n=groups.iter().map(|g|g.placements.len() as i64).sum::<i64>();
        db.execute("INSERT INTO packed_shared VALUES(7,?,3,?,?)",params![encode(&groups)?,n,32*(n-3)])?;
        let reader=Reader::new(7,128);
        let mut posts:Vec<_>=(0..128).step_by(17)
            .map(|doc|Posting{doc,positions:vec![41,1<<30,2<<30]}).collect();
        posts.extend([
            Posting{doc:128,positions:vec![1,9,29]},
            Posting{doc:129,positions:vec![0,11]},
            Posting{doc:130,positions:vec![17]},
        ]);
        let mut expected=Vec::new();
        for doc in 0..128 {
            let mut positions=Vec::new();
            if doc<20 { positions.extend([1,9,29]); }
            if doc%17==0 { positions.push(41); }
            if (10..100).contains(&doc) { positions.extend([60,71]); }
            if doc<20 { positions.extend([101,109,129]); }
            if doc<12 { positions.push(167); }
            if doc%17==0 { positions.extend([1<<30,2<<30]); }
            if !positions.is_empty() { expected.push(Posting{doc,positions}); }
        }
        let data=posting::encode(&posts)?;
        let plain=posting::encode(&expected)?;
        assert_eq!(reader.positions(&db,&data)?,expected);
        for field in [None,Some(0),Some(1),Some(2)] {
            assert_eq!(reader.frequencies(&db,&data,field)?,posting::frequencies(&plain,128,field)?);
        }
        // A single dense but ordered span needs no merge.
        let ordered=posting::encode(&[Posting{doc:129,positions:vec![0,11]}])?;
        assert_eq!(reader.positions(&db,&ordered)?,
            (10..100).map(|doc|Posting{doc,positions:vec![60,71]}).collect::<Vec<_>>());
        assert_eq!(reader.frequencies(&db,&ordered,None)?,
            (10..100).map(|doc|(doc,10)).collect::<Vec<_>>());
        posts[0].positions.insert(0,1);
        assert!(reader.positions(&db,&posting::encode(&posts)?).is_err());
        Ok(())
    }
}
