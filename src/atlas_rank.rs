//! Resident and disk-backed Atlas search. Stable document IDs make the second sort key
//! independent of the order in which the snapshot builder finished work.
use super::{Atlas, Candidate, Doc, MAX_FILE, Plan, Profile, Rows, Search, WINDOW,
            compile15, matcher, packed, read_file, store};
use super::super::{Hit, MAX_LIMIT, MAX_OFFSET};
use anyhow::{ensure, Context, Result};
use crate::atlas_file::{Columns,Directory};
use rusqlite::{Connection,OptionalExtension};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use crate::matcher::{Atom, Expr};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap,BTreeSet,HashMap};
use std::mem::size_of;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

const BLOCK: usize = 64;

// A projection permutes positions in its own list, not global IDs.
enum Order {
    Short(Vec<u16>),
    Wide(Vec<u32>),
}

impl Order {
    fn new(rows:Vec<u32>)->Self {
        if rows.len()<=u16::MAX as usize+1 {
            let mut short=Vec::with_capacity(rows.len());
            short.extend(rows.into_iter().map(|i|i as u16));
            Self::Short(short)
        } else {Self::Wide(rows)}
    }

    fn bytes(&self)->usize {
        match self {
            Self::Short(v)=>2*v.capacity(),
            Self::Wide(v)=>4*v.capacity(),
        }
    }

    #[inline]
    fn visit(&self,block:usize,mut emit:impl FnMut(u32)) {
        let start=block*BLOCK;
        match self {
            Self::Short(v)=>for &i in &v[start..(start+BLOCK).min(v.len())] {emit(i as u32);},
            Self::Wide(v)=>for &i in &v[start..(start+BLOCK).min(v.len())] {emit(i);},
        }
    }
}

// The reciprocal BM25 saturation, after subtracting its constant term,
// is proportional to (x + 3L) / w at global mean length x. Each posting
// is a line in x. The lower envelope of any suffix is concave, so chords
// of that envelope cannot exceed its true minimum. One local index thus
// works even as other segments change the global normalization.
struct Projection {
    order: Order,
    // Suffix minima at x=0, m/2, m and 2m, then the least slope.
    knots: Vec<[f64; 5]>,
    // Independent minima in document order for block-max WAND.
    blocks: Vec<f64>,
}

impl Projection {
    fn build(rows: &Rows, lens: &[u32], m: f64) -> Self {
        let line = |index:u32| {
            let (d, w) = rows[index as usize];
            (3.0 * lens[d as usize] as f64, 1.0 / w as f64)
        };
        let mut order = (0..rows.len() as u32).collect::<Vec<_>>();
        // Order affects early termination only, never the answer.
        order.sort_unstable_by_key(|&index| {
            let (a,b) = line(index);
            ((m+a)*b).to_bits()
        });
        let mut knots = vec![[f64::INFINITY; 5]; order.len().div_ceil(BLOCK)];
        let mut mins = [f64::INFINITY; 5];
        for (i, chunk) in order.chunks(BLOCK).enumerate().rev() {
            for &index in chunk {
                let (a,b) = line(index);
                for (p,v) in mins.iter_mut().zip([a*b,(0.5*m+a)*b,(m+a)*b,(2.0*m+a)*b,b]) {
                    *p = p.min(v);
                }
            }
            knots[i] = mins;
        }
        let blocks=rows.chunks(BLOCK).map(|chunk|chunk.iter().map(|&(d,w)|
            (m+3.0*lens[d as usize] as f64)/w as f64
        ).fold(f64::INFINITY,f64::min)).collect();
        Self { order:Order::new(order), knots, blocks }
    }

    // For L >= 0, (x + 3L)/x >= (m + 3L)/max(x,m). The bound remains
    // valid for every live global average, including after a remask.
    #[inline]
    fn block_max(&self, block:usize, m:f64, x:f64, idf:f64)->f64 {
        (1.0+1e-10)*idf*2.2/(1.0+1.5*self.blocks[block]/x.max(m))
    }

    #[inline]
    fn ceiling(&self, block:usize, m:f64, x:f64, idf:f64) -> f64 {
        let [a,b,c,d,s] = self.knots[block];
        let chord = if x <= m*0.5 { a+(b-a)*(2.0*x/m) }
            else if x <= m { b+(c-b)*((x-m*0.5)*2.0/m) }
            else if x <= 2.0*m { c+(d-c)*((x-m)/m) }
            else { d+(x-2.0*m)*s };
        // Same coefficients as packed::saturation(w, norm). All inputs
        // are small positive finite values, 1e-10 covers rounding in the
        // chord, normalization and alternate division order.
        (1.0 + 1e-10) * idf * 2.2 / (1.0 + 1.5*chord/x)
    }
}

// Rank each front-coded offset relative to its 16-key group. A normal
// Atlas key has at most 512 bytes and a draft has at most 32,768 rows.
// 15 * 512 fits 13 bits, and 15 * 32,768 fits the other 19. Longer
// field-only keys and complete standalone indexes can use wide escapes.
#[derive(Default)]
struct Offsets {
    bases:Vec<(u32,u32)>,
    relative:Vec<u32>,
    wide:BTreeMap<usize,(u32,u32)>,
}

impl Offsets {
    fn new(n:usize)->Self {
        Self{bases:Vec::with_capacity(n.div_ceil(16)),relative:Vec::with_capacity(n),
             wide:BTreeMap::new()}
    }

    fn push(&mut self,point:(u32,u32)) {
        let i=self.relative.len();
        if i%16==0 {self.bases.push(point);}
        let base=self.bases[i/16];
        let a=point.0-base.0;
        let b=point.1-base.1;
        let delta=if a<8192 && b<524_288 {a | (b<<13)} else {u32::MAX};
        if delta==u32::MAX {self.wide.insert(i,point);}
        self.relative.push(delta);
    }

    #[inline]
    fn get(&self,i:usize)->(usize,usize) {
        let delta=self.relative[i];
        let (a,b)=if delta==u32::MAX {self.wide[&i]} else {
            let (x,y)=self.bases[i>>4];
            (x+(delta&8191),y+(delta>>13))
        };
        (a as usize,b as usize)
    }

    fn len(&self)->usize {self.relative.len()}
    fn bytes(&self)->usize {self.relative.capacity()*4+self.bases.capacity()*8+self.wide.len()*96}
}

struct Dictionary {
    prefix: Vec<u32>,
    bounds: Offsets,
    keys: Vec<u8>,
    rows: Rows,
}

impl Dictionary {
    // A monotone partition, also valid for one-byte and empty keys.
    // Avoid a full 65,537-entry directory in every shard.
    #[inline]
    fn bucket(key:&[u8])->usize {
        (usize::from(key.first().copied().unwrap_or(0))<<5) |
            (usize::from(key.get(1).copied().unwrap_or(0))>>3)
    }

    fn pack(columns:super::Columns) -> Result<Self> {
        let bytes = columns.keys().map(String::len).sum::<usize>();
        let count = columns.values().map(Vec::len).sum::<usize>();
        Self::pack_ordered(columns.into_iter(),bytes,count)
    }

    fn pack_ordered(columns:impl ExactSizeIterator<Item=(String,Rows)>,bytes:usize,count:usize) -> Result<Self> {
        ensure!(bytes<=u32::MAX as usize && count<=u32::MAX as usize,
            "oversized resident Atlas dictionary");
        let mut keys = Vec::with_capacity(bytes);
        let mut rows = Vec::with_capacity(count);
        let mut bounds=Offsets::new(columns.len()+1);
        let mut prefix=if columns.len()>=4096 {vec![0u32;8193]} else {vec![]};
        bounds.push((0,0));
        for (k,v) in columns {
            if !prefix.is_empty() {
                prefix[Self::bucket(k.as_bytes())+1]+=1;
            }
            keys.extend_from_slice(k.as_bytes());
            rows.extend_from_slice(&v);
            bounds.push((keys.len() as u32,rows.len() as u32));
        }
        for i in 1..prefix.len() {
            let previous=prefix[i-1];
            prefix[i]+=previous;
        }
        Ok(Self { prefix, bounds, keys, rows })
    }

    fn bytes(&self)->usize {
        self.keys.capacity()+4*self.prefix.capacity()+8*self.rows.capacity()+self.bounds.bytes()
    }

    fn get(&self, key:&str) -> Option<&[(u32,u32)]> {
        let (mut lo,mut hi)=if self.prefix.is_empty() {(0,self.bounds.len()-1)} else {
            let b=Self::bucket(key.as_bytes());
            (self.prefix[b] as usize,self.prefix[b+1] as usize)
        };
        while lo<hi {
            let i=(lo+hi)/2;
            let (a,b)=self.bounds.get(i);
            let (c,d)=self.bounds.get(i+1);
            match self.keys[a..c].cmp(key.as_bytes()) {
                Ordering::Less => lo=i+1,
                Ordering::Greater => hi=i,
                Ordering::Equal => return Some(&self.rows[b..d]),
            }
        }
        None
    }
}

// The source intervals remain independent even when contiguous in RAM.
// ends indexes interval boundaries by doc. Each interval records its
// absolute source offset and its exclusive UTF-8 end in text.
struct QuotePool {
    ends:Vec<u32>,
    spans:Vec<(u32,u32)>,
    text:String,
}

impl QuotePool {
    fn pack(docs:&mut [Doc])->Result<Self> {
        let count=docs.iter().map(|d|d.quotes.len()).sum::<usize>();
        let bytes=docs.iter().flat_map(|d|&d.quotes).map(|(_,q)|q.len()).sum::<usize>();
        ensure!(count<=u32::MAX as usize && bytes<=u32::MAX as usize,"oversized quote pool");
        let mut ends=Vec::with_capacity(docs.len()+1);
        let mut spans=Vec::with_capacity(count+1);
        let mut text=String::with_capacity(bytes);
        ends.push(0);
        spans.push((0,0));
        for d in docs {
            for (offset,q) in std::mem::take(&mut d.quotes) {
                text.push_str(&q);
                spans.push((u32::try_from(offset)?,text.len() as u32));
            }
            ends.push((spans.len()-1) as u32);
        }
        Ok(Self{ends,spans,text})
    }

    fn bytes(&self)->usize {
        self.text.capacity()+4*self.ends.capacity()+8*self.spans.capacity()+3*32
    }

    #[inline]
    fn iter(&self,doc:usize)->impl Iterator<Item=(usize,&str)> {
        let a=self.ends[doc] as usize;
        let b=self.ends[doc+1] as usize;
        self.spans[a..=b].windows(2).map(move |pair|{
            (pair[1].0 as usize,&self.text[pair[0].1 as usize..pair[1].1 as usize])
        })
    }

    // Only the evidence evaluator needs ownership of all intervals.
    fn hydrate(&self,doc:usize,d:&Doc)->Doc {
        Doc{url:d.url.clone(),title:d.title.clone(),lang:d.lang.clone(),tier:d.tier.clone(),
            digest:d.digest,timestamp:d.timestamp,len:d.len,quality:d.quality,seo:d.seo,
            pagerank:d.pagerank,display:d.display.clone(),
            quotes:self.iter(doc).map(|(at,s)|(at,s.to_owned())).collect()}
    }
}

struct Resident {
    docs:Vec<Doc>,
    quotes:QuotePool,
    columns:Dictionary,
    lens:Vec<u32>,
    avg:f64,
}

pub struct Segment {
    source_id:u64,
    index: Resident,
    ids: Vec<i64>,
    tokens: u64,
    projected: BTreeMap<String, Projection>,
    gaps: Vec<u8>,
    draft: bool,
    exact_words: bool,
    mixed: bool,
    uncertain: BTreeSet<String>,
    evidence: Option<Box<Dictionary>>,
    simple_display: Vec<bool>,
    aligned_display: Vec<bool>,
    memory: usize,
}

pub(crate) fn draft_identity(path:&Path, ids:&[i64]) -> Result<Vec<(i64,String,[u8;32],i64)>> {
    let atlas=Atlas::load(&read_file(path,MAX_FILE)?)?;
    ensure!(atlas.profile==Profile::Balanced && ids.len()==atlas.docs.len()
        && ids.first().is_some_and(|&n|n>0) && ids.windows(2).all(|p|p[0]<p[1]),
        "invalid draft identity map");
    Ok(ids.iter().copied().zip(atlas.docs).map(|(id,d)|
        (id,d.url,d.digest,d.timestamp)).collect())
}

// We only count weights here, never positions. ASCII punctuation and space
// are hard Unicode61 separators. Fold pure ASCII islands in a shared buffer
// and retain every mixed island intact for the original SQLite tokenizer.
// In particular a letter and its combining marks are never split.
fn draft_bag(text:&str,mut emit:impl FnMut(&str))->Result<()> {
    let folded=text.to_ascii_lowercase();
    let mut unicode=String::new();
    for token in folded.split(|c:char|c.is_ascii() && !c.is_ascii_alphanumeric()) {
        if token.is_empty() {continue;}
        if token.is_ascii() {
            emit(&token[..token.len().min(32768)]);
        } else {
            if !unicode.is_empty() {unicode.push(' ');}
            unicode.push_str(token);
        }
    }
    if !unicode.is_empty() {
        for token in crate::tokenize::stream_words(&unicode)? {emit(&token);}
    }
    Ok(())
}

// A quotation can straddle the clipped preview. Join only when the
// overlapping source bytes match exactly. Keeping the original quotation
// preserves absolute offsets for strict evidence. A gap never supplies an
// implicit separator between tokens.
fn extend_preview(d:&mut Doc) {
    for (offset,q) in &d.quotes {
        if *offset>=d.display.len() {break;}
        let Some(overlap)=d.display.get(*offset..) else {continue;};
        if let Some(tail)=q.strip_prefix(overlap) {
            if !tail.is_empty() && d.display.len()+tail.len()<=2<<20 {
                d.display.push_str(tail);
            }
        }
    }
}

impl Segment {
    pub fn open(path:&Path, ids:Vec<i64>) -> Result<Self> {
        let index = Atlas::load(&read_file(path, MAX_FILE)?)?;
        Self::new(index, ids)
    }

