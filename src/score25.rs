//! Exact lexical retrieval over immutable positional runs. A query opens one
//! list at a time and keeps only verified phrase starts while intersecting.
//! The rank pass reuses compact frequency rows within its memory allowance.
use super::Shard;
use crate::matcher::{self, Atom, Expr};
use crate::query::{Candidate, Hit, Plan, Search, MAX_LIMIT, MAX_OFFSET, WINDOW};
use crate::{packed, store};
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap,HashMap,VecDeque};
use std::sync::{Arc,Weak,OnceLock,Mutex};
use std::time::Instant;

type Positions = Vec<(u32, Vec<u32>)>;
type Rows = Vec<(u32, u32)>;
const FIELD: u32 = 30;
const OFFSET: u32 = (1 << FIELD) - 1;
const WEIGHT: [u32; 3] = [5, 25, 2];

// Collapse a run of the same word in a single pass. Two endpoints k-1
// apart in a strictly increasing list prove all intervening positions.
// The first index moves forward by one, so overlapping matches survive.
fn runs(rows: &mut Positions, k: usize) {
    if k <= 1 { return; }
    rows.retain_mut(|(_, positions)| {
        let mut len = 0;
        for i in k-1..positions.len() {
            let start = positions[i+1-k];
            let end = positions[i];
            if start >> FIELD == end >> FIELD && (end-start) as usize == k-1 {
                positions[len] = start;
                len += 1;
            }
        }
        positions.truncate(len);
        len != 0
    });
}

// A rotation aligns the low six bits of each required occurrence with
// a candidate phrase start. Collisions across fields and periods are
// possible. A nonempty mask always requires the exact coordinate check.
fn ring(positions: &[u32]) -> u64 {
    positions.iter().fold(0, |mask, &p| mask | (1u64 << (p & 63)))
}

fn intersect(starts: &mut Positions, other: &[(u32, Vec<u32>)], offset: u32) {
    let mut pending = other;
    starts.retain_mut(|(doc, candidates)| {
        // Merge dense lists in order. With a sparse anchor prefer binary
        // search across long gaps instead of walking every intervening ID.
        if pending.len() >= 16 && pending[15].0 < *doc {
            pending = &pending[pending.partition_point(|row| row.0 < *doc)..];
        } else {
            while pending.first().is_some_and(|row| row.0 < *doc) {
                pending = &pending[1..];
            }
        }
        let Some((id, row)) = pending.first() else { return false };
        if *id != *doc { return false; }
        // A very rare anchor against one very long list is cheaper to
        // seek directly. The fingerprint helps on comparable short sets.
        if (2..=64).contains(&candidates.len()) && row.len() <= 64
            && ring(candidates) & ring(row).rotate_right(offset) == 0
        {
            return false;
        }
        let mut positions = row.as_slice();
        candidates.retain(|&start| {
            let Some(target) = start.checked_add(offset) else { return false };
            if start >> FIELD != target >> FIELD { return false; }
            if positions.len() >= 16 && positions[15] < target {
                positions = &positions[positions.partition_point(|&p| p < target)..];
            } else {
                while positions.first().is_some_and(|&p| p < target) {
                    positions = &positions[1..];
                }
            }
            positions.first() == Some(&target)
        });
        !candidates.is_empty()
    });
}

