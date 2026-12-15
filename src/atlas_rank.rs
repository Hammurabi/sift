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
use std::collections::{BTreeMap,BTreeSet};
use std::mem::size_of;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

const BLOCK: usize = 64;

// The reciprocal BM25 saturation, after subtracting its constant term,
// is proportional to (x + 3L) / w at global mean length x. Each posting
// is a line in x. The lower envelope of any suffix is concave, so chords
// of that envelope cannot exceed its true minimum. One local index thus
// works even as other segments change the global normalization.
struct Projection {
    order: Vec<u32>,
    // Suffix minima at x=0, m/2, m and 2m, then the least slope.
    knots: Vec<[f64; 5]>,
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
        Self { order, knots }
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

// A second SQLite-like object graph of individually allocated posting
// lists and keys would dominate tiny columns. Keep one sorted byte array,
// one contiguous row array, and two 32-bit offsets per key. A sentinel
// closes both final slices. Compression and on-disk verification stay
// shared with the existing standalone reader.
struct Dictionary {
    bounds: Vec<(u32,u32)>,
    keys: Vec<u8>,
    rows: Rows,
}

impl Dictionary {
    fn pack(columns:super::Columns) -> Result<Self> {
        let bytes = columns.keys().map(String::len).sum::<usize>();
        let count = columns.values().map(Vec::len).sum::<usize>();
        ensure!(bytes<=u32::MAX as usize && count<=u32::MAX as usize,
            "oversized resident Atlas dictionary");
        let mut keys = Vec::with_capacity(bytes);
        let mut rows = Vec::with_capacity(count);
        let mut bounds = Vec::with_capacity(columns.len()+1);
        bounds.push((0,0));
        for (k,v) in columns {
            keys.extend_from_slice(k.as_bytes());
            rows.extend_from_slice(&v);
            bounds.push((keys.len() as u32,rows.len() as u32));
        }
        Ok(Self { bounds, keys, rows })
    }

    fn get(&self, key:&str) -> Option<&[(u32,u32)]> {
        let (mut lo,mut hi)=(0,self.bounds.len()-1);
        while lo<hi {
            let i=(lo+hi)/2;
            let (a,b)=self.bounds[i];
            let (c,d)=self.bounds[i+1];
            match self.keys[a as usize..c as usize].cmp(key.as_bytes()) {
                Ordering::Less => lo=i+1,
                Ordering::Greater => hi=i,
                Ordering::Equal => return Some(&self.rows[b as usize..d as usize]),
            }
        }
        None
    }
}

struct Resident {
    docs:Vec<Doc>,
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
    memory: usize,
}

impl Segment {
    pub fn open(path:&Path, ids:Vec<i64>) -> Result<Self> {
        let index = Atlas::load(&read_file(path, MAX_FILE)?)?;
        Self::new(index, ids)
    }