    // Field weights are exact functions of the stored title and URL. Avoid
    // a duplicate on-disk index and build these columns once on activation.
    pub(crate) fn open_draft(path:&Path, ids:Vec<i64>) -> Result<Self> {
        let mut atlas=Atlas::load(&read_file(path,MAX_FILE)?)?;
        let (exact_words,mixed,uncertain)=super::draft_codec::coverage(&atlas.columns)?;
        atlas.columns.retain(|name,_| !name.starts_with(':'));
        for d in &mut atlas.docs {extend_preview(d);}
        let mut segment=Self::new(atlas,ids)?;
        // Borrow measured words after packing. Avoid cloning their strings
        // or reserving an empty Vec for every already-covered body term.
        let main=&segment.index.columns;
        let mut covered=std::collections::HashSet::<&[u8]>::new();
        if !exact_words {
            covered.extend((0..main.bounds.len()-1).filter_map(|i|{
                let key=&main.keys[main.bounds.get(i).0..main.bounds.get(i+1).0];
                (!key.starts_with(b"^")).then_some(key)
            }));
        }
        let mut extra=HashMap::<String,Rows>::new();
        for (i,d) in segment.index.docs.iter().enumerate() {
            let append=|list:&mut Rows,weight:u32| {
                if let Some((_,w))=list.last_mut().filter(|(id,_)|*id==i as u32) {
                    *w+=weight;
                } else {list.push((i as u32,weight));}
            };
            for (field,text,weight) in [(0,d.display.as_str(),5u32),(1,d.title.as_str(),25),(2,d.url.as_str(),2)]
                .into_iter().chain(segment.index.quotes.iter(i)
                    .filter(|(at,_)|*at>=d.display.len()).map(|(_,q)|(0,q,5))) {
                if field==0 && exact_words {continue;}
                draft_bag(text,|word|{
                    if field!=0 {append(extra.entry(format!(":{field}{word}")).or_default(),weight);}
                    if !exact_words && !word.is_empty() && word.len()<=128
                        && !covered.contains(word.as_bytes()) {
                        if let Some(list)=extra.get_mut(word) {append(list,weight);}
                        else {extra.insert(word.to_owned(),vec![(i as u32,weight)]);}
                    }
                })?;
            }
        }
        drop(covered);
        let mut extra=extra.into_iter().collect::<Vec<_>>();
        extra.sort_unstable_by(|a,b|a.0.cmp(&b.0));
        let bytes=extra.iter().map(|(k,_)|k.len()).sum();
        let rows=extra.iter().map(|(_,list)|list.len()).sum();
        let evidence=Dictionary::pack_ordered(extra.into_iter(),bytes,rows)?;
        segment.memory+=evidence.bytes()+size_of::<Dictionary>();
        segment.evidence=Some(Box::new(evidence));
        segment.simple_display=segment.index.docs.iter().map(|d|simple_display(&d.display)).collect();
        segment.aligned_display=segment.index.docs.iter().map(|d|aligned_display(&d.display)).collect();
        segment.memory+=segment.simple_display.capacity()+segment.aligned_display.capacity();
        segment.draft=true;
        segment.exact_words=exact_words;
        segment.mixed=mixed;
        segment.memory+=uncertain.iter().map(|k|k.capacity()+80).sum::<usize>();
        segment.uncertain=uncertain;
        Ok(segment)
    }

    // A verified repair to a partially covered phrase adds ordinals and
    // invalidates all precomputed ordering and block boundaries. Reuse a
    // projection only when scoring the actual slice it was built from.
    #[inline]
    fn projection(&self,key:&str,list:&[(u32,u32)])->Option<&Projection> {
        if list.len()<2*BLOCK {return None;}
        let p=self.projected.get(key)?;
        if key.starts_with('^') && !std::ptr::eq(self.index.columns.get(key)?,list) {
            return None;
        }
        Some(p)
    }

    pub(crate) fn draft_ids(&self)->&[i64] {&self.ids}

    #[inline]
    fn lookup(&self,key:&str)->(Option<&[(u32,u32)]>,bool) {
        if let Some(rows)=self.index.columns.get(key) {
            let partial=self.draft && ((self.mixed && !key.starts_with(':'))
                || self.uncertain.contains(key)
                || (key.starts_with('^') && self.uncertain.contains("^")));
            return (Some(rows),partial);
        }
        let rows=self.evidence.as_ref().and_then(|d|d.get(key));
        (rows,!self.certifies_absent(key))
    }

    pub(crate) fn mask_draft(&self, retired:&BTreeSet<i64>)->(Vec<u8>,u64,u64) {
        let mut bits=Vec::new();
        let mut n=self.ids.len() as u64;
        let mut tokens=self.tokens;
        for id in retired.range(self.ids[0]..=self.ids[self.ids.len()-1]) {
            if let Ok(i)=self.ids.binary_search(id) {
                if bits.is_empty() {bits.resize(self.ids.len().div_ceil(8),0);}
                bits[i/8]|=1<<(i%8);
                n-=1;
                tokens-=u64::from(self.index.lens[i]);
            }
        }
        (bits,n,tokens)
    }

    fn new(mut index:Atlas, ids:Vec<i64>) -> Result<Self> {
        ensure!(index.profile==Profile::Balanced, "live search requires Balanced segments");
        ensure!(ids.len()==index.docs.len() && !ids.is_empty() && ids[0]>0
                && ids.windows(2).all(|p| p[0]<p[1]), "invalid Atlas document map");
        let tokens = index.lens.iter().map(|&n| u64::from(n)).sum();
        let quotes=QuotePool::pack(&mut index.docs)?;
        let mut projected = BTreeMap::new();
        // Count capacities, not lengths. Allow for allocator headers, tree
        // occupancy, alignments and separately allocated strings and lists.
        let mut memory = 4096 + size_of::<Self>() + 8*ids.capacity()+quotes.bytes()
            + size_of::<Doc>()*index.docs.capacity() + 4*index.lens.capacity();
        for d in &index.docs {
            memory += d.url.capacity()+d.title.capacity()+d.lang.capacity()
                + d.tier.capacity()+d.display.capacity()+6*32;
        }
        for (k,rows) in &index.columns {
            if rows.len() >= 2*BLOCK {
                let p = Projection::build(rows, &index.lens, index.avg);
                memory += 256 + k.len() + p.order.bytes() + 40*p.knots.capacity()
                    + 8*p.blocks.capacity();
                projected.insert(k.clone(), p);
            }
        }
        let columns = Dictionary::pack(index.columns)?;
        memory += columns.bytes();
        let index = Resident { docs:index.docs, quotes, lens:index.lens, avg:index.avg, columns };
        Ok(Self { source_id:next_source_id(), index, ids, tokens, projected, memory, gaps:Vec::new(),
            draft:false,exact_words:false,mixed:false,uncertain:BTreeSet::new(),evidence:None,simple_display:Vec::new(),aligned_display:Vec::new() })
    }

    pub(crate) fn with_gaps(mut self, data:&str) -> Result<Self> {
        if !data.is_empty() {
            let frame=STANDARD.decode(data)?;
            ensure!(frame.len()>32,"truncated gap table");
            let (body,tag)=frame.split_at(frame.len()-32);
            let gaps=zstd::bulk::decompress(body,compile15::GAP_CELLS)?;
            ensure!(gaps.len()==compile15::GAP_CELLS && blake3::hash(&gaps).as_bytes()==tag,
                    "invalid gap table");
            self.memory+=gaps.capacity()+32;
            self.gaps=gaps;
        }
        Ok(self)
    }

    fn certifies_absent(&self,key:&str)->bool {
        if self.draft {
            return key.starts_with(':') || (self.exact_words && key.len()<=128 && !key.starts_with('^'));
        }
        !self.gaps.is_empty() && (1..=128).contains(&key.len())
            && key.chars().all(char::is_alphabetic)
            && key.len()<usize::from(self.gaps[compile15::gap_cell(key)])
    }

    pub fn memory_bytes(&self) -> usize { self.memory }
    pub fn len(&self) -> usize { self.ids.len() }
    pub fn is_empty(&self) -> bool { self.ids.is_empty() }
}

// An immutable run has two representations of the same postings. The disk
// reader retains only the directory, lengths, visibility and stable ID map.
// Resident reads additionally keep a short shared-source preview per page.
pub(crate) struct Run {
    source_id:u64,
    directory: Arc<Directory>,
    resident: Option<Arc<Segment>>,
    score_epoch: Option<i64>,
    ids: Arc<Vec<i64>>,
    base: i64,
    deleted: Vec<u8>,
    live: usize,
    tokens: u64,
    memory: usize,
}

fn dead(deleted:&[u8], i:usize) -> bool {
    !deleted.is_empty() && deleted[i/8] & (1 << (i%8)) != 0
}

fn filter_deleted(columns:&mut Columns, deleted:&[u8]) {
    if !deleted.is_empty() {
        for rows in columns.values_mut() {
            rows.retain(|&(d,_)| !dead(deleted,d as usize));
        }
    }
}

fn display(mut d:store::Document, len:u32, seo:f64, pagerank:f64, full:bool) -> Doc {
    if !full && d.text.len()>crate::passage::LEN {
        // Keep one output window. Evidence still uses the original body.
        let mut end=d.text.char_indices().nth(crate::passage::LEN)
            .map_or(d.text.len(),|(i,_)|i).min(384);
        while !d.text.is_char_boundary(end) {end-=1;}
        if end<d.text.len() {
            d.text.truncate(end);
            d.text.shrink_to_fit();
            d.tier="passage".into();
        }
    }
    Doc {
        len, timestamp:d.timestamp, quality:d.quality, seo, pagerank, digest:[0;32],
        url:d.url, title:d.title, lang:d.lang, tier:d.tier, display:d.text, quotes:vec![]
    }
}

fn score_epoch(db:&Connection)->Result<i64> {
    Ok(db.prepare_cached("SELECT score FROM sift_epoch WHERE id=1")?
        .query_row([],|row|row.get(0))?)
}

impl Run {
    pub(crate) fn open(path:&Path, mut ids:Vec<i64>, deleted:Vec<u8>, resident:bool,
                       db:&Connection) -> Result<Self> {
        let directory=Directory::open(path)?;
        let lens=directory.lens();
        ensure!(!ids.is_empty() && ids.len()==lens.len() && ids[0]>0
            && ids.windows(2).all(|p| p[0]<p[1]), "invalid live ID mapping");
        ensure!(deleted.is_empty() || deleted.len()==ids.len().div_ceil(8),
                "invalid Atlas deletion mask");
        let base=ids[0];
        let last=*ids.last().unwrap();
        let mut live=0;
        let mut tokens=0;
        for (i,&n) in lens.iter().enumerate() {
            if !dead(&deleted,i) {
                live+=1;
                tokens+=u64::from(n);
            }
        }
        let mut memory=size_of::<Self>()+directory.memory_bytes()+deleted.capacity()+96;
        let mut epoch=None;
        let resident=if resident {
            let mut columns=directory.all()?;
            let wanted=ids.iter().enumerate().filter_map(|(i,&id)|
                (!dead(&deleted,i)).then_some(id)).collect::<BTreeSet<_>>();
            let mut docs=(0..ids.len()).map(|_|Doc::default()).collect::<Vec<_>>();
            let mut hidden=deleted.clone();
            {
                let _tx=if db.is_autocommit() {Some(db.unchecked_transaction()?)} else {None};
                epoch=Some(score_epoch(db)?);
                let mut ranks=vec![(0.0,0.0);ids.len()];
                let mut query=db.prepare_cached(
                    "SELECT id,seo,pagerank FROM ranks WHERE id BETWEEN ? AND ? ORDER BY id")?;
                let mut rows=query.query([base,last])?;
                while let Some(row)=rows.next()? {
                    if let Ok(i)=ids.binary_search(&row.get::<_,i64>(0)?) {
                        ranks[i]=(row.get(1)?,row.get(2)?);
                    }
                }
                drop(rows);
                let only=(wanted.len()!=ids.len() || last-base!=ids.len() as i64-1)
                    .then_some(&wanted);
                crate::atlas_source::load_range(db,base,last,only,|id,d| {
                    let i=ids.binary_search(&id).map_err(|_|anyhow::anyhow!("unknown source ID"))?;
                    let (seo,pagerank)=ranks[i];
                    docs[i]=display(d,lens[i],seo,pagerank,false);
                    Ok(())
                })?;
            }
            // A withdrawal can commit between publication and opening.
            // Suppress it locally. Keep the published normalizer until the
            // actual deletion mask arrives, like any other existing reader.
            for (i,d) in docs.iter().enumerate() {
                if d.url.is_empty() {
                    if hidden.is_empty() {hidden.resize(ids.len().div_ceil(8),0);}
                    hidden[i/8]|=1<<(i%8);
                }
            }
            // The projected file elides title and URL lists. Restore both
            // from complete fields in RAM, including merged, exact deltas.
            // A disk reader still has the field-aware SQLite fallback.
            if crate::seal19::sealed(db,(base-1)/crate::live::WIDTH)? {
                columns.retain(|name,_| !name.starts_with(':'));
                for (i,d) in docs.iter().enumerate() {
                    if d.url.is_empty() || dead(&hidden,i) {continue;}
                    for (field,text,weight) in [(1,&d.title,25u32),(2,&d.url,2)] {
                        for word in crate::tokenize::stream_words(text)? {
                            let list=columns.entry(format!(":{field}{word}")).or_default();
                            if let Some((_,w))=list.last_mut().filter(|(id,_)|*id==i as u32) {
                                *w+=weight;
                            } else {list.push((i as u32,weight));}
                        }
                    }
                }
            }
            filter_deleted(&mut columns,&hidden);
            let avg=(tokens as f64/live.max(1) as f64).max(1.0);
            let index=Atlas { docs, columns, lens:lens.to_vec(), avg, profile:Profile::Balanced };
            let segment=Segment::new(index,std::mem::take(&mut ids))?;
            memory+=segment.memory_bytes();
            Some(Arc::new(segment))
        } else {
            // Dense runs require no explicit ID array.
            if last-base==ids.len() as i64-1 {ids=Vec::new();}
            memory+=ids.capacity()*size_of::<i64>();
            None
        };
        Ok(Self{source_id:next_source_id(),directory:Arc::new(directory),resident,score_epoch:epoch,ids:Arc::new(ids),base,
                deleted,live,tokens,memory})
    }

    // Only the visibility mask changed. Recompute the published totals
    // from the newly retired ordinals and share the entire immutable
    // directory, column storage, projection bounds and preview cache.
    pub(crate) fn remask(&self,deleted:Vec<u8>)->Result<Self> {
        let lens=self.directory.lens();
        ensure!(deleted.len()==lens.len().div_ceil(8) ||
                (deleted.is_empty() && self.deleted.is_empty()),"invalid replacement mask");
        let (mut live,mut tokens)=(self.live,self.tokens);
        for (byte,&new) in deleted.iter().enumerate() {
            let old=self.deleted.get(byte).copied().unwrap_or_default();
            ensure!(old & !new==0,"cannot resurrect a retired Atlas ordinal");
            let mut delta=new & !old;
            while delta!=0 {
                let i=8*byte+delta.trailing_zeros() as usize;
                let n=*lens.get(i).context("out-of-range deletion")?;
                live-=1;
                tokens-=u64::from(n);
                delta&=delta-1;
            }
        }
        let memory=self.memory-self.deleted.capacity()+deleted.capacity();
        Ok(Self{source_id:self.source_id,directory:self.directory.clone(),resident:self.resident.clone(),score_epoch:self.score_epoch,
            ids:self.ids.clone(),base:self.base,deleted,live,tokens,memory})
    }

