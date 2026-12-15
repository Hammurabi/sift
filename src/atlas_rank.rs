//! Resident Atlas search. Stable document IDs make the second sort key
//! independent of the order in which the snapshot builder finished work.
use super::{Atlas, Candidate, Doc, MAX_FILE, Plan, Profile, Rows, Search, WINDOW,
            compile15, matcher, packed, read_file, store};
use super::super::{Hit, MAX_LIMIT, MAX_OFFSET};
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use crate::matcher::{Atom, Expr};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::BTreeMap;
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
        Ok(Self { index, ids, tokens, projected, memory, gaps:Vec::new() })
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

// Keep the hot vector small. With sorted segments and a strictly increasing
// map inside each, (segment, ordinal) has the same order as the stable ID.
#[derive(Clone, Copy)]
struct Point {
    score: f64,
    segment: u32,
    doc: u32,
}

fn cmp(a:&Point,b:&Point) -> Ordering {
    b.score.total_cmp(&a.score)
        .then(a.segment.cmp(&b.segment))
        .then(a.doc.cmp(&b.doc))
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
}

impl Window {
    fn new(wanted:usize) -> Self {
        Self { points:Vec::with_capacity(2*WINDOW), count:0, wanted, floor:0.0 }
    }

    #[inline]
    fn push(&mut self, segment:u32, doc:u32, score:f64) {
        if self.points.len()==2*WINDOW { cut(&mut self.points,WINDOW); }
        self.points.push(Point { segment, doc, score });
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

    fn finish(mut self, segments:&[Arc<Segment>], now:i64) -> (Vec<Point>,usize) {
        cut(&mut self.points,WINDOW);
        for p in &mut self.points {
            let d = &segments[p.segment as usize].index.docs[p.doc as usize];
            p.score *= Candidate { timestamp:d.timestamp, quality:d.quality, seo:d.seo,
                pagerank:d.pagerank, ..Candidate::default() }.boost(now);
        }
        if self.wanted>0 { cut(&mut self.points,self.wanted); }
        self.points.sort_unstable_by(cmp);
        (self.points,self.count.min(WINDOW))
    }
}

#[inline]
fn norm(len:u32, avg:f64) -> f64 { 1.2*(0.25+0.75*len as f64/avg) }

fn single(out:&mut Window, s:u32, segment:&Segment, key:&str, list:&[(u32,u32)],
          avg:f64, idf:f64) {
    let lens = &segment.index.lens;
    out.count += list.len();
    let value = |d:u32,w:u32| idf * packed::saturation(w,norm(lens[d as usize],avg));
    if let Some(p) = segment.projected.get(key).filter(|_|out.wanted>0) {
        for (b, indices) in p.order.chunks(BLOCK).enumerate() {
            out.certify();
            if p.ceiling(b,segment.index.avg,avg,idf)*1.201 < out.floor { break; }
            for &idx in indices {
                let (d,w) = list[idx as usize];
                out.push(s,d,value(d,w));
            }
        }
    } else {
        for &(d,w) in list { out.push(s,d,value(d,w)); }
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
fn two(out:&mut Window, s:u32, segment:&Segment, mode:Pair, lists:&[&[(u32,u32)]],
       avg:f64, idf:&[f64]) {
    let (a,b) = (lists[0],lists[1]);
    let lens = &segment.index.lens;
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
            out.push(s,d,score);
            out.count+=1;
        }
    }
}

fn rank(segments:&[Arc<Segment>], plan:&Plan, atoms:&[Atom], keys:&[String],
        wanted:usize, now:i64) -> Result<Option<(Vec<Point>,usize,bool)>> {
    let Some(expr) = plan.expression.as_ref() else { return Ok(None); };
    let mut df = vec![0u64;keys.len()];
    let (mut docs,mut tokens) = (0u64,0u64);
    let mut previous = 0;
    let mut partial = false;
    ensure!(segments.len()<=u32::MAX as usize,"too many segments");
    for seg in segments {
        ensure!(seg.ids[0]>previous,"overlapping Atlas segments");
        previous = *seg.ids.last().unwrap();
        docs += seg.len() as u64;
        tokens += seg.tokens;
        for (i,key) in keys.iter().enumerate() {
            if let Some(list) = seg.index.columns.get(key) { df[i]+=list.len() as u64; }
            else if !seg.certifies_absent(key) { partial=true; }
        }
    }
    // A missing operand is not a certificate of absence. A gap on NOT
    // must not allow a document to qualify through an omitted exclusion.
    if docs==0 || df.contains(&0) || (partial && plan.has_exclusions) { return Ok(None); }
    let avg = tokens as f64/docs as f64;
    let idf = df.into_iter().map(|d|packed::inverse_frequency(docs,d)).collect::<Vec<_>>();
    let mut out = Window::new(wanted);
    let mut lists = Vec::with_capacity(keys.len());
    for (s,seg) in segments.iter().enumerate() {
        let s = s as u32;
        lists.clear();
        lists.extend(keys.iter().map(|k|seg.index.columns.get(k).unwrap_or_default()));
        if matches!(expr,Expr::Atom(0)) && keys.len()==1 {
            single(&mut out,s,seg,&keys[0],lists[0],avg,idf[0]);
        } else if let Some(mode) = pair(expr).filter(|_|keys.len()==2) {
            two(&mut out,s,seg,mode,&lists,avg,&idf);
        } else {
            // Retain the shared Boolean evaluator's branch-level score
            // credits for nested groups, including inner exclusions.
            let evaluation = matcher::evaluate_with(atoms,expr,&seg.index.lens,
                |_,_|anyhow::bail!("unexpected position lookup"), |a| {
                    let i=atoms.iter().position(|v|v==a).unwrap();
                    Ok(Some(lists[i].to_vec()))
                })?;
            out.count += evaluation.hits.len();
            for hit in evaluation.hits {
                let n = norm(seg.index.lens[hit.doc as usize],avg);
                let score = hit.frequencies.iter().map(|&(i,w)|idf[i]*packed::saturation(w,n)).sum();
                out.push(s,hit.doc,score);
            }
        }
    }
    let (points,count) = out.finish(segments, now);
    Ok(Some((points,count,partial)))
}

/// A caller owns the live transaction, verifies snapshot currency, and
/// retries on the mutable index if the requested feature needs that reader.
/// The count and average use all segments, including nonmatching ones.
pub fn search_segments(segments:&[Arc<Segment>], q:&Search) -> Result<Option<Value>> {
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
    let Some((points,count,partial)) = rank(segments,&plan,&atoms,&keys,wanted,store::now())?
        else { return Ok(None); };

    let mut anchors = plan.terms.clone();
    anchors.sort_by_key(|s|std::cmp::Reverse(s.len()));
    let mut hits = Vec::with_capacity(limit);
    let mut verified = 0;
    for p in points.iter().skip(if q.evidence_only {0} else {q.offset}) {
        let seg = &segments[p.segment as usize];
        let d = &seg.index.docs[p.doc as usize];
        let (proof,snippet) = super::excerpt(d,&plan,&anchors,q.evidence || q.evidence_only,
                                            q.evidence_only,false);
        if q.evidence_only {
            if proof.is_none() { continue; }
            verified+=1;
            if verified>end { break; }
            if verified<=q.offset { continue; }
        }
        hits.push(Hit {
            id:seg.ids[p.doc as usize], url:d.url.clone(), title:d.title.clone(),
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
    use super::super::Columns;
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