    fn new(index:Atlas, ids:Vec<i64>) -> Result<Self> {
        ensure!(index.profile==Profile::Balanced, "live search requires Balanced segments");
        ensure!(ids.len()==index.docs.len() && !ids.is_empty() && ids[0]>0
                && ids.windows(2).all(|p| p[0]<p[1]), "invalid Atlas document map");
        let tokens = index.lens.iter().map(|&n| u64::from(n)).sum();
        let mut projected = BTreeMap::new();
        // Count capacities, not lengths. Allow for allocator headers, tree
        // occupancy, alignments and separately allocated strings and lists.
        let mut memory = 4096 + size_of::<Self>() + 8*ids.capacity()
            + size_of::<Doc>()*index.docs.capacity() + 4*index.lens.capacity();
        for d in &index.docs {
            memory += d.url.capacity()+d.title.capacity()+d.lang.capacity()
                + d.tier.capacity()+d.display.capacity()+6*32;
            memory += d.quotes.capacity()*size_of::<(usize,String)>();
            memory += d.quotes.iter().map(|(_,q)| q.capacity()+32).sum::<usize>();
        }
        for (k,rows) in &index.columns {
            if rows.len() >= 2*BLOCK {
                let p = Projection::build(rows, &index.lens, index.avg);
                memory += 256 + k.len() + 4*p.order.capacity() + 40*p.knots.capacity();
                projected.insert(k.clone(), p);
            }
        }
        let columns = Dictionary::pack(index.columns)?;
        memory += columns.keys.capacity() + 8*(columns.rows.capacity()+columns.bounds.capacity());
        let index = Resident { docs:index.docs, lens:index.lens, avg:index.avg, columns };
        Ok(Self { source_id:next_source_id(), index, ids, tokens, projected, memory, gaps:Vec::new() })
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
            Self::Hot(s,_,_)=>s.index.columns.get(key),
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

struct Window {
    points: Vec<Point>,
    count: usize,
    wanted: usize,
    floor: f64,
    tail: Option<Point>,
}

impl Window {
    fn new(wanted:usize) -> Self {
        Self { points:Vec::with_capacity(2*WINDOW), count:0, wanted, floor:0.0, tail:None }
    }

    #[inline]
    fn push(&mut self, segment:u32, doc:u32, id:i64, score:f64) {
        let p=Point { segment, doc, id, score };
        if self.tail.is_some_and(|tail|cmp(&p,&tail)!=Ordering::Less) {return;}
        if self.points.len()==2*WINDOW {
            // The first discarded item is a safe upper bound for
            // subsequent lexical losers, even with exact-score ties.
            self.tail=Some(*self.points.select_nth_unstable_by(WINDOW,cmp).1);
            self.points.truncate(WINDOW);
        }
        self.points.push(p);
    }

    // Once k lexical scores above the floor have been seen, the top k
    // boosted scores must also reach it, even after the lexical WINDOW
    // cut. Any replacement raised the lexical threshold and boosts are
    // in [1,1.20]. A skipped row cannot displace a winning row from that
    // window: everything it could displace has the same ceiling or lower.
    fn certify(&mut self) {
        if self.wanted>0 && self.floor==0.0 && self.points.len()>=self.wanted {
            self.floor = self.points[..self.wanted].iter()
                .map(|p|p.score).fold(f64::INFINITY, f64::min);
        }
    }

    fn finish(mut self, segments:&[Slice<'_>], db:Option<&Connection>, now:i64)
        -> Result<(Vec<Point>,usize)> {
        cut(&mut self.points,WINDOW);
        let mut signals=None;
        // Don't read any shared body until after the global lexical cut.
        // On disk even a very broad query needs at most WINDOW rank rows.
        for p in &mut self.points {
            let c=match segments[p.segment as usize] {
                Slice::Hot(seg,_,true)=>{
                    let d=&seg.index.docs[p.doc as usize];
                    Candidate { timestamp:d.timestamp,quality:d.quality,seo:d.seo,
                                pagerank:d.pagerank,..Candidate::default() }
                }
                Slice::Hot(_,_,false) | Slice::Cold(_)=>{
                    if signals.is_none() {
                        signals=Some(db.context("missing live index")?.prepare_cached(
                            "SELECT d.quality,d.timestamp,coalesce(r.seo,0.0),coalesce(r.pagerank,0.0)
                             FROM docs d LEFT JOIN ranks r ON r.id=d.id WHERE d.id=?")?);
                    }
                    let data=signals.as_mut().unwrap().query_row([p.id],|row|Ok(Candidate {
                        quality:row.get(0)?,timestamp:row.get(1)?,seo:row.get(2)?,pagerank:row.get(3)?,
                        ..Candidate::default()
                    })).optional()?;
                    let Some(c)=data else {p.score=0.0;continue;};
                    c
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
        if let Some(p) = hot.projected.get(key).filter(|_|out.wanted>0) {
            for (b, indices) in p.order.chunks(BLOCK).enumerate() {
                out.certify();
                if p.ceiling(b,hot.index.avg,avg,idf)*1.201 < out.floor { break; }
                for &idx in indices {
                    let (d,w) = list[idx as usize];
                    if !segment.hidden(d) {out.push(s,d,segment.id(d),value(d,w));}
                }
            }
            return;
        }
    }
    for &(d,w) in list {
        if !segment.hidden(d) {out.push(s,d,segment.id(d),value(d,w));}
    }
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

// Merge two increasing sparse axes directly instead of constructing a
// bitset and a vector of frequencies per candidate. Repeated terms receive
// their normal separate atom credits, even if both columns are shared.
fn two(out:&mut Window, s:u32, segment:Slice<'_>, mode:Pair, lists:&[&[(u32,u32)]],
       avg:f64, idf:&[f64]) {
    let (a,b) = (lists[0],lists[1]);
    let lens = segment.lens();
    let (mut i,mut j) = (0,0);
    while i<a.len() || j<b.len() {
        let x = a.get(i).map_or(u32::MAX, |t|t.0);
        let y = b.get(j).map_or(u32::MAX, |t|t.0);
        let d = x.min(y);
        let mut score = 0.0;
        let n = norm(lens[d as usize],avg);
        if x==d {
            score = idf[0]*packed::saturation(a[i].1,n);
            i+=1;
        }
        if y==d {
            score += idf[1]*packed::saturation(b[j].1,n);
            j+=1;
        }
        if match mode { Pair::Both=>x==y, Pair::Either=>true, Pair::Except=>x<y } {
            if segment.hidden(d) {continue;}
            out.push(s,d,segment.id(d),score);
            out.count+=1;
        }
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
#[derive(Default)]
struct Tapes {
    entries:std::collections::VecDeque<((u64,u32),Tape)>,
    bytes:usize,
}
thread_local! {
    static TAPES:std::cell::RefCell<Tapes> = std::cell::RefCell::new(Tapes::default());
}
fn phrase_frequency(db:&Connection,seg:Slice<'_>,doc:u32,needle:&str)->Result<u32> {
    let source=match seg {
        Slice::Hot(s,_,_)=>s.source_id,
        Slice::Cold(r)=>r.source_id,
    };
    let key=(source,doc);
    let limit=crate::memory::display_cache();
    if limit!=0 {
        if let Some(count)=TAPES.with(|cache|cache.borrow().entries.iter()
            .find(|(k,_)|*k==key).map(|(_,t)|t.frequency(needle))) {return Ok(count);}
    }
    let tape=Tape::new(&crate::atlas_source::load(db,seg.id(doc))?)?;
    let frequency=tape.frequency(needle);
    if tape.cost<=limit {
        TAPES.with(|cache|{
            let mut cache=cache.borrow_mut();
            while cache.bytes+tape.cost>limit || cache.entries.len()>=256 {
                if let Some((_,old))=cache.entries.pop_front() {cache.bytes-=old.cost;} else {break;}
            }
            cache.bytes+=tape.cost;
            cache.entries.push_back((key,tape));
        });
    }
    Ok(frequency)
}

// Short phrases have a finite dictionary budget. A missing phrase can
// only occur where all its unigrams meet. Verify just those documents,
// preserving overlapping matches and the compiler's field boundaries.
fn recover_phrase(db:&Connection,seg:Slice<'_>,terms:&[String],budget:&mut usize)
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
    let needle=format!("\0{}\0",terms.join("\0"));
    for &(doc,_) in axes[0] {
        if seg.hidden(doc) || axes[1..].iter().any(|list|
            list.binary_search_by_key(&doc,|p|p.0).is_err()) {continue;}
        if *budget==0 {return Ok((rows,true));}
        *budget-=1;
        let frequency=phrase_frequency(db,seg,doc,&needle)?;
        if frequency>0 {rows.push((doc,frequency));}
    }
    Ok((rows,false))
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
    let mut df=vec![0u64;keys.len()];
    let mut partial=false;
    let mut cache=BTreeMap::<usize,Columns>::new();
    // Independent of the disk-block cache so eviction never loses a
    // verified column or charges the same read again in the scoring pass.
    let mut recovered=BTreeMap::<(usize,usize),Rows>::new();
    let mut checks=48usize;
    let mut remaining=4usize<<20;
    for (i,&seg) in segments.iter().enumerate() {
        let selected=match seg {
            Slice::Hot(_,_,_)=>None,
            Slice::Cold(run)=>Some(run.selected(keys)?),
        };
        for (j,key) in keys.iter().enumerate() {
            if let Some(rows)=seg.list(selected.as_ref(),key) {
                df[j]+=seg.count(rows) as u64;
            } else if let Some(db)=db {
                if key.starts_with('^') {
                    if checks==0 && partial {continue;}
                    let (rows,incomplete)=recover_phrase(db,seg,&atoms[j].terms,&mut checks)?;
                    partial|=incomplete;
                    df[j]+=rows.len() as u64;
                    if !rows.is_empty() {recovered.insert((i,j),rows);}
                }
            } else if let Slice::Hot(s,_,_)=seg {
                partial|=!s.certifies_absent(key);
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
    if df.contains(&0) || (partial && plan.has_exclusions) {return Ok(None);}
    ensure!(df.iter().all(|&count|count<=docs),"overlapping live Atlas postings");
    let avg=tokens as f64/docs as f64;
    let idf=df.into_iter().map(|d|packed::inverse_frequency(docs,d)).collect::<Vec<_>>();
    let mut out=Window::new(wanted);
    for (i,&seg) in segments.iter().enumerate() {
        let s=i as u32;
        let selected=match seg {
            Slice::Hot(_,_,_)=>None,
            Slice::Cold(run)=>Some(match cache.remove(&i) {
                Some(columns)=>columns,
                None=>run.selected(keys)?,
            }),
        };
        let lists=keys.iter().enumerate().map(|(j,k)|seg.list(selected.as_ref(),k)
            .or_else(||recovered.get(&(i,j)).map(Vec::as_slice)).unwrap_or_default())
            .collect::<Vec<_>>();
        if matches!(expr,Expr::Atom(0)) && keys.len()==1 {
            single(&mut out,s,seg,&keys[0],lists[0],avg,idf[0]);
        } else if let Some(mode)=pair(expr).filter(|_|keys.len()==2) {
            two(&mut out,s,seg,mode,&lists,avg,&idf);
        } else {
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

/// Route on the union of all operands. An AND branch that contains only
/// one term can still change its global IDF even if it supplies no hits.
pub(crate) fn routing_keys(q:&Search)->Result<Option<Vec<String>>> {
    if q.vector.is_some() || q.explore || q.arabic {return Ok(None);}
    let plan=Plan::parse(q)?;
    if !plan.filters.is_empty() || plan.recent || plan.literals.iter().any(|a|a.prefix) {
        return Ok(None);
    }
    let atoms=plan.atoms()?;
    if atoms.is_empty() || atoms.iter().any(|a|a.terms.len()!=1) {return Ok(None);}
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
    doc.digest=digest.as_slice().try_into()?;
    Ok(Some(doc))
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
    let wanted = if q.evidence_only { 0 } else { end };
    let Some((points,count,partial)) = rank_views(db,segments,docs,tokens,&plan,&atoms,&keys,wanted,store::now())?
        else { return Ok(None); };

    let mut anchors = plan.terms.clone();
    anchors.sort_by_key(|s|std::cmp::Reverse(s.len()));
    let mut hits = Vec::with_capacity(limit);
    let mut verified = 0;
    for p in points.iter().skip(if q.evidence_only {0} else {q.offset}) {
        let hydrated;
        let inspect=q.evidence || q.evidence_only;
        let d=match segments[p.segment as usize] {
            Slice::Hot(seg,_,true) if !inspect || db.is_none()=>&seg.index.docs[p.doc as usize],
            _=>{
                let Some(row)=load_document(db.context("missing shared source")?,p.id,inspect)?
                    else {return Ok(None);};
                hydrated=row;
                &hydrated
            }
        };
        let (proof,snippet) = super::excerpt(d,&plan,&anchors,q.evidence || q.evidence_only,
                                            q.evidence_only,false);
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
    Ok(Some(json!({
        "engine":"atlas-balanced", "partial":partial, "query":q.q,
        "results":hits, "limit":limit, "offset":q.offset, "candidates":count,
        "has_more":more && end<=MAX_OFFSET, "window_limited":more && end>MAX_OFFSET,
        "semantic":false, "reranked":false, "explore":false, "warnings":[],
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
    fn envelope_bounds_hold_at_and_between_knots_and_after_large_drift() {
        let index = fixture(0..4096);
        let rows = &index.columns["a"];
        let m = index.avg;
        let p = Projection::build(rows,&index.lens,m);
        for x in [1.0,1.1,199.0,m*0.49,m*0.5,m*0.8,m,m*1.1,m*2.0,m*2.1,4_194_304.0] {
            let mut max: f64 = 0.0;
            for (i,chunk) in p.order.chunks(BLOCK).enumerate().rev() {
                for &entry in chunk {
                    let (d,w)=rows[entry as usize];
                    max=max.max(packed::saturation(w,norm(index.lens[d as usize],x)));
                }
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