fn frequencies(
    atom: &Atom,
    mask: &[u8],
    docs: usize,
    mut cost: impl FnMut(&str) -> Result<usize>,
    mut read: impl FnMut(&str) -> Result<Positions>,
) -> Result<Rows> {
    ensure!(!atom.prefix && atom.field.is_none_or(|f| f < 3), "unsupported positional operand");
    ensure!(mask.is_empty() || mask.len() == docs.div_ceil(8), "invalid withdrawal mask");
    let mut order = Vec::new();
    let mut i = 0;
    while i < atom.terms.len() {
        let word = &atom.terms[i];
        let mut end = i+1;
        while end < atom.terms.len() && atom.terms[end] == *word { end += 1; }
        // The resident index verifies every spelling and never emits an
        // empty posting. A zero extent proves this term is absent.
        let size = if i == 0 && end == atom.terms.len() { 1 } else {
            let bytes = cost(word)?;
            if bytes == 0 { return Ok(Vec::new()); }
            bytes
        };
        order.push((size, u32::try_from(i)?, end-i, word));
        i = end;
    }
    order.sort_unstable_by_key(|&(size, offset, _, _)| (size, offset));
    let mut starts = Vec::new();
    for (j, (_, offset, count, word)) in order.into_iter().enumerate() {
        let mut rows = read(word)?;
        ensure!(rows.last().is_none_or(|r| (r.0 as usize) < docs), "posting beyond exact run");
        if rows.is_empty() { return Ok(Vec::new()); }
        runs(&mut rows, count);
        if j == 0 {
            rows.retain_mut(|(doc, positions)| {
                let d = *doc as usize;
                if !mask.is_empty() && mask[d/8] & (1 << (d%8)) != 0 { return false; }
                if offset != 0 || atom.field.is_some() {
                    positions.retain_mut(|p| {
                        if atom.field.is_some_and(|field| field != (*p >> FIELD))
                            || (*p & OFFSET) < offset
                        { return false; }
                        *p -= offset;
                        true
                    });
                }
                !positions.is_empty()
            });
            starts = rows;
        } else {
            intersect(&mut starts, &rows, offset);
        }
        if starts.is_empty() { return Ok(Vec::new()); }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (doc, positions) in starts {
        let mut weight = 0u64;
        for p in positions {
            weight += u64::from(*WEIGHT.get((p >> FIELD) as usize).context("invalid posting field")?);
        }
        out.push((doc, weight.try_into()?));
    }
    Ok(out)
}

fn column(segment: &Shard, mask: &[u8], atom: &Atom) -> Result<Rows> {
    let n = segment.ids.len();
    ensure!(mask.is_empty() || mask.len() == n.div_ceil(8), "invalid withdrawal mask");
    if let [word] = atom.terms.as_slice() {
        // Decode weights directly, avoiding allocation of one position
        // vector per matching document on the common single-word path.
        let mut rows = segment.index.frequencies(word, &segment.lens, atom.field)?;
        ensure!(rows.last().is_none_or(|r| (r.0 as usize) < n), "posting beyond exact run");
        if !mask.is_empty() {
            rows.retain(|&(d, _)| mask[d as usize/8] & (1 << (d%8)) == 0);
        }
        return Ok(rows);
    }
    frequencies(atom, mask, n, |word| Ok(segment.index.length(word)),
                |word| segment.index.lookup(word,&segment.lens))
}

fn columns(segment: &Shard, mask: &[u8], atoms: &[Atom]) -> Result<Vec<Rows>> {
    atoms.iter().map(|atom|column(segment,mask,atom)).collect()
}

#[derive(Clone, Copy)]
struct Point {
    id: i64,
    score: f64,
    segment: usize,
    doc: u32,
}

fn cmp(a: &Point, b: &Point) -> Ordering {
    b.score.total_cmp(&a.score).then(a.id.cmp(&b.id))
}

// Apply the same lexical cut as the positional engine before metadata
// boosts. After each reduction, a point below the last retained (score,
// stable ID) cannot enter that window even if later runs tie its score.
fn trim(best: &mut Vec<Point>) -> Option<Point> {
    if best.len() < WINDOW { return None; }
    let bound = *best.select_nth_unstable_by(WINDOW-1, cmp).1;
    best.truncate(WINDOW);
    Some(bound)
}

// Keep posting decompression separate from result caching. The posting pool
// contains only unmasked local ordinals and frequencies grouped by term
// impact, plus conservative block envelopes. No URL, snippet, live
// document count or ranked answer is cached. Weak pointers identify immutable
// source runs even if a replacement reuses all its numerical document IDs.
const BLOCK: usize = 16;
struct Decoded {
    owner: Weak<Shard>,
    rows: Box<[(u32,u32)]>,
    bounds: Box<[f64]>,
}
struct Column {
    spans: Vec<Decoded>,
    mean: f64,
    bands: Option<Bands>,
}

// Pack immutable raw frequencies across ranges into coarse impact bands.
// The two ordinals still address the original document. No rank, live
// frequency, lexical score, boost or answer is saved. Within a band rows
// have arbitrary order. The full-precision ranker resolves every tie.
const CELLS:usize = 256;
#[derive(Clone,Copy,Default)]
struct Occurrence { segment:u16, doc:u16, length:u32, weight:u32 }
struct Bands {
    rows:Box<[Occurrence]>,
    // Cumulative count in cells >= i. Short lists use a plain scan.
    counts:Box<[u32]>,
}

impl Bands {
    fn build(segments:&[Arc<Shard>], spans:&[Decoded], mean:f64,
             size:&mut usize, limit:usize)->Option<Self> {
        let n=spans.iter().map(|s|s.rows.len()).sum::<usize>();
        let cells=if n>=128 { CELLS } else { 0 };
        let bytes=n.checked_mul(std::mem::size_of::<Occurrence>())?.checked_add(4*cells+64)?;
        // Limit optional duplication to a small fraction per column. Large
        // columns still have the independent per-range suffix envelopes.
        if segments.len()>65536 || bytes>limit/8 || bytes>limit-*size
            || segments.iter().any(|s|s.ids.len()>65536) {return None;}
        let mut offsets=[0u32;CELLS];
        let cell=|length:u32,w:u32| {
            let tf=w as f64/5.0;
            ((CELLS as f64 * tf / (tf + penalty(length,mean))) as usize).min(CELLS-1)
        };
        let mut counts=vec![0u32;cells];
        if cells>0 {
            for (s,span) in segments.iter().zip(spans) {
                for &(doc,w) in &span.rows {counts[cell(s.lens[doc as usize],w)]+=1;}
            }
            let mut cursor=0;
            for i in (0..cells).rev() {
                offsets[i]=cursor;
                cursor+=counts[i];
                counts[i]=cursor;
            }
        }
        let mut rows=vec![Occurrence::default();n];
        for (i,(s,span)) in segments.iter().zip(spans).enumerate() {
            for &(doc,weight) in &span.rows {
                let length=s.lens[doc as usize];
                let b=if cells>0 {cell(length,weight)} else {0};
                let j=offsets[b] as usize;
                offsets[b]+=1;
                rows[j]=Occurrence{segment:i as u16,doc:doc as u16,length,weight};
            }
        }
        *size+=bytes;
        Some(Self {rows:rows.into_boxed_slice(),counts:counts.into_boxed_slice()})
    }

    fn prefix(&self, wanted:usize)->&[Occurrence] {
        let count=self.rows.len();
        if self.counts.is_empty() || count<=wanted {return &self.rows;}
        // For a common live mean the BM25 factor is proportional to
        // x=tf/(tf+penalty). If k documents occupy cells >= b, their
        // minimum x is b/CELLS. A document below b/1.201 cannot reach
        // the boosted top k, since boosts lie in [1,1.20]. Independently,
        // anything below the WINDOW-th lexical bin cannot be promoted.
        // Retain an extra cell for rounding in both strict comparisons.
        let band=|k:usize|self.counts.partition_point(|&n|n as usize>=k).saturating_sub(1);
        let cut=(band(wanted)*1000/1201).max(band(WINDOW)).saturating_sub(1);
        &self.rows[..self.counts[cut] as usize]
    }

    fn rank(&self,segments:&[Arc<Shard>],docs:u64,avg:f64,wanted:usize)
        ->Result<(Vec<Point>,usize)> {
        let count=self.rows.len();
        ensure!(count as u64<=docs,"overlapping exact runs");
        let idf=packed::inverse_frequency(docs,count as u64);
        let prefix=self.prefix(wanted);
        let mut best=Vec::with_capacity(prefix.len().min(2*WINDOW));
        let mut tail=None;
        for r in prefix {
            let segment=r.segment as usize;
            let doc=r.doc as u32;
            let score=idf*packed::saturation(r.weight,penalty(r.length,avg));
            let p=Point{id:segments[segment].ids[doc as usize],score,segment,doc};
            if tail.is_some_and(|b|cmp(&p,&b)!=Ordering::Less){continue;}
            best.push(p);
            if best.len()==2*WINDOW {tail=trim(&mut best);}
        }
        trim(&mut best);
        Ok((best,count.min(WINDOW)))
    }
}
impl Column {
    fn valid(&self, segments:&[Arc<Shard>]) -> bool {
        self.spans.len()==segments.len() && self.spans.iter().zip(segments)
            .all(|(span,active)|std::ptr::eq(span.owner.as_ptr(),Arc::as_ptr(active)))
    }
}
#[derive(Default)]
struct Pool {
    entries: HashMap<String,Arc<Column>>,
    order: VecDeque<(String,usize)>,
    bytes:usize,
}

impl Pool {
    fn remove(&mut self, key: &str) {
        if self.entries.remove(key).is_some() {
            if let Some(i) = self.order.iter().position(|(k,_)| k == key) {
                if let Some((_,n)) = self.order.remove(i) { self.bytes -= n; }
            }
        }
    }
}

#[inline]
fn penalty(len:u32, avg:f64) -> f64 {
    1.2 * (0.25 + 0.75 * len as f64 / avg)
}

// For any length L and any new mean A, the ratio between the old and
// new penalties is bounded by max(1, A / old_mean). This follows by
// comparing each term in the denominator independently. Saturation is
// monotone in tf/penalty. Inflate outwards before using a strict cut.
#[inline]
fn ceiling(bound:f64, scale:f64, idf:f64) -> f64 {
    let x = bound * scale;
    idf * (2.2 * x / (1.0 + x)) * 1.000000001
}

// Group each shard's postings into descending bands of tf/penalty, in
// linear time. Bucket boundaries affect locality only. The suffix maxima
// are exact and include every later block, even across a bucket boundary.
// A changed average only modifies the common multiplier used by ceiling().
fn impacts(rows: &mut [(u32,u32)], lens: &[u32], mean: f64,
           scratch: &mut Vec<(f64, u32, u32, usize)>) -> Box<[f64]> {
    if rows.len() < BLOCK { return Box::default(); }
    const BANDS: usize = 32;
    let mut offsets = [0usize; BANDS];
    scratch.clear();
    for &(d,w) in rows.iter() {
        let x = (w as f64 / 5.0) / penalty(lens[d as usize], mean);
        let band = ((x * BANDS as f64 / (1.0+x)) as usize).min(BANDS-1);
        offsets[band] += 1;
        scratch.push((x,d,w,band));
    }
    let mut start = 0;
    for offset in offsets.iter_mut().rev() {
        let count = *offset;
        *offset = start;
        start += count;
    }
    let mut bounds = vec![0.0f64; rows.len().div_ceil(BLOCK)];
    for &(x,d,w,band) in scratch.iter() {
        let i = offsets[band];
        offsets[band] += 1;
        rows[i] = (d,w);
        bounds[i/BLOCK] = bounds[i/BLOCK].max(x);
    }
    let mut suffix = 0.0f64;
    for bound in bounds.iter_mut().rev() {
        suffix = suffix.max(*bound);
        *bound = suffix;
    }
    bounds.into_boxed_slice()
}

fn posting(segments:&[Arc<Shard>], atom:&Atom, mean:f64) -> Result<Option<Arc<Column>>> {
    static POOL: OnceLock<Mutex<Pool>> = OnceLock::new();
    let limit=(crate::memory::atlas_bytes()/16).min(64<<20);
    if limit==0 || atom.prefix || atom.terms.is_empty() {return Ok(None);}
    let mut key=String::new();
    key.push(match atom.field { None=>'a',Some(0)=>'b',Some(1)=>'t',Some(2)=>'u',
        _=>bail!("invalid phrase field") });
    // The unicode61 tokenizer cannot emit a NUL in a term.
    for term in &atom.terms { key.push('\0');key.push_str(term); }
    let pool=POOL.get_or_init(Default::default);
    let prior=pool.lock().unwrap_or_else(|e|e.into_inner()).entries.get(&key).cloned();
    let mut previous = Vec::new();
    let mut mean = mean;
    if let Some(col) = prior {
        if col.valid(segments) { return Ok(Some(col)); }
        // An append or retirement can leave most immutable runs intact.
        // Transfer their owned buffers only when no other reader has the
        // old column. A concurrent reader keeps its independent snapshot.
        let mut state = pool.lock().unwrap_or_else(|e| e.into_inner());
        if state.entries.get(&key).is_some_and(|v| Arc::ptr_eq(v, &col)) {
            state.remove(&key);
        }
        drop(state);
        if let Ok(old) = Arc::try_unwrap(col) {
            previous = old.spans;
            // Keep a single reference mean for all reused and new bounds.
            // Scoring and live IDF always use the current frame.
            mean = old.mean;
        }
    }
    let mut previous = previous.into_iter();
    let mut size=256+2*key.capacity()+segments.len()*(std::mem::size_of::<Decoded>()+64);
    if size>limit {return Ok(None);}
    let mut spans=Vec::with_capacity(segments.len());
    let mut scratch=Vec::new();
    for seg in segments {
        // Reconciliation preserves order and appends new runs. Even an
        // unexpected reorder only loses reuse, never correctness.
        if let Some(span) = previous.find(|s| std::ptr::eq(s.owner.as_ptr(), Arc::as_ptr(seg))) {
            size += span.rows.len() * 8 + span.bounds.len() * 8;
            if size > limit { return Ok(None); }
            spans.push(span);
            continue;
        }
        let mut rows=column(seg,&[],atom)?.into_boxed_slice();
        let bounds=impacts(&mut rows,&seg.lens,mean,&mut scratch);
        size+=rows.len()*8+bounds.len()*8;
        if size>limit {return Ok(None);}
        spans.push(Decoded{owner:Arc::downgrade(seg),rows,bounds});
    }
    let bands=Bands::build(segments,&spans,mean,&mut size,limit);
    let result=Arc::new(Column{spans,mean,bands});
    let mut state=pool.lock().unwrap_or_else(|e|e.into_inner());
    // Another request may have installed this key while we decoded it.
    state.remove(&key);
    while state.bytes>limit-size || state.entries.len()>=1024 {
        let Some((old,n))=state.order.pop_front() else { break; };
        state.entries.remove(&old);
        state.bytes-=n;
    }
    state.bytes+=size;
    state.order.push_back((key.clone(),size));
    state.entries.insert(key,result.clone());
    Ok(Some(result))
}

// One atom, including a quoted phrase, has one global live document
// frequency. Recompute it and the exact BM25 normalization on every call.
fn single(segments:&[Arc<Shard>], masks:&[Vec<u8>], docs:u64, avg:f64, col:&Column,
          wanted:usize) -> Result<(Vec<Point>,usize)> {
    if col.mean==avg && masks.iter().all(Vec::is_empty) {
        if let Some(bands)=&col.bands {
            return bands.rank(segments,docs,avg,wanted);
        }
    }
    let mut count=0usize;
    for (span,mask) in col.spans.iter().zip(masks) {
        count+=if mask.is_empty() {span.rows.len()} else {
            span.rows.iter().filter(|&&(d,_)|mask[d as usize/8]&(1<<(d%8))==0).count()
        };
    }
    ensure!(count as u64<=docs,"overlapping exact runs");
    let idf=packed::inverse_frequency(docs,count as u64);
    let scale=(avg/col.mean).max(1.0);
    let mut best=Vec::with_capacity(count.min(2*WINDOW));
    let mut tail:Option<Point>=None;
    let mut next=64.max(wanted*2);
    let mut floor=0.0f64;
    for (i,(s,span)) in segments.iter().zip(&col.spans).enumerate() {
        let mask=&masks[i];
        for (block,rows) in span.rows.chunks(BLOCK).enumerate() {
            // The bound covers this block AND the entire remaining suffix.
            // A strict comparison preserves every possible stable-ID tie.
            if floor>0.0 && !span.bounds.is_empty() && ceiling(span.bounds[block],scale,idf)<floor {break;}
            for &(doc,w) in rows {
                let d=doc as usize;
                if !mask.is_empty() && mask[d/8]&(1<<(d%8))!=0 {continue;}
                let score=idf*packed::saturation(w,penalty(s.lens[d],avg));
                if score<floor {continue;}
                let p=Point{id:s.ids[d],score,segment:i,doc};
                if tail.is_some_and(|b|cmp(&p,&b)!=Ordering::Less){continue;}
                best.push(p);
                if best.len()==2*WINDOW {
                    tail=trim(&mut best);
                    // The lexical window precedes boosting in 0.22a. No
                    // later score below its boundary can enter the window.
                    if let Some(last)=tail { floor=floor.max(last.score); }
                }
            }
            // Metadata multipliers lie in [1,1.20]. Once k documents reach
            // lexical score X, any document below X/1.201 cannot win. Its
            // removal also cannot move a weaker winner into the lexical
            // window. Strict evidence retrieval needs the entire window.
            if wanted<WINDOW && best.len()>=next {
                let kth=best.select_nth_unstable_by(wanted-1,cmp).1.score;
                floor=floor.max(kth/1.201);
                best.retain(|p|p.score>=floor);
                next=(best.len()*2).max(best.len()+64);
            }
        }
    }
    trim(&mut best);
    Ok((best,count.min(WINDOW)))
}

fn finish(segments:&[Arc<Shard>], mut best:Vec<Point>, wanted:usize) -> Vec<Point> {
    let now = store::now();
    for point in &mut best {
        let d=&segments[point.segment].docs[point.doc as usize];
        let candidate=Candidate{timestamp:d.timestamp,quality:d.quality,seo:d.seo,
                                pagerank:d.pagerank,..Candidate::default()};
        point.score*=candidate.boost(now);
    }
    if best.len()>wanted {
        best.select_nth_unstable_by(wanted,cmp);
        best.truncate(wanted);
    }
    best.sort_unstable_by(cmp);
    best
}

// Flat Boolean queries can reuse the individual immutable columns built
// for single-word search. They are in impact order, so no code here may
// assume sorted ordinals. A scratch row holds each weight in query order.
#[derive(Clone,Copy,PartialEq,Eq)]
enum Flat { All, Any, Except }

fn flat_mode(atoms:&[Atom], expr:&Expr) -> Option<Flat> {
    if !(2..=3).contains(&atoms.len())
        || !atoms.iter().all(|a| !a.prefix && a.terms.len()==1) {return None;}
    match expr {
        Expr::Not(a,b) if atoms.len()==2 && matches!(a.as_ref(),Expr::Atom(0))
            && matches!(b.as_ref(),Expr::Atom(1)) => Some(Flat::Except),
        Expr::And(v) | Expr::Or(v) if v.len()==atoms.len() && v.iter().enumerate()
            .all(|(j,e)| matches!(e,Expr::Atom(k) if j==*k)) => {
                Some(if matches!(expr,Expr::Or(_)) {Flat::Any} else {Flat::All})
            }
        _ => None,
    }
}

fn flat<const N:usize>(segments:&[Arc<Shard>], masks:&[Vec<u8>], docs:u64, avg:f64,
                       atoms:&[Atom], mode:Flat, wanted:usize)
    -> Result<Option<(Vec<Point>,usize)>>
{
    debug_assert!(N==atoms.len() && (N==2 || N==3));
    let width=segments.iter().map(|s|s.ids.len()).max().unwrap_or_default();
    // One shard of scratch, plus a conservative charge for the decoded
    // columns that this query pins, including those in the shared pool.
    let mut room=crate::memory::scoring_bytes().min(16<<20);
    let scratch=width*(N+1)*std::mem::size_of::<u32>();
    if scratch>room {return Ok(None);}
    room-=scratch;
    let mut columns=Vec::with_capacity(N);
    let mut idf=[0.0;N];
    for (j,atom) in atoms.iter().enumerate() {
        let Some(col)=posting(segments,atom,avg)? else {return Ok(None);};
        let mut df=0u64;
        let mut bytes=256+col.spans.capacity()*(std::mem::size_of::<Decoded>()+64);
        if let Some(b)=&col.bands {
            bytes+=b.rows.len()*std::mem::size_of::<Occurrence>() + b.counts.len()*4+64;
        }
        for (span,mask) in col.spans.iter().zip(masks) {
            bytes+=8*(span.rows.len()+span.bounds.len());
            let live=if mask.is_empty() {span.rows.len()} else {
                span.rows.iter().filter(|&&(d,_)|mask[d as usize/8]&(1<<(d%8))==0).count()
            };
            df+=live as u64;
        }
        if bytes>room {return Ok(None);}
        room-=bytes;
        ensure!(df<=docs,"overlapping exact runs");
        idf[j]=packed::inverse_frequency(docs,df);
        columns.push(col);
    }

    let mut table=vec![[0u32;N];width];
    let mut touched=Vec::<u32>::with_capacity(width);
    let mut best=Vec::with_capacity(2*WINDOW);
    let mut tail:Option<Point>=None;
    for (i,segment) in segments.iter().enumerate() {
        let rows:[&[(u32,u32)];N]=std::array::from_fn(|j|columns[j].spans[i].rows.as_ref());
        if mode==Flat::Any {
            // Decoders suppress zero weights. An empty row is unseen.
            // Reset only the visited rows before moving to another shard.
            for (j,list) in rows.iter().enumerate() {
                for &(doc,w) in *list {
                    let entry=&mut table[doc as usize];
                    if *entry==[0;N] {touched.push(doc);}
                    entry[j]=w;
                }
            }
        } else {
            // Intersect from the shortest list. Exclusions must instead
            // begin on the positive operand. No other rows can be scored.
            let anchor=if mode==Flat::Except {0} else {
                (0..N).min_by_key(|&j|rows[j].len()).unwrap()
            };
            if rows[anchor].is_empty() {continue;}
            for &(doc,w) in rows[anchor] {
                let entry=&mut table[doc as usize];
                *entry=[0;N];
                entry[anchor]=w;
                touched.push(doc);
            }
            for (j,list) in rows.iter().enumerate() {
                if j==anchor {continue;}
                for &(doc,w) in *list {table[doc as usize][j]=w;}
            }
        }
        let mask=&masks[i];
        for &doc in &touched {
            let d=doc as usize;
            let weights=table[d];
            if mode==Flat::Any {table[d]=[0;N];}
            if (!mask.is_empty() && mask[d/8]&(1<<(d%8))!=0)
                || (mode==Flat::All && weights.contains(&0))
                || (mode==Flat::Except && weights[1]!=0) {continue;}
            let norm=penalty(segment.lens[d],avg);
            // Preserve matcher::evaluate_with atom order, including terms
            // repeated at distinct positions in the expression.
            let score=weights.iter().enumerate().filter_map(|(j,&w)| {
                (w!=0).then(||idf[j]*packed::saturation(w,norm))
            }).sum::<f64>();
            let point=Point{id:segment.ids[d],score,segment:i,doc};
            if tail.is_some_and(|t|cmp(&point,&t)!=Ordering::Less) {continue;}
            best.push(point);
            if best.len()==2*WINDOW {tail=trim(&mut best);}
        }
        touched.clear();
    }
    trim(&mut best);
    let count=best.len();
    // Fresh boosts lie between 1 and 1.20. Maintain the pre-boost count
    // while dropping only candidates that cannot reach the requested end.
    if count>2*wanted {
        let floor=best.select_nth_unstable_by(wanted-1,cmp).1.score/1.201;
        best.retain(|p|p.score>=floor);
    }
    Ok(Some((finish(segments,best,wanted),count)))
}

fn rank(
    segments: &[Arc<Shard>],
    masks: &[Vec<u8>],
    docs: u64,
    tokens: u64,
    atoms: &[Atom],
    expr: &Expr,
    wanted: usize,
) -> Result<(Vec<Point>,usize)> {
    ensure!(segments.len() == masks.len(), "wrong number of exact masks");
    if docs == 0 { return Ok((Vec::new(),0)); }
    ensure!(tokens > 0 && atoms.len() <= 64, "invalid exact search inputs");
    ensure!((1..=WINDOW).contains(&wanted),"invalid lexical rank limit");
    let avg = tokens as f64 / docs as f64;
    for (s,m) in segments.iter().zip(masks) {
        ensure!(s.ids.len()==s.lens.len() && s.docs.len()==s.ids.len()
            && (m.is_empty() || m.len()==s.ids.len().div_ceil(8)), "invalid exact rank directory");
    }
    if let ([atom],Expr::Atom(0))=(atoms,expr) {
        if let Some(col)=posting(segments,atom,avg)? {
            let (best,count)=single(segments,masks,docs,avg,&col,wanted)?;
            return Ok((finish(segments,best,wanted),count));
        }
    }
    if let Some(mode)=flat_mode(atoms,expr) {
        let result=if atoms.len()==2 { flat::<2>(segments,masks,docs,avg,atoms,mode,wanted)? }
                   else { flat::<3>(segments,masks,docs,avg,atoms,mode,wanted)? };
        if let Some(r)=result {return Ok(r);}
    }
    let mut df = vec![0u64; atoms.len()];
    let mut saved = BTreeMap::new();
    let mut budget = crate::memory::scoring_bytes().min(16 << 20);
    for (i, segment) in segments.iter().enumerate() {
        let lists = columns(segment, &masks[i], atoms)?;
        let mut bytes = 96 + lists.capacity() * std::mem::size_of::<Rows>();
        for (total, rows) in df.iter_mut().zip(&lists) {
            *total += rows.len() as u64;
            bytes += rows.capacity() * std::mem::size_of::<(u32, u32)>();
        }
        if bytes <= budget {
            budget -= bytes;
            saved.insert(i, lists);
        }
    }
    ensure!(df.iter().all(|&n| n <= docs), "overlapping exact runs");
    let idf = df.into_iter().map(|n| packed::inverse_frequency(docs, n)).collect::<Vec<_>>();
    let mut best = Vec::with_capacity(2 * WINDOW);
    let mut tail: Option<Point> = None;
    for (i, segment) in segments.iter().enumerate() {
        let mut lists = match saved.remove(&i) {
            Some(data) => data,
            None => columns(segment, &masks[i], atoms)?,
        };
        let mut score = |doc: u32, frequencies: &[(usize, u32)]| {
            let d = doc as usize;
            let penalty = 1.2 * (0.25 + 0.75 * segment.lens[d] as f64 / avg);
            let lexical = frequencies.iter().map(|&(j, tf)| idf[j] * packed::saturation(tf, penalty)).sum();
            let point = Point { id: segment.ids[d], score: lexical, segment: i, doc };
            if tail.is_some_and(|bound| cmp(&point, &bound) != Ordering::Less) { return; }
            best.push(point);
            if best.len() == 2 * WINDOW { tail = trim(&mut best); }
        };
        if atoms.len() == 1 && matches!(expr, Expr::Atom(0)) {
            for &(doc, weight) in &lists[0] { score(doc, &[(0, weight)]); }
        } else {
            // The common evaluator handles nested exclusions and restricts
            // score credit to complete matching branches of a disjunction.
            let matches = matcher::evaluate_with(atoms, expr, &segment.lens,
                |_, _| bail!("unexpected secondary lookup"), |a| {
                    let j = atoms.iter().position(|v| v == a).context("unknown exact atom")?;
                    Ok(Some(std::mem::take(&mut lists[j])))
                })?;
            for hit in matches.hits { score(hit.doc, &hit.frequencies); }
        }
    }
    trim(&mut best);
    let count=best.len();
    Ok((finish(segments,best,wanted),count))
}

// Build one result for both interfaces. HTTP writes the typed hits straight
// to the JSON buffer, bypassing a map and a second string copy for each hit.
#[derive(serde::Serialize)]
struct Page<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    cached: Option<bool>,
    engine: &'static str,
    exact_phrases: bool,
    compressed_positions: bool,
    phrase_exact: bool,
    partial: bool,
    query: &'a str,
    results: Vec<Hit>,
    limit: usize,
    offset: usize,
    candidates: usize,
    has_more: bool,
    window_limited: bool,
    semantic: bool,
    reranked: bool,
    explore: bool,
    warnings: Vec<&'static str>,
    elapsed_ms: f64,
}