    pub(crate) fn memory_bytes(&self)->usize { self.memory }
    pub(crate) fn len(&self)->usize { self.live }
    pub(crate) fn tokens(&self)->u64 { self.tokens }
    pub(crate) fn is_disk(&self)->bool { self.resident.is_none() }
    pub(crate) fn may_contain(&self,key:&str)->bool { self.directory.may_contain(key) }
    pub(crate) fn filter(&self)->&[u8] { self.directory.filter() }

    fn selected(&self,keys:&[String])->Result<Columns> {
        let mut columns=self.directory.select(keys)?;
        filter_deleted(&mut columns,&self.deleted);
        Ok(columns)
    }
}

// One merge across independent deltas, old standalone files and cold
// blocks. Ordinals in different files may interleave after a metadata edit.
#[derive(Clone, Copy)]
enum Slice<'a> {
    // Whether the preview and its ranking signals match the current score epoch.
    Hot(&'a Segment,&'a [u8],bool),
    Cold(&'a Run),
}

impl<'a> Slice<'a> {
    #[inline]
    fn lens(self)->&'a [u32] {
        match self {
            Self::Hot(s,_,_)=>&s.index.lens,
            Self::Cold(r)=>r.directory.lens(),
        }
    }

    #[inline]
    fn id(self,doc:u32)->i64 {
        match self {
            Self::Hot(s,_,_)=>s.ids[doc as usize],
            Self::Cold(r) if r.ids.is_empty()=>r.base+i64::from(doc),
            Self::Cold(r)=>r.ids[doc as usize],
        }
    }

    #[inline]
    fn hidden(self,doc:u32)->bool {
        // Cold runs are filtered when their selected columns are decoded.
        matches!(self,Self::Hot(_,mask,_) if dead(mask,doc as usize))
    }

    #[inline]
    fn count(self,rows:&[(u32,u32)])->usize {
        if let Self::Hot(_,mask,_)=self {
            if !mask.is_empty() {
                return rows.iter().filter(|&&(d,_)|!dead(mask,d as usize)).count();
            }
        }
        rows.len()
    }

    fn list<'b>(self,disk:Option<&'b Columns>,key:&str)->Option<&'b [(u32,u32)]> where 'a:'b {
        match self {
            Self::Hot(s,_,_)=>s.lookup(key).0,
            Self::Cold(_)=>disk?.get(key).map(|v|v.as_slice()),
        }
    }
}

#[derive(Clone, Copy)]
struct Point {
    score: f64,
    id: i64,
    segment: u32,
    doc: u32,
}

fn cmp(a:&Point,b:&Point) -> Ordering {
    b.score.total_cmp(&a.score).then(a.id.cmp(&b.id))
}

fn cut(rows:&mut Vec<Point>, k:usize) {
    if rows.len()>k {
        rows.select_nth_unstable_by(k,cmp);
        rows.truncate(k);
    }
}

// Exact 1 + .08 + .04 + .03 + .05 maximum boost, rounded outwards.
// A strict test preserves the global ID tie-break and ignores tiny FP drift.
const BOOST_BOUND:f64=1.201;

// The disk reader only needs four scalars per lexical finalist. Keep a
// four-way cache of these signals, never of rankings. The source nonce
// separates collections and generations, the transaction's score epoch
// invalidates metadata and PageRank changes, including rollbacks.
#[derive(Clone,Copy,Default)]
struct Signal {
    source:u64,id:i64,epoch:i64,timestamp:i64,quality:f64,seo:f64,pagerank:f64,
}
type Set=[Signal;4];
thread_local! {
    static SIGNALS:std::cell::RefCell<Vec<Set>> = const {std::cell::RefCell::new(Vec::new())};
}

fn signal(source:u64,id:i64,epoch:i64,sets:usize,fetch:impl FnOnce()->Result<Candidate>)
    ->Result<Candidate> {
    if sets==0 {return fetch();}
    let hash=(id as u64 ^ source.rotate_left(21)).wrapping_mul(0x9e3779b97f4a7c15);
    let at=((hash>>32) as usize)%sets;
    SIGNALS.with(|slots| {
        let mut slots=slots.borrow_mut();
        if slots.len()!=sets {slots.resize_with(sets,Default::default);}
        let bucket=&mut slots[at];
        if let Some(i)=bucket.iter().position(|v|v.id==id && v.source==source && v.epoch==epoch) {
            bucket[..=i].rotate_right(1);
            let v=bucket[0];
            return Ok(Candidate{quality:v.quality,timestamp:v.timestamp,seo:v.seo,pagerank:v.pagerank,
                ..Candidate::default()});
        }
        let c=fetch()?;
        bucket.rotate_right(1);
        bucket[0]=Signal{source,id,epoch,timestamp:c.timestamp,quality:c.quality,seo:c.seo,pagerank:c.pagerank};
        Ok(c)
    })
}

struct Window {
    points: Vec<Point>,
    count: usize,
    wanted: usize,
    floor: f64,
    next_floor: usize,
    tail: Option<Point>,
}

impl Window {
    fn new(wanted:usize) -> Self {
        Self { points:Vec::with_capacity(2*WINDOW), count:0, wanted, floor:0.0, next_floor:wanted, tail:None }
    }

    #[inline]
    fn push(&mut self, segment:u32, doc:u32, id:i64, score:f64) {
        if score*BOOST_BOUND<self.floor {return;}
        let p=Point { segment, doc, id, score };
        if self.tail.is_some_and(|tail|cmp(&p,&tail)!=Ordering::Less) {return;}
        if self.points.len()==2*WINDOW {
            // The first discarded item is a safe upper bound for
            // subsequent lexical losers, even with exact-score ties.
            self.tail=Some(*self.points.select_nth_unstable_by(WINDOW,cmp).1);
            self.points.truncate(WINDOW);
            self.tighten();
        }
        self.points.push(p);
    }

    // Once k lexical scores above the floor have been seen, the top k
    // boosted scores must also reach it, even after the lexical WINDOW
    // cut. Any replacement raised the lexical threshold and boosts are
    // in [1,1.20]. A skipped row cannot displace a winning row from that
    // window: everything it could displace has the same ceiling or lower.
    fn certify(&mut self) {
        if self.points.len()>=self.next_floor {self.tighten();}
    }

    fn tighten(&mut self) {
        if self.wanted==0 || self.points.len()<=self.wanted {return;}
        // Certify from the actual kth lexical point, rather than the
        // weakest of the first k encountered. Revisit at geometric growth
        // boundaries and when trimming the lexical window.
        let kth=self.points.select_nth_unstable_by(self.wanted-1,cmp).1.score;
        self.floor=self.floor.max(kth);
        self.points.retain(|p|p.score*BOOST_BOUND>=self.floor);
        self.next_floor=(self.points.len()+BLOCK).max(2*self.points.len());
    }