pub(super) fn search(
    segments:&[Arc<Shard>], masks:&[Vec<u8>], docs:u64, tokens:u64, q:&Search,
) -> Result<Value> {
    Ok(serde_json::to_value(evaluate(segments,masks,docs,tokens,q)?)?)
}

pub(super) fn search_http(
    segments:&[Arc<Shard>], masks:&[Vec<u8>], docs:u64, tokens:u64, q:&Search,
) -> Result<String> {
    let mut page=evaluate(segments,masks,docs,tokens,q)?;
    page.cached=Some(false);
    Ok(serde_json::to_string(&page)?)
}

fn evaluate<'a>(
    segments: &[Arc<Shard>],
    masks: &[Vec<u8>],
    docs: u64,
    tokens: u64,
    q: &'a Search,
) -> Result<Page<'a>> {
    let start = Instant::now();
    let limit = if q.limit == 0 { 10 } else { q.limit };
    ensure!(limit <= MAX_LIMIT && q.offset <= MAX_OFFSET, "limit <= 100 and offset <= 1000");
    let end = q.offset + limit;
    let plan = Plan::parse(q)?;
    let supported = plan.filters.is_empty() && !plan.recent && q.vector.is_none() && !q.explore
        && !plan.literals.iter().any(|a| a.prefix)
        && (q.lexical || (std::env::var_os("SIFT_EMBED_URL").is_none()
            && std::env::var_os("SIFT_RERANK_URL").is_none()));
    let mut warnings = Vec::new();
    // The same lexical WINDOW precedes boosting on every pass. A short,
    // exact boosted prefix is sufficient for strict pages as soon as the
    // (offset + limit + 1)-th proof is present. If necessary evaluate the
    // complete window again, discarding all provisional hits so even a
    // change of the freshness clock cannot mix two orderings.
    let mut wanted=if q.evidence_only {
        if matches!(plan.expression.as_ref(),Some(Expr::Atom(0))) {
            (3*(end+1)).min(WINDOW)
        } else {WINDOW}
    } else {end+1};
    let expression=plan.expression.as_ref().filter(|_|supported);
    if expression.is_none() {
        warnings.push("This query requires capabilities absent from the exact lexical snapshot.");
    }
    let atoms=if expression.is_some() {plan.atoms()?} else {Vec::new()};
    let mut anchors = plan.terms.clone();
    if q.arabic { anchors.extend(plan.literals.iter().map(|l| l.text.to_lowercase())); }
    anchors.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let (hits,count,more)=loop {
        let (points,count)=match expression {
            Some(expr)=>rank(segments,masks,docs,tokens,&atoms,expr,wanted)?,
            None=>(Vec::new(),0),
        };
        let mut hits = Vec::with_capacity(limit);
        let mut verified = 0;
        for p in points.iter().skip(if q.evidence_only { 0 } else { q.offset }) {
            if !q.evidence_only && hits.len() == limit { break; }
            let shard=&segments[p.segment];
            let ordinal=p.doc as usize;
            let d=&shard.docs[ordinal];
            if q.evidence_only && !matches!(d.tier.as_str(),"full"|"passage") {continue;}
            let display=shard.display(ordinal)?;
            let range=display.lead.range(&display.text,&anchors);
            // No disjoint quotes exist in this view. The complete retained
            // source span is always checked by the same literal verifier.
            let proof=if q.evidence || q.evidence_only {
                super::super::evidence::inspect(&plan,range.clone(),&d.title,&d.url,&display.text,
                    &d.tier,blake3::Hash::from(d.digest).to_hex().to_string(),q.evidence_only)
            } else {None};
            if q.evidence_only {
                if proof.is_none() { continue; }
                verified += 1;
                if verified > end { break; }
                if verified <= q.offset { continue; }
            }
            let snippet=crate::passage::render(&display.text,range);
            hits.push(Hit {
                id: p.id, url: d.url.clone(), title: d.title.clone(), lang: d.lang.clone(), tier: d.tier.clone(),
                timestamp: d.timestamp, score: p.score, seo: d.seo, pagerank: d.pagerank,
                snippet, evidence: proof, source_group: None,
            });
        }
        let more = if q.evidence_only { verified > end } else { points.len() > end };
        if q.evidence_only && !more && wanted<WINDOW && points.len()<count {
            wanted=WINDOW;
            continue;
        }
        break (hits,count,more);
    };
    Ok(Page {
        cached:None, engine:"atlas-balanced", exact_phrases:true, compressed_positions:true,
        phrase_exact:warnings.is_empty(), partial:!warnings.is_empty(),
        query:&q.q, results:hits, limit, offset:q.offset, candidates:count,
        has_more:more && end<=MAX_OFFSET, window_limited:more && end>MAX_OFFSET,
        semantic:false, reranked:false, explore:false, warnings,
        elapsed_ms:start.elapsed().as_secs_f64()*1000.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::posting::Posting;

    fn atom(words: &str, field: Option<u32>) -> Atom {
        Atom { terms: words.split_whitespace().map(str::to_owned).collect(), field, prefix: false }
    }

    #[test]
    fn missing_extent_skips_all_position_decoding() -> Result<()> {
        let q = atom("the missing word", None);
        let rows = frequencies(&q, &[], 12,
            |word| Ok(if word == "missing" { 0 } else { 42 }),
            |_| bail!("unexpected position lookup"))?;
        assert!(rows.is_empty());
        Ok(())
    }

    #[test]
    fn exact_cross_field_and_cyclic_collisions() -> Result<()> {
        let phrase = atom("new york city", None);
        let title = 1u32 << FIELD;
        let url = 2u32 << FIELD;
        let mut order = Vec::new();
        let hits = frequencies(&phrase, &[0b10], 5, |word| Ok(if word == "york" {1} else {30}), |word| {
            order.push(word.to_owned());
            Ok(match word {
                "new" => vec![(0, vec![0, title, url]), (1, vec![0]), (2, vec![0]),
                              (3, vec![0, 100]), (4, vec![OFFSET])],
                "york" => vec![(0, vec![1, title+1, url+1]), (1, vec![1]), (2, vec![1]),
                               (3, vec![1, 101]), (4, vec![title])],
                "city" => vec![(0, vec![2, title+2, url+2]), (1, vec![2]), (2, vec![title+2]),
                               (3, vec![66, 166]), (4, vec![title+1])],
                _ => unreachable!(),
            })
        })?;
        assert_eq!(order[0], "york");
        assert_eq!(hits, vec![(0, 32)]);
        Ok(())
    }

    #[test]
    fn repeated_overlapping_terms_and_no_4096_limit() -> Result<()> {
        let q = atom("a a a a a", Some(1));
        let title = 1u32 << FIELD;
        let hits = frequencies(&q, &[], 5001, |_| Ok(1), |_| {
            let mut rows: Positions = (0..5000).map(|d| (d, vec![0, 1, 2, 3, 4])).collect();
            rows.push((5000, (title..title+7).collect()));
            Ok(rows)
        })?;
        assert_eq!(hits, vec![(5000, 75)]);
        Ok(())
    }

    #[test]
    fn arbitrary_offsets_match_reference_positions() -> Result<()> {
        let mut seed = 0x23u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 27
        };
        let vocab = ["river", "river", "city", "a", "علم", "語", "word", "new"];
        let mut terms: BTreeMap<&str, Positions> = BTreeMap::new();
        let mut queries = Vec::new();
        for doc in 0..16u32 {
            for field in 0..3 {
                let mut stream = Vec::new();
                for offset in 0..150u32 {
                    let word = vocab[random() as usize % vocab.len()];
                    stream.push(word);
                    let rows = terms.entry(word).or_default();
                    if rows.last().is_none_or(|r| r.0 != doc) { rows.push((doc, Vec::new())); }
                    rows.last_mut().unwrap().1.push((field << FIELD) | offset);
                }
                let lo = random() as usize;
                for size in [1, 2, 3, 12, 72] {
                    let text = stream[lo..lo+size].join(" ");
                    queries.push(atom(&text, None));
                    queries.push(atom(&text, Some(field)));
                }
            }
        }
        let lengths = [450; 16];
        for q in queries {
            let expected = matcher::frequencies(&q, &lengths, &mut |word, _| {
                Ok(terms[word].iter().map(|(doc, pos)| Posting {
                    doc: *doc, positions: pos.clone()
                }).collect())
            })?;
            let actual = frequencies(&q, &[], 16, |_| Ok(1 + random() as usize), |word| {
                Ok(terms[word].clone())
            })?;
            assert_eq!(actual, expected, "{q:?}");
        }
        Ok(())
    }

    #[test]
    fn block_envelope_survives_shifting_average_and_idf() {
        for old in [1.0,19.5,1247.2,1.0e6] {
            for new in [1.0f64,210.7,3493.0,1.0e6] {
                for len in [1,17,220,17_000,2_000_000] {
                    for weight in [2,5,25,7_777,48_000_005] {
                        for df in [1,50_000,99_999] {
                            let idf=packed::inverse_frequency(100_000,df);
                            let bound=(weight as f64/5.0)/penalty(len,old);
                            let allowed=ceiling(bound,(new/old).max(1.0),idf);
                            assert!(idf*packed::saturation(weight,penalty(len,new)) <= allowed);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn suffix_envelopes_cover_every_later_row() {
        let lens = (0..4099).map(|i| (i*191)%3001+1).collect::<Vec<u32>>();
        let mut rows = (0..lens.len() as u32).map(|i|(i,(i*37)%233+2)).collect::<Rows>();
        let original = rows.clone();
        let bounds = impacts(&mut rows,&lens,523.0,&mut Vec::new());
        assert!(bounds.windows(2).all(|p|p[0]>=p[1]));
        for avg in [5.0f64,523.0,1701.0] {
            let mut max = 0.0f64;
            for (i,&(doc,w)) in rows.iter().enumerate().rev() {
                max = max.max(packed::saturation(w,penalty(lens[doc as usize],avg)));
                assert!(max <= ceiling(bounds[i/BLOCK],(avg/523.0).max(1.0),1.0));
            }
        }
        rows.sort_unstable();
        assert_eq!(rows,original);
    }

    #[test]
    fn band_prefix_retains_lexical_and_boosted_cutoff_ties() {
        for n in [129, 1101, 4096, 30000] {
            let mut rows=Vec::new();
            let mut counts=vec![0u32;CELLS];
            for i in 0..n {
                // Many ties, plus values immediately inside band boundaries.
                let b=if i%7==0 {252} else {(i*113+47)%CELLS};
                counts[b]+=1;
                rows.push(Occurrence {segment:0,doc:i as u16,length:b as u32,weight:5});
            }
            rows.sort_unstable_by_key(|r|std::cmp::Reverse(r.length));
            for i in (0..CELLS-1).rev() {counts[i]+=counts[i+1];}
            let col=Bands{rows:rows.into_boxed_slice(),counts:counts.into_boxed_slice()};
            let eval=|slice:&[Occurrence],k:usize| {
                let mut scores=slice.iter().map(|r|Point {
                    id:(n-r.doc as usize) as i64,segment:0,doc:r.doc as u32,
                    score:(r.length as f64 + if r.doc%2==0 {0.0} else {0.999999999}) / CELLS as f64
                }).collect::<Vec<_>>();
                scores.sort_unstable_by(cmp);
                scores.truncate(WINDOW);
                for p in &mut scores {
                    if p.doc%3!=0 {p.score*=1.20;}
                }
                scores.sort_unstable_by(cmp);
                scores.iter().take(k).map(|p|(p.id,p.score.to_bits())).collect::<Vec<_>>()
            };
            for k in [1,11,40,100,WINDOW] {
                assert_eq!(eval(col.prefix(k),k),eval(&col.rows,k),"n={n} k={k}");
            }
        }
    }

    #[test]
    fn strict_page_expands_past_non_evident_high_scores()->Result<()> {
        let dir=tempfile::tempdir()?;
        let path=dir.path().join("atlas.sft");
        let raw=(0..180).map(|i|store::Document {
            url:format!("https://example.test/{i}"),quality:if i<135 {0.2} else {0.9},
            timestamp:i64::MAX,
            text:if i<135 {"sunrise ".repeat(200)} else {"sunrise ".to_owned()+&"generic ".repeat(199)},
            ..Default::default()
        }).collect::<Vec<_>>();
        let digests=raw.iter().map(|d|crate::draft_words::digest(&d.text)).collect::<Vec<_>>();
        let bytes=super::super::encode(&raw,&digests,&vec![(0.0,0.0);raw.len()])?;
        let hash=blake3::hash(&bytes).to_hex().to_string();
        std::fs::write(&path,&bytes)?;
        let shard=Arc::new(Shard::open(&path,(1..=180).collect(),&hash,&mut Default::default())?);
        let tokens=shard.lens.iter().map(|&n|n as u64).sum::<u64>();
        let query=Search{q:"sunrise".into(),offset:2,limit:3,lexical:true,evidence_only:true,..Default::default()};
        let page=search(std::slice::from_ref(&shard),&[vec![]],180,tokens,&query)?;
        // Compare both wire representations including proof fields and scores.
        assert!(page.get("cached").is_none());
        let body=search_http(std::slice::from_ref(&shard),&[vec![]],180,tokens,&query)?;
        let mut wire:Value=serde_json::from_str(&body)?;
        let mut expected:Value=serde_json::from_str(&serde_json::to_string(&page)?)?;
        assert_eq!(wire.as_object_mut().unwrap().remove("cached"),Some(Value::Bool(false)));
        wire["elapsed_ms"]=Value::Null;
        expected["elapsed_ms"]=Value::Null;
        assert_eq!(wire,expected);
        assert_eq!(page["results"][0]["id"],138);
        assert_eq!(page["results"][2]["id"],140);
        assert_eq!(page["has_more"],true);
        assert_eq!(page["partial"],false);
        let last=search(&[shard],&[vec![]],180,tokens,&Search{offset:43,..query})?;
        assert_eq!(last["results"].as_array().unwrap().len(),2);
        assert_eq!(last["has_more"],false);
        Ok(())
    }

    #[test]
    fn warm_append_retire_and_mask_match_full_lexical_window() -> Result<()> {
        use super::super::{Doc,volatile};
        fn shard(first: i64, size: usize, pad: usize) -> Result<Arc<Shard>> {
            let source = (0..size).map(|i| store::Document {
                text: "warmprobe ".repeat((i*7)%23) + &"filler ".repeat(1+pad+i%19),
                ..store::Document::default()
            }).collect::<Vec<_>>();
            let (index,lens) = volatile::Index::build(&source)?;
            let docs = (0..size).map(|i|Doc { quality:(i%11) as f64/10.0,
                    timestamp:i64::MAX, seo:(i%2) as f64, pagerank:(i%3) as f64/2.0,
                    ..Doc::default() }).collect();
            Ok(Arc::new(Shard {ids:(first..first+size as i64).collect(),
                lens,docs,index,display:Default::default(),bytes:0,_grant:Default::default()}))
        }
        let query = atom("warmprobe",None);
        let mut segments = vec![shard(1,2700,1)?];
        let mut masks = vec![Vec::new()];
        for stage in 0..5 {
            match stage {
                1 => {segments.push(shard(3001,1237,170)?); masks.push(Vec::new());}
                2 => {masks[0] = vec![0b01110101;2700usize.div_ceil(8)];}
                3 => {segments.remove(0); masks.remove(0);}
                4 => {segments[0]=shard(3001,1237,2)?; masks[0]=vec![0x55;1237usize.div_ceil(8)];}
                _ => {}
            }
            let mut docs=0u64;
            let mut tokens=0u64;
            let mut hits=Vec::new();
            for (i,s) in segments.iter().enumerate() {
                let mask=&masks[i];
                for (d,&n) in s.lens.iter().enumerate() {
                    if mask.is_empty() || mask[d/8]&(1<<(d%8))==0 {
                        docs+=1;
                        tokens+=u64::from(n);
                    }
                }
                for (d,w) in column(s,mask,&query)? { hits.push((i,d,w)); }
            }
            let idf=packed::inverse_frequency(docs,hits.len() as u64);
            let avg=tokens as f64/docs as f64;
            let mut full:Vec<Point>=hits.iter().map(|&(i,d,w)| {
                let s=&segments[i];
                Point{segment:i,doc:d,id:s.ids[d as usize],
                    score:idf*packed::saturation(w,penalty(s.lens[d as usize],avg))}
            }).collect();
            full.sort_unstable_by(cmp);
            full.truncate(WINDOW);
            for wanted in [1,11,101,WINDOW] {
                let expected=finish(&segments,full.clone(),wanted);
                let (actual,count)=rank(&segments,&masks,docs,tokens,
                    std::slice::from_ref(&query),&Expr::Atom(0),wanted)?;
                assert_eq!(count,full.len());
                let ids=|points:&[Point]|points.iter().map(|p|(p.id,p.score.to_bits())).collect::<Vec<_>>();
                assert_eq!(ids(&actual),ids(&expected),"stage {stage}, wanted {wanted}");
            }
        }
        Ok(())
    }

    #[test]
    fn flat_queries_keep_the_general_matcher_window_after_edits() -> Result<()> {
        use super::super::{Doc,volatile};
        fn make(first: i64, n: usize, salt: usize) -> Result<Arc<Shard>> {
            let raw=(0..n).map(|i| {
                let x=i+salt;
                store::Document {
                    title: if x%11==0 {"silver".into()} else {String::new()},
                    url: format!("test/{x}"),
                    text: "stone ".repeat(x%7)+"river ".repeat(x%4).as_str()
                         + "silver ".repeat(x%2).as_str()+"plain",
                    ..store::Document::default()
                }
            }).collect::<Vec<_>>();
            let (index,lens)=volatile::Index::build(&raw)?;
            let docs=(0..n).map(|i|Doc{quality:(i%11) as f64/10.0,
                timestamp:i64::MAX,seo:(i%2) as f64,pagerank:(i%3) as f64/2.0,
                ..Doc::default()}).collect();
            Ok(Arc::new(Shard{ids:(first..first+n as i64).collect(),docs,lens,index,
                display:Default::default(),bytes:0,_grant:Default::default()}))
        }
        use crate::matcher::Expr::{And,Atom as A,Not,Or};
        let a=atom("stone",None);
        let b=atom("river",None);
        let c=atom("silver",Some(1));
        let absent=atom("absent",None);
        let cases=[
            (vec![a.clone(),b.clone()],And(vec![A(0),A(1)])),
            (vec![b.clone(),a.clone()],Or(vec![A(0),A(1)])),
            (vec![a.clone(),b.clone()],Not(Box::new(A(0)),Box::new(A(1)))),
            (vec![a.clone(),a.clone()],Or(vec![A(0),A(1)])),
            (vec![b.clone(),b.clone()],Not(Box::new(A(0)),Box::new(A(1)))),
            (vec![a.clone(),absent.clone()],And(vec![A(0),A(1)])),
            (vec![a.clone(),b.clone(),c.clone()],And(vec![A(0),A(1),A(2)])),
            (vec![b.clone(),c,absent],Or(vec![A(0),A(1),A(2)])),
        ];
        assert!(flat_mode(&[a.clone(),b.clone()],&Not(Box::new(A(1)),Box::new(A(0)))).is_none());
        assert!(flat_mode(&[a,atom("silver river",None)],&Or(vec![A(0),A(1)])).is_none());
        let mut segments=vec![make(1,2513,7)?,make(3001,301,13)?];
        let mut masks=vec![Vec::new(),Vec::new()];
        for stage in 0..4 {
            match stage {
                1 => {masks[0]=vec![0x12;2513usize.div_ceil(8)];}
                2 => {segments.push(make(4001,502,13)?);masks.push(vec![0x73;502usize.div_ceil(8)]);}
                3 => {segments[0]=make(1,2513,4)?;masks[1]=vec![0xff;301usize.div_ceil(8)];}
                _ => {}
            }
            let (mut docs,mut tokens)=(0u64,0u64);
            for (s,mask) in segments.iter().zip(&masks) {
                for (d,&len) in s.lens.iter().enumerate() {
                    if mask.is_empty() || mask[d/8]&(1<<(d%8))==0 {docs+=1;tokens+=len as u64;}
                }
            }
            for (atoms,expr) in &cases {
                let mode=flat_mode(atoms,expr).unwrap();
                let nested=And(vec![expr.clone()]);
                assert!(flat_mode(atoms,&nested).is_none());
                for wanted in [1,11,109,WINDOW] {
                    let expected=rank(&segments,&masks,docs,tokens,atoms,&nested,wanted)?;
                    let avg=tokens as f64/docs as f64;
                    let actual=if atoms.len()==2 {flat::<2>(&segments,&masks,docs,avg,atoms,mode,wanted)?}
                               else {flat::<3>(&segments,&masks,docs,avg,atoms,mode,wanted)?};
                    let actual=actual.context("small test columns exceed posting budget")?;
                    let key=|v:&[Point]|v.iter().map(|p|(p.id,p.segment,p.doc,p.score.to_bits())).collect::<Vec<_>>();
                    assert_eq!(actual.1,expected.1,"stage {stage} {expr:?}");
                    assert_eq!(key(&actual.0),key(&expected.0),"stage {stage} {expr:?} k={wanted}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn pruning_preserves_tied_ids() {
        let mut points = Vec::new();
        let mut bound: Option<Point> = None;
        for id in (1..=15_000).rev() {
            let p = Point { id, score: 1.0, segment: 0, doc: id as u32 };
            if bound.is_some_and(|b| cmp(&p, &b) != Ordering::Less) { continue; }
            points.push(p);
            if points.len() == 2*WINDOW { bound = trim(&mut points); }
        }
        trim(&mut points);
        points.sort_unstable_by(cmp);
        assert!(points.iter().map(|p| p.id).eq(1..=WINDOW as i64));
    }
}