    fn finish(mut self, segments:&[Slice<'_>], db:Option<&Connection>, now:i64)
        -> Result<(Vec<Point>,usize)> {
        cut(&mut self.points,WINDOW);
        self.tighten();
        let mut signals=None;
        let mut epoch=None;
        let sets=(crate::memory::scoring_bytes()/4).min(crate::memory::display_cache()/2)/size_of::<Set>();
        // Don't read any shared body until after the global lexical cut.
        // On disk even a very broad query needs at most WINDOW rank rows.
        for p in &mut self.points {
            let c=match segments[p.segment as usize] {
                Slice::Hot(seg,_,true)=>{
                    let d=&seg.index.docs[p.doc as usize];
                    Candidate { timestamp:d.timestamp,quality:d.quality,seo:d.seo,
                                pagerank:d.pagerank,..Candidate::default() }
                }
                seg=>{
                    let source=match seg {
                        Slice::Hot(s,_,_)=>s.source_id,
                        Slice::Cold(r)=>r.source_id,
                    };
                    let db=db.context("missing live index")?;
                    let stamp=match epoch {
                        Some(e)=>e,
                        None=>{let e=score_epoch(db)?;epoch=Some(e);e}
                    };
                    signal(source,p.id,stamp,sets,||{
                        if signals.is_none() {
                            signals=Some(db.prepare_cached(
                                "SELECT d.quality,d.timestamp,coalesce(r.seo,0.0),coalesce(r.pagerank,0.0)
                                 FROM docs d LEFT JOIN ranks r ON r.id=d.id WHERE d.id=?")?);
                        }
                        // A missing finalist may have contributed to the floor.
                        // Retry on mutable search instead of losing a winner.
                        Ok(signals.as_mut().unwrap().query_row([p.id],|row|Ok(Candidate {
                            quality:row.get(0)?,timestamp:row.get(1)?,seo:row.get(2)?,pagerank:row.get(3)?,
                            ..Candidate::default()
                        }))?)
                    })?
                }
            };
            p.score*=c.boost(now);
        }
        self.points.retain(|p|p.score>0.0);
        if self.wanted>0 { cut(&mut self.points,self.wanted); }
        self.points.sort_unstable_by(cmp);
        Ok((self.points,self.count.min(WINDOW)))
    }
}

#[inline]
fn norm(len:u32, avg:f64) -> f64 { 1.2*(0.25+0.75*len as f64/avg) }

fn single(out:&mut Window, s:u32, segment:Slice<'_>, key:&str, list:&[(u32,u32)],
          avg:f64, idf:f64) {
    let lens=segment.lens();
    out.count += segment.count(list);
    let value = |d:u32,w:u32| idf * packed::saturation(w,norm(lens[d as usize],avg));
    if let Slice::Hot(hot,_,_)=segment {
        if let Some(p) = hot.projection(key,list).filter(|_|out.wanted>0) {
            for b in 0..p.knots.len() {
                out.certify();
                if p.ceiling(b,hot.index.avg,avg,idf)*BOOST_BOUND < out.floor { break; }
                p.order.visit(b,|idx|{
                    let (d,w) = list[idx as usize];
                    if !segment.hidden(d) {out.push(s,d,segment.id(d),value(d,w));}
                });
            }
            return;
        }
    }
    for &(d,w) in list {
        if !segment.hidden(d) {out.push(s,d,segment.id(d),value(d,w));}
    }
}

// Each heap entry bounds the full remaining suffix of a projected list.
// Keys are non-negative finite scores, so their bits sort numerically.
// One entry per participating shard, regardless of the total posting count.
struct Axis<'a> {
    index: u32,
    slice: Slice<'a>,
    rows: &'a [(u32,u32)],
    projection: Option<&'a Projection>,
    mean: f64,
}

// Count live hits before scheduling work. This preserves exact global IDF,
// counts, pagination and partial flags even when a whole shard is skipped.
// Short lists have no projection. Scan them once to seed the threshold.
fn best_first(segments:&[Slice<'_>], key:&str, docs:u64, avg:f64, wanted:usize, now:i64)
    -> Result<(Vec<Point>,usize,bool)> {
    let mut axes=Vec::with_capacity(segments.len());
    let mut count=0usize;
    let mut partial=false;
    for (i,&slice) in segments.iter().enumerate() {
        let Slice::Hot(h,_,true)=slice else {anyhow::bail!("missing resident score signals");};
        let (rows,incomplete)=h.lookup(key);
        partial|=incomplete;
        let Some(rows)=rows else {continue;};
        let n=slice.count(rows);
        if n==0 {continue;}
        count=count.checked_add(n).context("oversized Atlas hit count")?;
        let projection=h.projection(key,rows);
        axes.push(Axis{index:i as u32,slice,rows,projection,mean:h.index.avg});
    }
    ensure!(count as u64<=docs,"invalid visible document count");
    if count==0 {return Ok((Vec::new(),0,partial));}
    let idf=packed::inverse_frequency(docs,count as u64);
    let mut out=Window {
        points:Vec::with_capacity(count.min(2*WINDOW)), count, wanted,
        floor:0.0, next_floor:wanted, tail:None,
    };
    let mut pending=std::collections::BinaryHeap::new();
    let visit=|a:&Axis<'_>,out:&mut Window,i:usize| {
        let (d,w)=a.rows[i];
        if !a.slice.hidden(d) {
            let score=idf*packed::saturation(w,norm(a.slice.lens()[d as usize],avg));
            out.push(a.index,d,a.slice.id(d),score);
        }
    };
    for (i,a) in axes.iter().enumerate() {
        if let Some(p)=a.projection {
            pending.push((p.ceiling(0,a.mean,avg,idf).to_bits(),i,0usize));
        } else {
            for j in 0..a.rows.len() {visit(a,&mut out,j);}
        }
    }
    // Both stopping tests are strict. A tie may still beat the incumbent
    // by ID. The lexical cut precedes metadata boosting and applies even
    // for evidence-only searches, where no boosted floor is available.
    let mut next_cut=WINDOW;
    while let Some((bits,i,b))=pending.pop() {
        let bound=f64::from_bits(bits);
        if wanted!=0 {out.certify();}
        if out.points.len()>=next_cut {
            let last=*out.points.select_nth_unstable_by(WINDOW-1,cmp).1;
            out.points.truncate(WINDOW);
            out.tail=Some(last);
            next_cut=WINDOW+4*BLOCK;
        }
        if bound*BOOST_BOUND<out.floor || out.tail.is_some_and(|p|bound<p.score) {break;}
        let a=&axes[i];
        let p=a.projection.context("missing projection")?;
        p.order.visit(b,|j|visit(a,&mut out,j as usize));
        if b+1<p.knots.len() {
            pending.push((p.ceiling(b+1,a.mean,avg,idf).to_bits(),i,b+1));
        }
    }
    let (points,n)=out.finish(segments,None,now)?;
    Ok((points,n,partial))
}

#[derive(Clone,Copy)]
enum Pair { Both, Either, Except }

fn pair(expr:&Expr) -> Option<Pair> {
    let simple = |parts:&[Expr]| matches!(parts,[Expr::Atom(0), Expr::Atom(1)]);
    match expr {
        Expr::And(v) if simple(v) => Some(Pair::Both),
        Expr::Or(v) if simple(v) => Some(Pair::Either),
        Expr::Not(x,y) if matches!((&**x,&**y),(Expr::Atom(0),Expr::Atom(1))) => Some(Pair::Except),
        _ => None,
    }
}

// A monotone cursor for the scalar tail, skewed lists and other CPUs.
#[inline]
fn seek<'a>(rows:&mut &'a [(u32,u32)], doc:u32)->Option<u32> {
    if rows.len()>=16 && rows[15].0<doc {
        *rows=&rows[rows.partition_point(|p|p.0<doc)..];
    } else {
        while rows.first().is_some_and(|p|p.0<doc) {*rows=&rows[1..];}
    }
    rows.first().filter(|p|p.0==doc).map(|p|p.1)
}

// The low four bits of each nibble mark equal ordinal lanes in B for
// one lane of A. Construct lanes explicitly: Rust tuples have no C ABI.
#[cfg(all(target_arch="x86_64",target_feature="sse2"))]
#[inline]
fn lanes(a:&[(u32,u32)],b:&[(u32,u32)])->u32 {
    use std::arch::x86_64::*;
    // SAFETY: this function is built only with SSE2. All loads are
    // bounds-checked scalar reads, with no alignment assumptions.
    unsafe {
        let v=_mm_setr_epi32(b[0].0 as i32,b[1].0 as i32,b[2].0 as i32,b[3].0 as i32);
        let matches=|d:u32|_mm_movemask_ps(_mm_castsi128_ps(
            _mm_cmpeq_epi32(v,_mm_set1_epi32(d as i32)))) as u32;
        matches(a[0].0) | matches(a[1].0)<<4 | matches(a[2].0)<<8 | matches(a[3].0)<<12
    }
}

// Emit common ordinals in increasing order with both unmodified weights.
// A visitor can stop at the phrase verification budget.
#[inline]
fn intersect(mut a:&[(u32,u32)],mut b:&[(u32,u32)],mut visit:impl FnMut(u32,u32,u32)->bool) {
    #[cfg(all(target_arch="x86_64",target_feature="sse2"))]
    if a.len().max(b.len())/8<=a.len().min(b.len()) {
        while a.len()>=4 && b.len()>=4 {
            let (x,y)=(a[3].0,b[3].0);
            if x>=b[0].0 && y>=a[0].0 {
                let mut hits=lanes(a,b);
                while hits!=0 {
                    let bit=hits.trailing_zeros() as usize;
                    let (doc,w)=a[bit/4];
                    if !visit(doc,w,b[bit%4].1) {return;}
                    hits&=hits-1;
                }
            }
            if x<=y {a=&a[4..];}
            if y<=x {b=&b[4..];}
        }
    }
    if a.len()<=b.len() {
        for &(d,w) in a {
            if let Some(v)=seek(&mut b,d) {
                if !visit(d,w,v) {return;}
            }
        }
    } else {
        for &(d,v) in b {
            if let Some(w)=seek(&mut a,d) {
                if !visit(d,w,v) {return;}
            }
        }
    }
}

// The support function of the sum of two independent score envelopes
// equals their summed upper bounds, even if the maximizing documents are
// different. An OR operand unable to win alone only needs to be evaluated
// on the other operand's support. Once the advertised count saturates,
// this also permits pruning a whole run without intersecting the columns.
fn two(out:&mut Window, s:u32, segment:Slice<'_>, mode:Pair, keys:&[String],
       lists:&[&[(u32,u32)]], avg:f64, idf:&[f64]) {
    let (a,b)=(lists[0],lists[1]);
    let mut left=false;
    let mut right=false;
    if out.count>=WINDOW && out.wanted!=0 {
        out.certify();
        let bound=|i:usize| {
            if lists[i].is_empty() {return 0.0;}
            if let Slice::Hot(hot,_,_)=segment {
                if let Some(p)=hot.projection(&keys[i],lists[i]) {
                    return p.ceiling(0,hot.index.avg,avg,idf[i]);
                }
            }
            // Bounds also cover recovered phrases and cold columns.
            idf[i]*2.2
        };
        let x=bound(0);
        let y=if matches!(mode,Pair::Except) {0.0} else {bound(1)};
        if (x+y)*BOOST_BOUND<out.floor {return;}
        left=x*BOOST_BOUND<out.floor;
        right=y*BOOST_BOUND<out.floor;
    }
    if let Slice::Hot(h,_,_)=segment {
        if out.wanted!=0 && a.len().max(b.len())>=2*BLOCK {
            let pa=h.projection(&keys[0],a);
            let pb=h.projection(&keys[1],b);
            if pa.is_some() || pb.is_some() && !matches!(mode,Pair::Except) {
                // Both cursors remain inside one document-order block up
                // to the earlier endpoint. Sum only bounds of active terms.
                let mut i=0;
                let mut j=0;
                while i<a.len() || j<b.len() {
                    if i==a.len() && !matches!(mode,Pair::Either)
                        || j==b.len() && matches!(mode,Pair::Both) {break;}
                    let end=|list:&[(u32,u32)],pos:usize| {
                        if pos==list.len() {u32::MAX}
                        else {list[((pos/BLOCK+1)*BLOCK).min(list.len())-1].0}
                    };
                    let last=end(a,i).min(end(b,j));
                    let take=|list:&[(u32,u32)],pos:usize| {
                        let n=((pos/BLOCK+1)*BLOCK).min(list.len());
                        if n==pos || list[n-1].0<=last {n}
                        else {pos+list[pos..n].partition_point(|p|p.0<=last)}
                    };
                    let next_i=take(a,i);
                    let next_j=take(b,j);
                    out.certify();
                    let bound=|p:Option<&Projection>,pos:usize,next:usize,k:usize| {
                        if pos==next {0.0} else {
                            p.map_or(idf[k]*2.2,|p|p.block_max(pos/BLOCK,h.index.avg,avg,idf[k]))
                        }
                    };
                    let x=bound(pa,i,next_i,0);
                    let y=if matches!(mode,Pair::Except) {0.0} else {bound(pb,j,next_j,1)};
                    let weak=(x+y)*BOOST_BOUND<out.floor;
                    if !weak || out.count<WINDOW {
                        pair_range(out,s,segment,mode,&a[i..next_i],&b[j..next_j],avg,idf,
                            x*BOOST_BOUND<out.floor,y*BOOST_BOUND<out.floor,weak);
                    }
                    i=next_i;
                    j=next_j;
                }
                return;
            }
        }
    }
    pair_range(out,s,segment,mode,a,b,avg,idf,left,right,false);
}

fn pair_range(out:&mut Window,s:u32,segment:Slice<'_>,mode:Pair,
              a:&[(u32,u32)],b:&[(u32,u32)],avg:f64,idf:&[f64],
              left:bool,right:bool,weak:bool) {
    let lens=segment.lens();
    // If neither singleton reaches the pivot threshold, only common
    // postings can win. Until WINDOW is reached, count even skipped
    // scores exactly using |A union B| = |A| + |B| - |A intersect B|.
    if weak || matches!(mode,Pair::Both) || matches!(mode,Pair::Either) && left && right {
        let mut common=0;
        intersect(a,b,|d,w,v|{
            if !segment.hidden(d) {
                common+=1;
                if !weak {
                    let n=norm(lens[d as usize],avg);
                    out.push(s,d,segment.id(d),idf[0]*packed::saturation(w,n)
                        +idf[1]*packed::saturation(v,n));
                }
            }
            true
        });
        if out.count<WINDOW {
            out.count+=match mode {
                Pair::Both=>common,
                Pair::Except=>segment.count(a)-common,
                Pair::Either=>segment.count(a)+segment.count(b)-common,
            };
        }
        return;
    }
    // With the hit count already capped, WAND can advance past any
    // noncompetitive singleton. NOT always drives on A.
    if matches!(mode,Pair::Except) || out.count>=WINDOW && (left || right) {
        let (lead,mut rest,first)=if matches!(mode,Pair::Either) && left {(b,a,1)} else {(a,b,0)};
        for &(d,w) in lead {
            if segment.hidden(d) {continue;}
            let other=seek(&mut rest,d);
            if matches!(mode,Pair::Except) && other.is_some() {continue;}
            let n=norm(lens[d as usize],avg);
            let mut score=idf[first]*packed::saturation(w,n);
            if let Some(v)=other {score+=idf[1-first]*packed::saturation(v,n);}
            out.push(s,d,segment.id(d),score);
            out.count+=1;
        }
        return;
    }
    let (mut i,mut j)=(0,0);
    while i<a.len() || j<b.len() {
        let x=a.get(i).map_or(u32::MAX,|t|t.0);
        let y=b.get(j).map_or(u32::MAX,|t|t.0);
        let d=x.min(y);
        let mut score=0.0;
        let n=norm(lens[d as usize],avg);
        if x==d {
            score=idf[0]*packed::saturation(a[i].1,n);
            i+=1;
        }
        if y==d {
            score+=idf[1]*packed::saturation(b[j].1,n);
            j+=1;
        }
        if segment.hidden(d) {continue;}
        out.push(s,d,segment.id(d),score);
        out.count+=1;
    }
}

// An immutable ordinal is scoped to an open run, even across a restore
// or a second collection with identical URLs and document IDs.
fn next_source_id()->u64 {
    use std::sync::atomic::{AtomicU64,Ordering};
    static NEXT:AtomicU64=AtomicU64::new(1);
    NEXT.fetch_add(1,Ordering::Relaxed)
}

// A bounded forward index for individual phrase candidates, independent of
// the query. A NUL separates adjacent unicode61 tokens. The tokenizer never
// emits NUL, so a literal comparison is exact, with no fingerprint ties.
struct Tape { fields:[String;3], cost:usize }
impl Tape {
    fn new(d:&store::Document)->Result<Self> {
        let mut fields=[String::new(),String::new(),String::new()];
        let mut cost=size_of::<Self>()+128;
        for (out,text) in fields.iter_mut().zip([&d.text,&d.title,&d.url]) {
            out.reserve(text.len()+2);
            out.push('\0');
            for token in crate::tokenize::stream_words(text)? {
                out.push_str(&token);
                out.push('\0');
            }
            cost+=out.capacity();
        }
        Ok(Self{fields,cost})
    }
    fn append_quote(&mut self,text:&str)->Result<()> {
        let body=&mut self.fields[0];
        self.cost-=body.capacity();
        // Two separators prevent a match across disjoint source intervals.
        body.push('\0');
        for word in crate::tokenize::stream_words(text)? {
            body.push_str(&word);
            body.push('\0');
        }
        self.cost+=body.capacity();
        Ok(())
    }
    fn frequency(&self,needle:&str)->u32 {
        let mut count=0;
        for (text,weight) in self.fields.iter().zip([5,25,2]) {
            let mut rest=text.as_str();
            while let Some(i)=rest.find(needle) {
                count+=weight;
                // Resume after the first separator, allowing "a a" to
                // occur twice in "a a a" without crossing field boundaries.
                rest=&rest[i+1..];
            }
        }
        count
    }
}
// Keep FIFO eviction and the same byte and count ceilings. Look up by
// generation and ordinal without walking up to 256 normalized documents.
#[derive(Default)]
struct Tapes {
    entries:HashMap<(u64,u32),Box<Tape>>,
    fifo:std::collections::VecDeque<(u64,u32)>,
    bytes:usize,
}

impl Tapes {
    fn insert(&mut self,key:(u64,u32),tape:Tape,limit:usize) {
        if tape.cost>limit || self.entries.contains_key(&key) {return;}
        while self.bytes>limit-tape.cost || self.entries.len()>=256 {
            let oldest=self.fifo.pop_front().unwrap();
            self.bytes-=self.entries.remove(&oldest).unwrap().cost;
        }
        self.bytes+=tape.cost;
        self.fifo.push_back(key);
        self.entries.insert(key,Box::new(tape));
    }
}

thread_local! {
    static TAPES:std::cell::RefCell<Tapes> = std::cell::RefCell::new(Tapes::default());
}
// A short ASCII passage is cheaper to stream once than to tokenize,
// allocate and cache. Bit k tracks a matching prefix of length k+1.
// Restart at every token so repeated words and overlapping phrases work.
fn ascii_occurrences(text:&str,terms:&[String])->u32 {
    let mut state=0u32;
    let mut count=0;
    let last=1u32<<(terms.len()-1);
    for token in text.as_bytes().split(|b|!b.is_ascii_alphanumeric()) {
        if token.is_empty() {continue;}
        let token=&token[..token.len().min(32768)];
        let mut active=(state<<1 | 1) & (2*last-1);
        state=0;
        while active!=0 {
            let k=active.trailing_zeros();
            if token.eq_ignore_ascii_case(terms[k as usize].as_bytes()) {state|=1<<k;}
            active&=active-1;
        }
        count+=u32::from(state & last!=0);
    }
    count
}

fn direct_frequency<'a>(d:&'a Doc,terms:&[String],quotes:impl Iterator<Item=(usize,&'a str)>)->Option<u32> {
    let fields=[(d.display.as_str(),5),(d.title.as_str(),25),(d.url.as_str(),2)];
    let mut bytes=0;
    let mut sum=0;
    for (field,weight) in fields.into_iter().chain(quotes
        .filter(|(at,_)|*at>=d.display.len()).map(|(_,q)|(q,5))) {
        bytes+=field.len();
        if bytes>1024 || !field.is_ascii() {return None;}
        sum+=weight*ascii_occurrences(field,terms);
    }
    Some(sum)
}

fn phrase_frequency(db:Option<&Connection>,seg:Slice<'_>,doc:u32,needle:&str,
                    terms:&[String])->Result<u32> {
    if let (None,Slice::Hot(h,_,_))=(db,seg) {
        if let Some(n)=direct_frequency(&h.index.docs[doc as usize],terms,h.index.quotes.iter(doc as usize)) {return Ok(n);}
    }
    let source=match seg {
        Slice::Hot(s,_,_)=>s.source_id,
        Slice::Cold(r)=>r.source_id,
    };
    let key=(source,doc);
    let limit=crate::memory::display_cache();
    if limit!=0 {
        if let Some(count)=TAPES.with(|cache|cache.borrow().entries.get(&key)
            .map(|t|t.frequency(needle))) {return Ok(count);}
    }
    let id=seg.id(doc);
    let tape=if let Some(db)=db {
        if crate::atlas_feed::unified(db)? {
        let sql=crate::store::urls::expand(db,"SELECT d.body,d.url FROM docs d WHERE d.id=?")?;
        let (tag,url):(Vec<u8>,String)=db.prepare_cached(&sql)?.query_row([id],|r|Ok((r.get(0)?,r.get(1)?)))?;
        if tag==[crate::leaf19::TAG] {
            Tape::new(&crate::atlas_source::load(db,id)?)?
        } else {
            let fields=crate::book::normalized(db,id,&tag,&url)?;
            let cost=size_of::<Tape>()+128+fields.iter().map(String::capacity).sum::<usize>();
            Tape{fields,cost}
        }
    } else {
        Tape::new(&crate::atlas_source::load(db,id)?)?
        }
    } else {
        let Slice::Hot(h,_,_)=seg else {anyhow::bail!("missing passage reader");};
        let d=&h.index.docs[doc as usize];
        let mut tape=Tape::new(&store::Document{text:d.display.clone(),title:d.title.clone(),url:d.url.clone(),..Default::default()})?;
        for (at,q) in h.index.quotes.iter(doc as usize) {
            if at>=d.display.len() {tape.append_quote(q)?;}
        }
        tape
    };
    let frequency=tape.frequency(needle);
    if tape.cost<=limit {
        TAPES.with(|cache|cache.borrow_mut().insert(key,tape,limit));
    }
    Ok(frequency)
}

// Short phrases have a finite dictionary budget. A missing phrase can
// only occur where all its unigrams meet. Verify just those documents,
// preserving overlapping matches and the compiler's field boundaries.
fn recover_phrase(db:Option<&Connection>,seg:Slice<'_>,terms:&[String],budget:&mut usize,
                  mut known:&[(u32,u32)])
    ->Result<(Rows,bool)> {
    let mut rows=Vec::new();
    let disk=match seg {
        Slice::Hot(_,_,_)=>None,
        Slice::Cold(run)=>{
            if terms.iter().any(|word|!run.may_contain(word)) {return Ok((rows,false));}
            Some(run.selected(terms)?)
        }
    };
    let mut lists:[&[(u32,u32)];3]=[&[];3];
    let axes=&mut lists[..terms.len()];
    for (axis,term) in axes.iter_mut().zip(terms) {
        let Some(list)=seg.list(disk.as_ref(),term) else {return Ok((rows,false));};
        if list.is_empty() {return Ok((rows,false));}
        *axis=list;
    }
    axes.sort_unstable_by_key(|list|list.len());
    // Bound the buffer by the original query-wide budget. Probe one
    // extra candidate to distinguish exhaustion from an exact fit.
    let mut docs=Vec::with_capacity(axes[0].len().min(*budget));
    let mut third=axes.get(2).copied();
    let mut incomplete=false;
    intersect(axes[0],axes[1],|doc,_,_|{
        if seg.hidden(doc) {return true;}
        if let Some(axis)=third.as_mut() {
            if seek(axis,doc).is_none() {return true;}
        }
        if !known.is_empty() && seek(&mut known,doc).is_some() {return true;}
        if *budget==0 {incomplete=true;return false;}
        *budget-=1;
        docs.push(doc);
        true
    });
    if docs.is_empty() {return Ok((rows,incomplete));}
    let needle=format!("\0{}\0",terms.join("\0"));
    for doc in docs {
        let frequency=phrase_frequency(db,seg,doc,&needle,terms)?;
        if frequency>0 {rows.push((doc,frequency));}
    }
    Ok((rows,incomplete))
}

// Any operand in the removed branch can change whether a document is
// excluded, including inside nested Boolean expressions.
fn exclusions(expr:&Expr, removed:bool, out:&mut [bool]) {
    match expr {
        Expr::Atom(i)=>out[*i]|=removed,
        Expr::And(v) | Expr::Or(v)=>for part in v {exclusions(part,removed,out);},
        Expr::Not(x,y)=>{
            exclusions(x,removed,out);
            exclusions(y,true,out);
        }
    }
}

// Document frequency must include all live postings across immutable runs,
// including negative branches. Keep a bounded cache of selected columns.
// Wider queries make a second pass over only their matching disk blocks.
fn rank_views(db:Option<&Connection>,segments:&[Slice<'_>],docs:u64,tokens:u64,
              plan:&Plan,atoms:&[Atom],keys:&[String],wanted:usize,now:i64)
    -> Result<Option<(Vec<Point>,usize,bool)>> {
    let Some(expr)=plan.expression.as_ref() else {return Ok(None);};
    ensure!(segments.len()<=u32::MAX as usize,"too many segments");
    if docs==0 || tokens==0 || keys.is_empty() {return Ok(None);}
    // A single resident axis already carries its own global DF. Avoid the
    // general fan-out buffers and operand pass on this common query shape.
    if let ([seg @ Slice::Hot(h,_,_)],[key],Expr::Atom(0))=(segments,keys,expr) {
        if h.draft && !key.starts_with('^') {
            let (rows,incomplete)=h.lookup(key);
            if let Some(list)=rows {
                let count=seg.count(list) as u64;
                ensure!(count<=docs,"invalid visible document count");
                let mut out=Window::new(wanted);
                single(&mut out,0,*seg,key,list,tokens as f64/docs as f64,
                    packed::inverse_frequency(docs,count));
                let (points,n)=out.finish(segments,db,now)?;
                return Ok(Some((points,n,incomplete)));
            }
            return Ok(Some((Vec::new(),0,incomplete)));
        }
    }
    // No disk source or mutable metadata is needed on this path. Keep
    // the cursor array bounded and let the normal two-pass reader serve
    // very large fans, phrase recovery, Boolean expressions and cold runs.
    if db.is_none() && (2..=32768).contains(&segments.len()) && keys.len()==1
        && matches!(expr,Expr::Atom(0)) && !keys[0].starts_with('^')
        && segments.iter().all(|s|matches!(s,Slice::Hot(h,_,true) if h.draft)) {
        return Ok(Some(best_first(segments,&keys[0],docs,tokens as f64/docs as f64,wanted,now)?));
    }
    let mut df=vec![0u64;keys.len()];
    let projected_negatives=plan.has_exclusions && match db {
        Some(db)=>crate::seal19::any(db)?, None=>false
    };
    let mut partial=false;
    let draft=matches!(segments.first(),Some(Slice::Hot(h,_,_)) if h.draft);
    let mut negative=vec![false;keys.len()];
    let mut skip=vec![false;segments.len()];
    if draft && plan.has_exclusions {exclusions(expr,false,&mut negative);}
    let mut cache=BTreeMap::<usize,Columns>::new();
    // Independent of the disk-block cache so eviction never loses a
    // verified column or charges the same read again in the scoring pass.
    let mut recovered=BTreeMap::<(usize,usize),Rows>::new();
    // Keep a finite query-wide verification budget. The draft checks
    // inspect resident text only. Allow larger collections to examine
    // more intersections without growing linearly past 4,096 candidates.
    let mut checks=if draft {docs.div_ceil(64).clamp(512,4096) as usize} else {48};
    let mut remaining=crate::memory::scoring_bytes().clamp(256<<10,16<<20);
    // Keep borrowed warm slices through the DF pass. Avoid a second binary
    // search per run and operand while bounding the temporary pointer array.
    let cells=segments.len().saturating_mul(keys.len());
    let remember=cells<=32768 && segments.iter().any(|seg|matches!(seg,Slice::Hot(_,_,_)));
    let mut warm=vec![None;if remember {cells} else {0}];
    for (i,&seg) in segments.iter().enumerate() {
        let selected=match seg {
            Slice::Hot(_,_,_)=>None,
            Slice::Cold(run)=>Some(run.selected(keys)?),
        };
        for (j,key) in keys.iter().enumerate() {
            let rows=match seg {
                Slice::Hot(h,_,_)=>{
                    let (rows,incomplete)=h.lookup(key);
                    if draft && incomplete {
                        // Do not turn an omitted exclusion into a match.
                        // Other immutable runs may still prove the query.
                        skip[i]|=negative[j];
                        partial=true;
                        if let Some(known)=rows.filter(|_|key.starts_with('^') && !negative[j] && checks>0) {
                            // A mixed generation may have a measured phrase
                            // column on only some inputs. Restore provable
                            // hits from the other inputs without replacing
                            // any original full-body weight. The uncertainty
                            // remains binding for exclusions.
                            let (mut added,_)=recover_phrase(None,seg,&atoms[j].terms,&mut checks,known)?;
                            if !added.is_empty() {
                                added.extend_from_slice(known);
                                added.sort_unstable_by_key(|row|row.0);
                                df[j]+=seg.count(&added) as u64;
                                recovered.insert((i,j),added);
                                continue;
                            }
                        }
                    }
                    if remember {warm[i*keys.len()+j]=rows;}
                    rows
                }
                _=>seg.list(selected.as_ref(),key),
            };
            if let Some(rows)=rows {
                df[j]+=seg.count(rows) as u64;
            } else if let Some(db)=db {
                if projected_negatives { return Ok(None); }
                if key.starts_with('^') {
                    if checks==0 && partial {continue;}
                    let (rows,incomplete)=recover_phrase(Some(db),seg,&atoms[j].terms,&mut checks,&[])?;
                    partial|=incomplete;
                    df[j]+=rows.len() as u64;
                    if !rows.is_empty() {recovered.insert((i,j),rows);}
                }
            } else if let Slice::Hot(s,_,_)=seg {
                partial|=!s.certifies_absent(key);
                if draft && key.starts_with('^') && !negative[j] && checks>0 {
                    let (rows,_)=recover_phrase(None,seg,&atoms[j].terms,&mut checks,&[])?;
                    df[j]+=rows.len() as u64;
                    if !rows.is_empty() {recovered.insert((i,j),rows);}
                }
            }
        }
        if let Some(columns)=selected {
            let cost=96+columns.iter().map(|(k,r)|k.capacity()+8*r.capacity()+128).sum::<usize>();
            if cost<=remaining {
                cache.insert(i,columns);
                remaining-=cost;
            }
        }
    }
    // A missing operand is not a certificate of absence. A gap on NOT
    // must not allow a document to qualify through an omitted exclusion.
    if !draft && (df.contains(&0) || (partial && plan.has_exclusions)) {return Ok(None);}
    ensure!(df.iter().all(|&count|count<=docs),"overlapping live Atlas postings");
    let avg=tokens as f64/docs as f64;
    let idf=df.into_iter().map(|d|packed::inverse_frequency(docs,d)).collect::<Vec<_>>();
    let mut out=Window::new(wanted);
    let unary=matches!(expr,Expr::Atom(0)) && keys.len()==1;
    let binary=pair(expr).filter(|_|keys.len()==2);
    for (i,&seg) in segments.iter().enumerate() {
        if skip[i] {continue;}
        let s=i as u32;
        let selected=match seg {
            Slice::Hot(_,_,_)=>None,
            Slice::Cold(run)=>Some(match cache.remove(&i) {
                Some(columns)=>columns,
                None=>run.selected(keys)?,
            }),
        };
        let list=|j:usize| {
            let rows=if remember && selected.is_none() {warm[i*keys.len()+j]}
                     else {seg.list(selected.as_ref(),&keys[j])};
            recovered.get(&(i,j)).map(Vec::as_slice).or(rows).unwrap_or_default()
        };
        if unary {
            single(&mut out,s,seg,&keys[0],list(0),avg,idf[0]);
        } else if let Some(mode)=binary {
            two(&mut out,s,seg,mode,keys,&[list(0),list(1)],avg,&idf);
        } else {
            let lists=(0..keys.len()).map(list).collect::<Vec<_>>();
            // Retain the shared Boolean evaluator's branch-level score
            // credits for nested groups, including inner exclusions.
            let evaluation=matcher::evaluate_with(atoms,expr,seg.lens(),
                |_,_|anyhow::bail!("unexpected position lookup"), |a| {
                    let i=atoms.iter().position(|v|v==a).unwrap();
                    Ok(Some(lists[i].to_vec()))
                })?;
            for hit in evaluation.hits {
                if seg.hidden(hit.doc) {continue;}
                out.count+=1;
                let n=norm(seg.lens()[hit.doc as usize],avg);
                let score=hit.frequencies.iter().map(|&(i,w)|idf[i]*packed::saturation(w,n)).sum();
                out.push(s,hit.doc,seg.id(hit.doc),score);
            }
        }
    }
    let (points,count)=out.finish(segments,db,now)?;
    Ok(Some((points,count,partial)))
}

fn legacy(segments:&[Arc<Segment>])->Result<(Vec<Slice<'_>>,u64,u64)> {
    let mut previous=0;
    let (mut docs,mut tokens)=(0u64,0u64);
    let mut slices=Vec::with_capacity(segments.len());
    for seg in segments {
        ensure!(seg.ids[0]>previous,"overlapping Atlas segments");
        previous=*seg.ids.last().unwrap();
        docs+=seg.len() as u64;
        tokens+=seg.tokens;
        slices.push(Slice::Hot(seg,&[],true));
    }
    Ok((slices,docs,tokens))
}

#[cfg(test)]
fn rank(segments:&[Arc<Segment>], plan:&Plan, atoms:&[Atom], keys:&[String],
        wanted:usize, now:i64) -> Result<Option<(Vec<Point>,usize,bool)>> {
    let (slices,docs,tokens)=legacy(segments)?;
    rank_views(None,&slices,docs,tokens,plan,atoms,keys,wanted,now)
}

pub fn search_segments(segments:&[Arc<Segment>], q:&Search) -> Result<Option<Value>> {
    let (slices,docs,tokens)=legacy(segments)?;
    search_views(None,&slices,docs,tokens,q)
}

pub(crate) fn search_draft(segments:&[Arc<Segment>],masks:&[Vec<u8>],
    docs:u64,tokens:u64,q:&Search)->Result<Value> {
    ensure!(masks.len()==segments.len(),"invalid draft mask count");
    if let ([seg],[mask])=(segments,masks) {
        if let Some(page)=search_views(None,&[Slice::Hot(seg,mask,true)],docs,tokens,q)? {
            return Ok(page);
        }
    } else {
    let views=segments.iter().zip(masks).map(|(seg,mask)|
        Slice::Hot(seg,mask,true)).collect::<Vec<_>>();
    if let Some(page)=search_views(None,&views,docs,tokens,q)? {return Ok(page);}
    }
    // Never submit an unsupported query to the unpublished mutable tail.
    // That would hide the committed documents and mix two generations.
    let limit=if q.limit==0 {10} else {q.limit};
    ensure!(limit<=MAX_LIMIT && q.offset<=MAX_OFFSET,"limit <= 100 and offset <= 1000");
    let _=Plan::parse(q)?;
    let warnings:&[&str]=if docs==0 {&[]} else {&["This query requires information absent from the published snapshot."]};
    Ok(json!({
        "engine":"atlas-balanced", "partial":docs>0, "query":q.q,
        "results":[], "limit":limit, "offset":q.offset, "candidates":0,
        "has_more":false, "window_limited":false, "semantic":false,
        "reranked":false, "explore":false, "warnings":warnings, "elapsed_ms":0.0
    }))
}

/// Route on the union of all operands. An AND branch that contains only
/// one term can still change its global IDF even if it supplies no hits.
pub(crate) fn routing_keys(q:&Search)->Result<Option<Vec<String>>> {
    if q.vector.is_some() || q.explore || q.arabic {return Ok(None);}
    let plan=Plan::parse(q)?;
    if !plan.filters.is_empty() || plan.recent || plan.literals.iter().any(|a|a.prefix) {
        return Ok(None);
    }
    let atoms=plan.atoms()?;
    if atoms.is_empty() || atoms.iter().any(|a|a.terms.len()!=1 || a.field.is_some()) {return Ok(None);}
    Ok(atoms.iter().map(|a|compile15::key(&a.terms,a.field)).collect())
}

pub(crate) fn search_runs(db:&Connection,runs:&[Arc<Run>],docs:u64,tokens:u64,q:&Search)
    ->Result<Option<Value>> {
    // Rank maintenance can change scores without publishing new postings.
    // Pin one read snapshot for the epoch, finalist boosts and result metadata.
    let _tx=if db.is_autocommit() {Some(db.unchecked_transaction()?)} else {None};
    let epoch=if runs.iter().any(|r|!r.is_disk()) {Some(score_epoch(db)?)} else {None};
    let segments=runs.iter().map(|r|match &r.resident {
        Some(s)=>Slice::Hot(s,&r.deleted,r.score_epoch==epoch),
        None=>Slice::Cold(r),
    }).collect::<Vec<_>>();
    search_views(Some(db),&segments,docs,tokens,q)
}

fn load_document(db:&Connection,id:i64,evidence:bool)->Result<Option<Doc>> {
    let stats=db.prepare_cached(
        "SELECT d.digest,coalesce(r.seo,0.0),coalesce(r.pagerank,0.0)
         FROM docs d LEFT JOIN ranks r ON r.id=d.id WHERE d.id=?")?
        .query_row([id],|r|Ok((r.get::<_,Vec<u8>>(0)?,r.get::<_,f64>(1)?,r.get::<_,f64>(2)?)))
        .optional()?;
    let Some((digest,seo,pagerank))=stats else {return Ok(None);};
    let mut doc=display(crate::atlas_source::load(db,id)?,0,seo,pagerank,evidence);
    if evidence && doc.tier=="passage" {
        doc.quotes=crate::leaf19::load(db,id)?.2;
    }
    doc.digest=digest.as_slice().try_into()?;
    Ok(Some(doc))
}

// Folded ASCII anchors can be searched directly when the display has no
// ignored scalars or non-ASCII characters that become ASCII during folding.
// All other cases still use passage::best_span through the ordinary excerpt.
fn simple_display(text:&str)->bool {
    text.is_ascii() || text.chars().all(|c|c.is_ascii() || (
        !matches!(c,'\u{0300}'..='\u{036f}' | '\u{0640}' | '\u{064b}'..='\u{065f}' | '\u{0670}')
        && !c.to_lowercase().next().is_some_and(|x|x.is_ascii())))
}

// Unicode anchors can use byte offsets directly on a display whose
// non-ASCII scalars are fixed points of the passage fold. A single
// ignored or case-changing scalar sends the whole match to the KMP path.
fn aligned_display(text:&str)->bool {
    text.is_ascii() || text.chars().all(|c|c.is_ascii() || crate::passage::fold(c)==Some(c))
}

struct Anchors {
    unicode:bool,
    patterns:[String;2],
    count:usize,
}

impl Anchors {
    fn build(terms:&[String])->Option<Self> {
        if !(1..=2).contains(&terms.len()) {return None;}
        let mut patterns=[String::new(),String::new()];
        let mut count=0;
        for term in terms {
            let term=term.trim();
            if !(2..=64).contains(&term.len()) {return None;}
            let key=term.chars().filter_map(crate::passage::fold).collect::<String>();
            if key.is_empty() {return None;}
            if count!=0 && key==patterns[0] {continue;}
            patterns[count]=key;
            count+=1;
        }
        Some(Self{unicode:patterns.iter().any(|k|!k.is_ascii()),patterns,count})
    }

    // Merge the end offsets of the two literal streams. The same three
    // word-boundary classes and tie breaks as passage.rs are used here.
    // Only measure scalar distances for spans close enough to qualify.
    fn snippet(&self,raw:&str)->String {
        use crate::passage::{LEN,render};
        let text=raw.trim();
        if text.len()<=LEN || text.chars().nth(LEN).is_none() {return text.to_owned();}
        let ascii=text.is_ascii();
        let lower=text.to_ascii_lowercase();
        let mut next=[usize::MAX;2];
        let mut starts=[[None::<usize>;3];2];
        for i in 0..self.count {
            let key=self.patterns[i].as_str();
            if let Some(at)=lower.find(key) {next[i]=at+key.len();}
        }
        let mut score=(0,0,std::cmp::Reverse(usize::MAX));
        let (mut best,mut width)=(0,0);
        loop {
            let end=next[0].min(next[1]);
            if end==usize::MAX {break;}
            for i in 0..self.count {
                if next[i]!=end {continue;}
                let key=self.patterns[i].as_str();
                let start=end-key.len();
                let left=!text[..start].chars().next_back().is_some_and(char::is_alphanumeric);
                let right=!text[end..].chars().next().is_some_and(char::is_alphanumeric);
                starts[i][if !left {2} else if right {0} else {1}]=Some(start);
                if self.count==1 && left && right {
                    best=start;
                    width=key.chars().count();
                    break;
                }
                let step=key.chars().next().unwrap().len_utf8();
                next[i]=lower[start+step..].find(key).map_or(usize::MAX,|at|at+end+step);
            }
            if self.count==1 && starts[0][0].is_some() {break;}
            let (mut start,mut weight,mut covered)=(end,0,0);
            for i in 0..self.count {
                for (p,points) in starts[i].iter().zip([4,2,1]) {
                    if let Some(p)=*p {
                        if end-p>4*LEN || (end-p>LEN && (ascii || text[p..end].chars().count()>LEN)) {continue;}
                        start=start.min(p);
                        weight+=if self.patterns[i].contains(char::is_whitespace) {2*points} else {points};
                        covered+=1;
                        break;
                    }
                }
            }
            let length=if ascii {end-start} else {text[start..end].chars().count()};
            let rank=(weight,covered,std::cmp::Reverse(length));
            if rank>score {score=rank;best=start;width=length;}
        }
        let padding=(LEN-width)/3;
        let (left,right)=if ascii {
            let left=best.saturating_sub(padding).min(text.len()-LEN);
            (left,left+LEN)
        } else {
            let left=if padding==0 {best} else {
                text[..best].char_indices().rev().nth(padding-1).map_or(0,|(i,_)|i)
            };
            match text[left..].char_indices().nth(LEN) {
                Some((len,_))=>(left,left+len),
                None=>(text.char_indices().rev().nth(LEN-1).unwrap().0,text.len()),
            }
        };
        let span=&text[left..right];
        let at=left+span.len()-span.trim_start().len();
        render(text,at..at+span.trim().len())
    }
}

fn search_views(db:Option<&Connection>,segments:&[Slice<'_>],docs:u64,tokens:u64,q:&Search)
    ->Result<Option<Value>> {
    let start = Instant::now();
    if segments.is_empty() || q.vector.is_some() || q.arabic || q.explore
        || (!q.lexical && (std::env::var_os("SIFT_EMBED_URL").is_some()
            || std::env::var_os("SIFT_RERANK_URL").is_some()))
        || (q.lexical && std::env::var("SIFT_EXPAND").as_deref()==Ok("1")
            && std::env::var("SIFT_CHAMPIONS").as_deref()==Ok("1")) {
        return Ok(None);
    }
    let limit = if q.limit==0 { 10 } else { q.limit };
    ensure!(limit<=MAX_LIMIT && q.offset<=MAX_OFFSET, "limit <= 100 and offset <= 1000");
    let end = q.offset+limit;
    let plan = Plan::parse(q)?;
    if !plan.filters.is_empty() || plan.recent || plan.literals.iter().any(|a|a.prefix) {
        return Ok(None);
    }
    let atoms = plan.atoms()?;
    let Some(keys) = atoms.iter().map(|a|compile15::key(&a.terms,a.field))
        .collect::<Option<Vec<_>>>() else { return Ok(None); };
    let compact = match db { Some(db)=>crate::seal19::any(db)?, None=>false };
    if compact && atoms.iter().any(|a|a.field.is_some())
        && segments.iter().any(|s|matches!(s,Slice::Cold(_))) {return Ok(None);}
    let wanted = if q.evidence_only { 0 } else { end };
    let Some((points,count,partial)) = rank_views(db,segments,docs,tokens,&plan,&atoms,&keys,wanted,store::now())?
        else { return Ok(None); };

    let mut anchors = plan.terms.clone();
    anchors.sort_by_key(|s|std::cmp::Reverse(s.len()));
    let locator=if db.is_none() && !q.evidence && !q.evidence_only {
        Anchors::build(&anchors)
    } else {None};
    let mut hits = Vec::with_capacity(limit);
    let mut verified = 0;
    for p in points.iter().skip(if q.evidence_only {0} else {q.offset}) {
        let hydrated;
        let inspect=q.evidence || q.evidence_only;
        let d=match segments[p.segment as usize] {
            Slice::Hot(seg,_,true) if !inspect || db.is_none()=>{
                let i=p.doc as usize;
                let d=&seg.index.docs[i];
                if inspect && seg.index.quotes.ends[i]!=seg.index.quotes.ends[i+1] {
                    hydrated=seg.index.quotes.hydrate(i,d);
                    &hydrated
                } else {d}
            }
            _=>{
                let Some(row)=load_document(db.context("missing shared source")?,p.id,inspect)?
                    else {return Ok(None);};
                hydrated=row;
                &hydrated
            }
        };
        let (proof,snippet) = match (&locator,segments[p.segment as usize]) {
            (Some(fast),Slice::Hot(seg,_,true)) if !d.display.is_empty() &&
                (if fast.unicode {&seg.aligned_display} else {&seg.simple_display})
                    .get(p.doc as usize)==Some(&true)=>(None,fast.snippet(&d.display)),
            (_,Slice::Hot(seg,_,true)) if !inspect=>{
                let mut snippet=crate::passage::excerpt(&d.display,&anchors);
                if snippet.is_empty() {
                    if let Some((_,q))=seg.index.quotes.iter(p.doc as usize).next() {
                        snippet=crate::passage::excerpt(q,&anchors);
                    }
                }
                (None,snippet)
            }
            _=>super::excerpt(d,&plan,&anchors,inspect,q.evidence_only,false),
        };
        if q.evidence_only {
            if proof.is_none() { continue; }
            verified+=1;
            if verified>end { break; }
            if verified<=q.offset { continue; }
        }
        hits.push(Hit {
            id:p.id, url:d.url.clone(), title:d.title.clone(),
            lang:d.lang.clone(), tier:d.tier.clone(), timestamp:d.timestamp, score:p.score,
            seo:d.seo, pagerank:d.pagerank, snippet, evidence:proof, source_group:None
        });
    }
    let more = if q.evidence_only { verified>end } else { count>end };
    let warnings: &[&str] = if compact { &[crate::seal19::WARNING] } else { &[] };
    Ok(Some(json!({
        "engine":"atlas-balanced", "partial":partial || compact, "query":q.q,
        "results":hits, "limit":limit, "offset":q.offset, "candidates":count,
        "has_more":more && end<=MAX_OFFSET, "window_limited":more && end>MAX_OFFSET,
        "semantic":false, "reranked":false, "explore":false, "warnings":warnings,
        "elapsed_ms":start.elapsed().as_secs_f64()*1000.0
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Range;

    fn fixture(range:Range<u32>) -> Atlas {
        let start=range.start;
        let mut columns=Columns::new();
        let docs=range.map(|i| {
            let local=i-start;
            let len=match i { 0..=849=>20, 850..=1899=>2000, _=>120000 }+i%17;
            columns.entry("a".into()).or_default().push((local,5*(1+i%19)));
            if i%3!=0 { columns.entry("b".into()).or_default().push((local,2*(1+i%29))); }
            if i%7==0 { columns.entry("c".into()).or_default().push((local,25)); }
            Doc {
                len, timestamp:i64::MAX, quality:(i%4) as f64/4.0, seo:0.125,
                pagerank:(i%7) as f64/8.0, digest:[0;32], display:"a".into(),
                url: format!("https://example.test/{i}"), title:String::new(),
                tier:"full".into(), lang:"en".into(), quotes:vec![]
            }
        }).collect::<Vec<_>>();
        let lens = docs.iter().map(|d|d.len).collect::<Vec<_>>();
        let avg = lens.iter().map(|&n|n as f64).sum::<f64>() / docs.len() as f64;
        Atlas { docs, lens, avg, columns, profile:Profile::Balanced }
    }

    fn seg(range:Range<u32>) -> Result<Arc<Segment>> {
        let ids = range.clone().map(|n|i64::from(n)*11+41).collect();
        Ok(Arc::new(Segment::new(fixture(range),ids)?))
    }

    #[test]
    fn disk_and_resident_runs_merge_tied_interleaved_ids_and_masks() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let mut store=store::Store::open(tmp.path(),None)?;
        crate::atlas_feed::init(&store.db,true)?;
        for i in 1..=6 {
            store.put(store::Document {
                url:format!("https://example.test/items/{i}"),
                title:"Test record".into(), lang:"en".into(), timestamp:123,
                text:format!("stellar field item{i}{}",if i&1==0 {" red"} else {" sky"}),
                ..store::Document::default()
            })?;
        }
        let mut sets=Vec::new();
        for first in [2,1] {
            let path=tmp.path().join(format!("part-{first}"));
            let ids=vec![first,first+2,first+4];
            let mut columns=Columns::new();
            let rows=vec![(0,5),(1,5),(2,5)];
            columns.insert("stellar".into(),rows.clone());
            columns.insert("field".into(),rows.clone());
            if first==2 {columns.insert("red".into(),rows);}
            crate::atlas_file::write(&path,&[10,100,10],&columns)?;
            assert!(Run::open(&path,ids.clone(),vec![1,0],false,&store.db).is_err());
            sets.push((path,ids));
        }
        // Each run retires ordinal 1, including its unusually large norm.
        for mode in [[true,true],[false,false],[false,true]] {
            let mut runs=Vec::new();
            for ((path,ids),resident) in sets.iter().zip(mode) {
                let base=Run::open(path,ids.clone(),vec![],resident,&store.db)?;
                let run=base.remask(vec![2])?;
                assert_eq!((base.len(),base.tokens()),(3,120));
                assert!(Arc::ptr_eq(&base.directory,&run.directory));
                assert!(run.remask(vec![0]).is_err());
                assert_eq!((run.len(),run.tokens(),run.is_disk()),(2,20,!resident));
                assert!(run.may_contain("stellar"));
                runs.push(Arc::new(run));
            }
            for (query,expected) in [("stellar",vec![1,2,5,6]),("stellar -red",vec![1,5]),
                                     ("stellar red",vec![2,6]),
                                     (r#""stellar field""#,vec![1,2,5,6]),
                                     (r#""stellar field" -red"#,vec![1,5])] {
                let q=Search{q:query.into(),lexical:true,..Search::default()};
                let page=search_runs(&store.db,&runs,4,40,&q)?.unwrap();
                assert_eq!(page["partial"],false);
                let ids=page["results"].as_array().unwrap().iter()
                    .map(|hit|hit["id"].as_i64().unwrap()).collect::<Vec<_>>();
                assert_eq!(ids,expected);
            }
            // No new run is published during PageRank maintenance. Honor
            // the caller's transaction and restore cached scores on rollback.
            let q=Search{q:"stellar".into(),lexical:true,..Search::default()};
            let tx=store.db.unchecked_transaction()?;
            tx.execute("UPDATE ranks SET pagerank=1 WHERE id=6",[])?;
            let changed=search_runs(&tx,&runs,4,40,&q)?.unwrap();
            assert_eq!(changed["results"][0]["id"],6);
            assert_eq!(changed["results"][0]["pagerank"],1.0);
            tx.rollback()?;
            let restored=search_runs(&store.db,&runs,4,40,&q)?.unwrap();
            assert_eq!(restored["results"][0]["id"],1);
        }
        Ok(())
    }

    #[test]
    fn tape_overlaps_boundaries_and_field_weights()->Result<()> {
        let tape=Tape::new(&store::Document {
            text:"beta beta beta betamax café energy".into(),
            title:"Beta beta".into(),url:"https://beta.beta/".into(),
            ..store::Document::default()
        })?;
        assert_eq!(tape.frequency("\0beta\0beta\0"),37);
        assert_eq!(tape.frequency("\0energy\0beta\0"),0);
        assert_eq!(tape.frequency("\0cafe\0energy\0"),5);
        assert_eq!(tape.frequency("\0beta\0beta\0beta\0"),5);
        Ok(())
    }

    #[test]
    fn phrase_verification_budget_spans_runs_and_protects_exclusions() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let mut store=store::Store::open(tmp.path(),None)?;
        crate::atlas_feed::init(&store.db,true)?;
        let mut runs=Vec::new();
        for first in [1i64,26] {
            let ids=(first..first+25).collect::<Vec<_>>();
            for id in &ids {
                store.put(store::Document {
                    url:format!("https://example.test/items/{id}"),
                    title:"Test record".into(), lang:"en".into(), timestamp:123,
                    text:format!("stellar field item{id}"), ..store::Document::default()
                })?;
            }
            let path=tmp.path().join(format!("part-{first}"));
            let mut columns=Columns::new();
            for key in ["stellar","field"] {
                columns.insert(key.into(),(0..25).map(|d|(d,5)).collect());
            }
            crate::atlas_file::write(&path,&[10;25],&columns)?;
            runs.push(Arc::new(Run::open(&path,ids,vec![],first==1,&store.db)?));
        }
        let mut q=Search{q:r#""stellar field""#.into(),lexical:true,..Search::default()};
        let result=search_runs(&store.db,&runs,50,500,&q)?.unwrap();
        assert_eq!(result["partial"],true);
        assert_eq!(result["candidates"],48);
        q.q=r#"stellar -"stellar field""#.into();
        assert!(search_runs(&store.db,&runs,50,500,&q)?.is_none());
        Ok(())
    }

    #[test]
    fn intersection_lanes_and_scalar_tails_match_binary_search() {
        for n in [0u32,1,3,4,5,7,17,63,64,65,257] {
            for step in [1u32,2,3,4,13,113] {
                let a=(0..n).filter(|i|i%3!=1).map(|i|(u32::MAX-n+i,2*i+1)).collect::<Rows>();
                let b=(0..n).filter(|i|i%step==0).map(|i|(u32::MAX-n+i,3*i+2)).collect::<Rows>();
                for (x,y) in [(&a,&b),(&b,&a),(&a,&a)] {
                    let expected=x.iter().filter_map(|&(d,w)|y.binary_search_by_key(&d,|v|v.0)
                        .ok().map(|j|(d,w,y[j].1))).collect::<Vec<_>>();
                    let mut actual=vec![];
                    intersect(x,y,|d,w,v|{actual.push((d,w,v));true});
                    assert_eq!(actual,expected);
                    actual.clear();
                    intersect(x,y,|d,w,v|{actual.push((d,w,v));actual.len()<5});
                    assert_eq!(actual,expected[..expected.len().min(5)]);
                }
            }
        }
    }

    #[test]
    fn projection_order_preserves_last_u16_and_wider_ordinals() {
        for n in [65_535u32,65_536,65_537] {
            let order=Order::new((0..n).rev().collect());
            assert_eq!(matches!(&order,Order::Short(_)),n<=65_536);
            let mut seen=Vec::new();
            for block in 0..(n as usize).div_ceil(BLOCK) {
                order.visit(block,|i|seen.push(i));
            }
            assert!(seen.into_iter().eq((0..n).rev()));
        }
    }

    #[test]
    fn packed_quotes_preserve_offsets_empty_docs_unicode_and_evidence()->Result<()> {
        let docs=||vec![Doc::default(),
            Doc{display:"lead".into(),quotes:vec![(0,"lead".into()),(70_000,"Café".into()),
                (80_000,"الجسر".into())],tier:"passage".into(),digest:[7;32],..Default::default()},
            Doc::default(),Doc{quotes:vec![(5,"ending".into())],..Default::default()}];
        let mut packed=docs();
        let pool=QuotePool::pack(&mut packed)?;
        for (i,d) in docs().into_iter().enumerate() {
            assert!(packed[i].quotes.is_empty());
            assert_eq!(pool.hydrate(i,&packed[i]),d);
        }
        let mut index=fixture(0..1);
        index.docs[0].display=String::new();
        index.docs[0].quotes=vec![(73,"a bridge".into())];
        let segments=[Arc::new(Segment::new(index,vec![4])?)];
        for strict in [false,true] {
            let q=Search{q:"a".into(),lexical:true,evidence_only:strict,..Default::default()};
            let page=search_segments(&segments,&q)?.unwrap();
            assert_eq!(page["results"][0]["id"],4);
            assert_eq!(page["results"][0]["snippet"],"a bridge");
        }
        Ok(())
    }

    #[test]
    fn indexed_tapes_obey_fifo_byte_count_and_source_identity() {
        let tape=||Tape{fields:Default::default(),cost:256};
        let mut tapes=Tapes::default();
        for i in 0..300u32 {tapes.insert((1,i),tape(),256*300);}
        assert_eq!((tapes.entries.len(),tapes.bytes),(256,256*256));
        assert!(!tapes.entries.contains_key(&(1,43)));
        assert!(tapes.entries.contains_key(&(1,44)));
        tapes.insert((2,299),tape(),512);
        assert!(tapes.entries.contains_key(&(1,299)));
        assert!(tapes.entries.contains_key(&(2,299)));
        tapes.insert((3,299),tape(),255);
        assert_eq!((tapes.entries.len(),tapes.bytes),(2,512));
    }

    #[test]
    fn adaptive_verification_matches_normalized_tapes()->Result<()> {
        let mut d=Doc {display:"A-a a A!! aba B. b".into(),title:"A A B".into(),
            url:"https://a.a/A-b".into(),quotes:vec![(0,"a a".into()),(100,"B A a".into())],
            ..Default::default()};
        let mut tape=Tape::new(&store::Document {
            text:d.display.clone(),title:d.title.clone(),url:d.url.clone(),..Default::default()
        })?;
        tape.append_quote(&d.quotes[1].1)?;
        let pool=QuotePool::pack(std::slice::from_mut(&mut d))?;
        for q in ["a a","a a a","a b","a b a","b b","b b b","aba b","b https"] {
            let terms=crate::tokenize::words(q)?;
            let needle=format!("\0{}\0",terms.join("\0"));
            assert_eq!(direct_frequency(&d,&terms,pool.iter(0)),Some(tape.frequency(&needle)));
        }
        d.display="café".into();
        assert_eq!(direct_frequency(&d,&["a".into(),"a".into()],pool.iter(0)),None);
        Ok(())
    }

    #[test]
    fn block_pruning_keeps_counts_before_saturation_under_masks()->Result<()> {
        let run=seg(0..701)?;
        let mut mask=vec![0u8;88];
        for i in (0..701).step_by(5) {mask[i/8]|=1<<(i%8);}
        let view=Slice::Hot(&run,&mask,true);
        let keys=vec!["b".to_owned(),"c".to_owned()];
        let a=run.index.columns.get("b").unwrap();
        let b=run.index.columns.get("c").unwrap();
        for mode in [Pair::Both,Pair::Either,Pair::Except] {
            let count=(0u32..701).filter(|&i|i%5!=0 && match mode {
                Pair::Both=>i%3!=0 && i%7==0,
                Pair::Either=>i%3!=0 || i%7==0,
                Pair::Except=>i%3!=0 && i%7!=0,
            }).count();
            for floor in [0.0,0.5,10.0] {
                let mut out=Window::new(8);
                out.floor=floor;
                two(&mut out,0,view,mode,&keys,&[a,b],100.0,&[0.1,1.0]);
                assert_eq!(out.count,count);
                if floor==10.0 {assert!(out.points.is_empty());}
            }
        }
        Ok(())
    }

    #[test]
    fn envelope_bounds_hold_at_and_between_knots_and_after_large_drift() {
        let index = fixture(0..4096);
        let rows = &index.columns["a"];
        let m = index.avg;
        let p = Projection::build(rows,&index.lens,m);
        for x in [1.0,1.1,199.0,m*0.49,m*0.5,m*0.8,m,m*1.1,m*2.0,m*2.1,4_194_304.0] {
            for (i,chunk) in rows.chunks(BLOCK).enumerate() {
                let ceiling=p.block_max(i,m,x,1.0);
                assert!(chunk.iter().all(|&(d,w)|
                    packed::saturation(w,norm(index.lens[d as usize],x))<=ceiling));
            }
            let mut max: f64 = 0.0;
            for i in (0..p.knots.len()).rev() {
                p.order.visit(i,|entry|{
                    let (d,w)=rows[entry as usize];
                    max=max.max(packed::saturation(w,norm(index.lens[d as usize],x)));
                });
                assert!(max<=p.ceiling(i,m,x,1.0));
            }
        }
    }

    #[test]
    fn partitioning_and_pruning_match_exhaustive_rank_including_ties() -> Result<()> {
        let monolithic=fixture(0..4096);
        let segments=[seg(0..850)?,seg(850..1900)?,seg(1900..4096)?];
        for q in ["a","b","a b","a OR b","a -b","-b a","a OR a","(a AND b) OR c","(c OR b) -a"] {
            let plan=Plan::parse(&Search { q:q.into(), ..Search::default() })?;
            let atoms=plan.atoms()?;
            let keys=atoms.iter().map(|a|compile15::key(&a.terms,a.field).unwrap()).collect::<Vec<_>>();
            let (expected,miss)=monolithic.rank(&plan)?;
            assert!(miss.is_empty());
            for k in [1,10,113,1099,0] {
                let (seen,count,partial)=rank(&segments,&plan,&atoms,&keys,k,store::now())?.unwrap();
                assert!(!partial);
                assert_eq!(count,expected.len());
                assert_eq!(seen.len(),if k==0 {count} else {count.min(k)});
                for (p,e) in seen.iter().zip(&expected) {
                    let id=segments[p.segment as usize].ids[p.doc as usize];
                    assert_eq!(id,(e.id-1)*11+41,"{q}, {k}");
                    assert_eq!(p.score,e.score,"{q}, {k}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn resident_frontier_matches_lexical_cut_boosts_and_ties_after_removal()->Result<()> {
        // Put weak ranges first and interleave a tiny unprojected delta.
        let mut segments=[seg(2100..4096)?,seg(50..850)?,seg(0..50)?,seg(850..2100)?];
        for s in &mut segments {Arc::get_mut(s).unwrap().draft=true;}
        for step in [2,7,67] {
            let removed=(0..4096i64).step_by(step).map(|d|41+d*11).collect::<BTreeSet<_>>();
            let masks=segments.iter().map(|s|s.mask_draft(&removed)).collect::<Vec<_>>();
            let docs=masks.iter().map(|m|m.1).sum::<u64>();
            let tokens=masks.iter().map(|m|m.2).sum::<u64>();
            let avg=tokens as f64/docs as f64;
            let views=segments.iter().zip(&masks).map(|(s,m)|Slice::Hot(s,&m.0,true)).collect::<Vec<_>>();
            for term in ["a","b","c"] {
                let mut all=Vec::new();
                for (i,s) in segments.iter().enumerate() {
                    for &(d,w) in s.index.columns.get(term).unwrap() {
                        if !views[i].hidden(d) {
                            all.push((i,d,w));
                        }
                    }
                }
                let idf=packed::inverse_frequency(docs,all.len() as u64);
                let mut oracle=all.iter().map(|&(i,d,w)| {
                    let score=idf*packed::saturation(w,norm(views[i].lens()[d as usize],avg));
                    Point{score,doc:d,segment:i as u32,id:views[i].id(d)}
                }).collect::<Vec<_>>();
                oracle.sort_unstable_by(cmp);
                oracle.truncate(WINDOW);
                for point in &mut oracle {
                    let d=&segments[point.segment as usize].index.docs[point.doc as usize];
                    point.score*=Candidate{timestamp:d.timestamp,quality:d.quality,seo:d.seo,
                        pagerank:d.pagerank,..Candidate::default()}.boost(0);
                }
                oracle.sort_unstable_by(cmp);
                for wanted in [0,1,10,113,1099] {
                    let (hits,count,partial)=best_first(&views,term,docs,avg,wanted,0)?;
                    assert_eq!(count,all.len().min(WINDOW));
                    assert!(!partial);
                    assert_eq!(hits.len(),if wanted==0 {count} else {count.min(wanted)});
                    for (a,b) in hits.iter().zip(&oracle) {
                        assert_eq!((a.id,a.score),(b.id,b.score),"{step} {term} {wanted}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn mixed_phrase_repair_preserves_known_weights_and_ignores_gaps_and_retirements()->Result<()> {
        let mut index=fixture(0..132);
        index.columns.insert("north".into(),(0..132).map(|i|(i,5)).collect());
        index.columns.insert("shore".into(),(0..132).map(|i|(i,5)).collect());
        index.columns.insert("^north shore".into(),(0..128).map(|i|(i,25)).collect());
        for d in &mut index.docs {d.display="north shore".into();}
        index.docs[128].display="café north ".into();
        index.docs[128].quotes=vec![("café ".len(),"north shore".into())];
        extend_preview(&mut index.docs[128]);
        assert_eq!(index.docs[128].display,"café north shore");
        index.docs[129].display="north ".into();
        index.docs[129].quotes=vec![(81,"shore".into())];
        extend_preview(&mut index.docs[129]);
        assert_eq!(index.docs[129].display,"north ");
        index.docs[130].display="north ".into();
        index.docs[130].quotes=vec![(0,"south shore".into())];
        extend_preview(&mut index.docs[130]);
        assert_eq!(index.docs[130].display,"north ");
        let mut segment=Segment::new(index,(1..=132).collect())?;
        segment.draft=true;
        segment.uncertain.insert("^north shore".into());
        let (mask,docs,tokens)=segment.mask_draft(&BTreeSet::from([132]));
        let view=Slice::Hot(&segment,&mask,true);
        let mut budget=3;
        let known=segment.index.columns.get("^north shore").unwrap();
        let (added,truncated)=recover_phrase(None,view,&["north".into(),"shore".into()],&mut budget,known)?;
        assert_eq!(added,vec![(128,5)]);
        assert!(!truncated);
        assert_eq!(budget,0);
        let mut repaired=known.to_vec();
        repaired.extend(added);
        assert!(segment.projection("^north shore",&repaired).is_none());
        let q=Search{q:r#""north shore""#.into(),lexical:true,..Search::default()};
        let plan=Plan::parse(&q)?;
        let atoms=plan.atoms()?;
        let (hits,count,partial)=rank_views(None,&[view],docs,tokens,&plan,&atoms,
            &["^north shore".into()],0,0)?.unwrap();
        assert_eq!(count,129);
        assert!(partial && hits.iter().any(|p|p.id==129));
        assert!(hits.iter().all(|p|p.id<=129));
        Ok(())
    }

    #[test]
    fn paired_run_bounds_never_drop_a_possible_winner()->Result<()> {
        let run=seg(0..4096)?;
        let mut mask=vec![0u8;512];
        for i in (0..4096).step_by(7) {mask[i/8]|=1<<(i%8);}
        let view=Slice::Hot(&run,&mask,true);
        let keys=vec!["a".to_owned(),"b".to_owned()];
        let a=run.index.columns.get("a").unwrap();
        let b=run.index.columns.get("b").unwrap();
        for avg in [1.0,100.0,run.index.avg,2_000_000.0] {
            for idf in [[1e-6,1.0],[1.0,1e-6],[0.8,1.0]] {
                for mode in [Pair::Both,Pair::Either,Pair::Except] {
                    let mut truth=Vec::new();
                    for &(d,w) in a {
                        if view.hidden(d) {continue;}
                        let other=b.binary_search_by_key(&d,|v|v.0).ok();
                        if matches!(mode,Pair::Both) && other.is_none() ||
                            matches!(mode,Pair::Except) && other.is_some() {continue;}
                        let n=norm(view.lens()[d as usize],avg);
                        let mut score=idf[0]*packed::saturation(w,n);
                        if let Some(i)=other {score+=idf[1]*packed::saturation(b[i].1,n);}
                        truth.push((d,score));
                    }
                    // Simulate prior high-scoring runs. Once count is capped,
                    // pruning can ignore both weak singletons and whole runs.
                    for floor in [0.0,0.2,1.1,2.4,3.8,10.0] {
                        let mut out=Window::new(10);
                        out.count=WINDOW;
                        out.floor=floor;
                        // Compare the surviving lexical leaders against the
                        // independently scored subset above the same floor.
                        two(&mut out,0,view,mode,&keys,&[a,b],avg,&idf);
                        let mut expected=truth.iter().copied()
                            .filter(|&(_,score)|score*BOOST_BOUND>=floor).collect::<Vec<_>>();
                        expected.sort_unstable_by(|a,b|b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                        out.points.sort_unstable_by(cmp);
                        let n=expected.len().min(10);
                        assert!(out.points.len()>=n);
                        assert_eq!(out.points.iter().take(n).map(|p|(p.doc,p.score)).collect::<Vec<_>>(),expected[..n]);
                        if floor==10.0 {assert!(out.points.is_empty());}
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn relative_offsets_preserve_wide_and_reserved_coordinates() {
        let mut table=Offsets::new(67);
        let mut expected=Vec::new();
        for group in 0..4 {
            for j in 0..16 {
                let (x,y)=match group {
                    0=>(j*512,j*32768),
                    1=>(j*2000,j*32),
                    2=>(j*100,j*100000),
                    _=>if j==0 {(0,0)} else {(8191,524287)},
                };
                let point=(group*100_000+x,group*2_000_000+y);
                table.push(point);
                expected.push(point);
            }
        }
        assert!(!table.wide.is_empty());
        for (i,(a,b)) in expected.into_iter().enumerate() {
            assert_eq!(table.get(i),(a as usize,b as usize));
        }
    }

    #[test]
    fn prefix_rank_boundaries_cover_compact_and_large_runs()->Result<()> {
        for n in [12,5000] {
            let mut columns=Columns::new();
            for i in 0..n {columns.insert(format!("key{i}"),vec![(0,i+1)]);}
            for k in ["","00","a","aa","être","ז","الطاقة","搜索","🍃"] {
                columns.insert(k.into(),vec![(0,1)]);
            }
            let packed=Dictionary::pack(columns.clone())?;
            assert_eq!(packed.prefix.is_empty(),n<4096);
            for (key,list) in columns {
                assert_eq!(packed.get(&key),Some(list.as_slice()));
            }
            for k in ["#","ab","key5001","🚀"] {assert!(packed.get(k).is_none());}
        }
        Ok(())
    }

    #[test]
    fn signal_cache_respects_sources_epochs_and_opt_out()->Result<()> {
        let s=next_source_id();
        let t=next_source_id();
        let mut calls=0;
        let mut read=|source,epoch,sets|signal(source,8,epoch,sets,||{
            calls+=1;
            Ok(Candidate {timestamp:calls,..Candidate::default()})
        }).map(|v|v.timestamp);
        assert_eq!(read(s,1,1)?,1);
        assert_eq!(read(s,1,1)?,1);
        assert_eq!(read(t,1,1)?,2);
        assert_eq!(read(s,2,1)?,3);
        assert_eq!(read(s,1,1)?,1);
        assert_eq!(read(s,1,0)?,4);
        Ok(())
    }

    #[test]
    fn draft_bag_preserves_unicode61_frequencies() -> Result<()> {
        let giant=format!("{} News {}","X".repeat(33_000),"é".repeat(17_000));
        for text in ["A-b_C,D;X\r\n Café́ Café́ عربي NEWS i\u{307} İ", "İSTANBUL foo’s Foo-Bar",
                     "A&K T'A ㎀ 仮名123 .NET 123ֶ4", "A B b ! e\u{301} éx@ex.com", &giant] {
            let mut observed=Vec::new();
            draft_bag(text,|word|observed.push(word.to_owned()))?;
            let mut expected=crate::tokenize::stream_words(text)?;
            expected.sort_unstable();
            observed.sort_unstable();
            assert_eq!(observed,expected);
        }
        Ok(())
    }

    #[test]
    fn disjoint_passages_preserve_adjacency_only_inside_each_interval() -> Result<()> {
        let mut tape=Tape::new(&store::Document{text:"north shore".into(),..Default::default()})?;
        tape.append_quote("station radio")?;
        tape.append_quote("telescope station")?;
        assert_eq!(tape.frequency("\0station\0radio\0"),5);
        assert_eq!(tape.frequency("\0shore\0station\0"),0);
        assert_eq!(tape.frequency("\0radio\0telescope\0"),0);
        Ok(())
    }

    #[test]
    fn unicode_byte_locator_respects_scalar_offsets() {
        assert!(!aligned_display("École"));
        assert!(!aligned_display("العَرب"));
        assert!(!aligned_display("ς"));
        for pad in ["punctuation. ","électricité, ","تجربة ","今日新闻"] {
            let gap=pad.repeat(125);
            let text=format!("{gap} العربية جامعة {gap} información 新新新闻 {gap} énergie معلومات {gap}");
            assert!(aligned_display(&text));
            for keys in [vec!["جامعة"],vec!["énergie","INFORMACIÓN"],vec!["جامعة","معلومات"],
                         vec!["新新"],vec!["新闻","énergie"],vec!["信息"],vec!["énergie","ÉNERGIE"]] {
                let terms=keys.iter().map(|k|k.to_string()).collect::<Vec<_>>();
                let fast=Anchors::build(&terms).unwrap();
                assert_eq!(fast.snippet(&text),crate::passage::excerpt(&text,&terms));
            }
        }
    }

    #[test]
    fn byte_locator_preserves_display_spans() {
        assert!(!simple_display("İstanbul"));
        assert!(!simple_display("énergie\u{0301}"));
        for pad in ["punctuation. ","électricité, ","تجربة "] {
            for n in [0,5,21,30,85,200] {
                let gap=pad.repeat(n);
                let text=format!("  {gap}cartography HOMEpage foo foo {gap} car {gap} home PAGE {gap}foo foo foo   ");
                assert!(simple_display(&text));
                for keys in [vec!["home"],vec!["home","page"],vec!["home page","page"],
                    vec!["home","HOME"],vec!["car"],vec!["foo foo"],vec!["fo","foo"],vec!["absent"]] {
                    let terms=keys.iter().map(|k|k.to_string()).collect::<Vec<_>>();
                    let fast=Anchors::build(&terms).unwrap();
                    assert_eq!(fast.snippet(&text),crate::passage::excerpt(&text,&terms));
                }
            }
        }
    }

    #[test]
    fn merged_phrase_certainty_is_local_to_each_key() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let mut parts=Vec::new();
        for (start,tail) in [(41,"white sand"),(51,"sand white")] {
            let ids=vec![start,start+1];
            let texts=[format!("station blue sky {tail}"),format!("station sky blue sand white {start}")];
            let docs=ids.iter().zip(texts).map(|(id,text)|store::Document {
                url:format!("https://example.test/items/{id}"),lang:"en".into(),
                text, quality:0.5,timestamp:123,..store::Document::default()
            }).collect::<Vec<_>>();
            let digests=docs.iter().map(|d| {
                let mut h=blake3::Hasher::new();
                for word in d.text.split_whitespace() {h.update(word.as_bytes());h.update(&[0]);}
                *h.finalize().as_bytes()
            }).collect::<Vec<_>>();
            let path=tmp.path().join(format!("part-{start}"));
            std::fs::write(&path,crate::atlas16::encode_draft(&docs,&digests,&[(0.0,0.0);2])?)?;
            parts.push((path,ids));
        }
        let (ids,data)=crate::atlas16::merge_drafts(&parts,&BTreeSet::new())?;
        let path=tmp.path().join("merged");
        std::fs::write(&path,data)?;
        let segments=[Arc::new(Segment::open_draft(&path,ids)?)];
        let search=|s:&str|search_draft(&segments,&[Vec::new()],4,segments[0].tokens,
            &Search{q:s.into(),lexical:true,..Search::default()});
        let covered=search(r#"station -"blue sky""#)?;
        assert_eq!(covered["partial"],false);
        assert_eq!(covered["candidates"],2);
        let uncertain=search(r#"station -"white sand""#)?;
        assert_eq!(uncertain["partial"],true);
        assert_eq!(uncertain["candidates"],0);
        let known=search(r#""white sand""#)?;
        assert_eq!(known["partial"],true);
        assert_eq!(known["results"][0]["id"],41);
        Ok(())
    }

    #[test]
    fn draft_exclusions_use_only_proven_runs_and_ignore_retired_ids() -> Result<()> {
        let mut segments=[seg(0..1)?,seg(1..10)?];
        for s in &mut segments {Arc::get_mut(s).unwrap().draft=true;}
        let q=Search { q:"a -b".into(), lexical:true, ..Search::default() };
        let mut masks=[Vec::new(),Vec::new()];
        let total=segments.iter().map(|s|s.tokens).sum();
        let result=search_draft(&segments,&masks,10,total,&q)?;
        assert_eq!(result["partial"],true);
        assert_eq!(result["candidates"],3);
        Arc::get_mut(&mut segments[0]).unwrap().exact_words=true;
        let result=search_draft(&segments,&masks,10,total,&q)?;
        assert_eq!(result["partial"],false);
        assert_eq!(result["candidates"],4);
        let (mask,docs,tokens)=segments[1].mask_draft(&BTreeSet::from([41+11*3]));
        masks[1]=mask;
        let result=search_draft(&segments,&masks,docs+1,tokens+segments[0].tokens,&q)?;
        assert_eq!(result["candidates"],3);
        assert!(result["results"].as_array().unwrap().iter().all(|hit|hit["id"]!=74));
        Arc::get_mut(&mut segments[1]).unwrap().uncertain.insert("b".into());
        let result=search_draft(&segments,&masks,docs+1,tokens+segments[0].tokens,&q)?;
        assert_eq!(result["partial"],true);
        assert_eq!(result["candidates"],1);
        assert_eq!(result["results"][0]["id"],41);
        Ok(())
    }

    #[test]
    fn missing_exclusions_require_a_one_sided_proof() -> Result<()> {
        let mut small=Segment::new(fixture(0..1),vec![41])?;
        assert!(small.with_gaps("broken").is_err());
        small=Segment::new(fixture(0..1),vec![41])?;
        small.gaps=vec![129;compile15::GAP_CELLS];
        assert!(!small.certifies_absent("^a b") && !small.certifies_absent(":1b"));
        let q=Search { q:"a -b".into(), lexical:true, ..Search::default() };
        let mut segments=[Arc::new(small),seg(1..10)?];
        let result=search_segments(&segments,&q)?.unwrap();
        assert_eq!(result["partial"],false);
        assert_eq!(result["candidates"],4);
        Arc::get_mut(&mut segments[0]).unwrap().gaps[compile15::gap_cell("b")]=1;
        assert!(search_segments(&segments,&q)?.is_none());
        Ok(())
    }

    #[test]
    fn stable_ids_evidence_paging_and_fallback() -> Result<()> {
        let segments=[seg(0..1)?,seg(1..10)?];
        let packed=&segments[1].index.columns;
        let expected=fixture(1..10);
        for k in ["","a","aa","b","bc","c","z","ب"] {
            assert_eq!(packed.get(k),expected.columns.get(k).map(Vec::as_slice));
        }
        let query=|text:&str|Search { q:text.into(), lexical:true, ..Search::default() };
        for s in ["a -b","b*",r#""a b c d""#,"a lang:en","a AND unseen"] {
            assert!(search_segments(&segments,&query(s))?.is_none());
        }
        let full=search_segments(&segments,&query("a"))?.unwrap();
        let page=search_segments(&segments,&Search {
            evidence_only:true, limit:3, offset:4, ..query("a")
        })?.unwrap();
        assert_eq!(page["has_more"],true);
        assert_eq!(page["results"].as_array().unwrap().len(),3);
        for i in 0..3 {
            assert_eq!(page["results"][i]["id"],full["results"][i+4]["id"]);
            assert_eq!(page["results"][i]["evidence"]["spans_cover_query"],true);
        }
        assert!(Segment::new(fixture(0..2),vec![3,3]).is_err());
        assert!(Segment::new(fixture(0..2),vec![1]).is_err());
        assert!(search_segments(&[seg(1..4)?,seg(3..8)?],&query("a")).is_err());
        Ok(())
    }
}
