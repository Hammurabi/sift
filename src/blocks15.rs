//! Exact first-stage ranking for compiled term columns. The outer reader
//! authenticates the complete column, including maxima, before calling us.
//! Rows use zero-based ordinals. Results use the public one-based IDs.
use crate::{joint, packed, reference::Corpus};
use anyhow::{ensure, Context, Result};
use std::cmp::Ordering;
use std::collections::BinaryHeap;

type Row = (u32, u32);
type Hits = Vec<(i64, f64)>;
const WIDTH: usize = 1024;
type Mask = [u64; WIDTH / 64];
const BLOCKED: u8 = 0xb1;
const BITMAP: u8 = 4;
const DEFAULT_FIVE: u8 = 8;
const SCALE: f64 = 16384.0;

fn universe(model: &Corpus) -> Result<u32> {
    ensure!((2..=1_000_001).contains(&model.lens.len()) &&
            model.avg > 0.0 && model.avg.is_finite(), "invalid column universe");
    Ok((model.lens.len() - 1) as u32)
}

fn saturation(model: &Corpus, d: u32, weight: u32) -> Result<f64> {
    let len = model.len(i64::from(d) + 1)?;
    let norm = 1.2 * (0.25 + 0.75 * f64::from(len) / model.avg);
    Ok(packed::saturation(weight, norm))
}

pub(crate) fn df(data: &[u8]) -> Result<u64> {
    ensure!(data.len() >= 9, "short score column");
    let n = u32::from_le_bytes(data[1..5].try_into()?);
    ensure!((1..=1_000_000).contains(&n), "invalid score column DF");
    Ok(n.into())
}

fn boundary(data: &[u8]) -> Result<usize> {
    ensure!(data.len() >= 9 && data[0] & !(2 | BITMAP | DEFAULT_FIVE) == 0,
            "invalid score plane");
    let len = u32::from_le_bytes(data[5..9].try_into()?) as usize;
    ensure!(len <= data.len() - 9 && (data[0] & BITMAP == 0 || len == WIDTH / 8),
            "invalid membership length");
    Ok(9 + len)
}

fn put(mut x: u32, dst: &mut Vec<u8>) {
    while x >= 128 { dst.push(128 | x as u8); x >>= 7; }
    dst.push(x as u8);
}
fn get(input: &mut &[u8]) -> Result<u32> {
    let mut x = 0u64;
    for shift in (0..=28).step_by(7) {
        let (&b, tail) = input.split_first().context("missing frequency correction")?;
        *input = tail;
        x |= u64::from(b & 127) << shift;
        if b < 128 {
            ensure!(shift == 0 || b != 0, "noncanonical frequency correction");
            return Ok(x.try_into()?);
        }
    }
    anyhow::bail!("oversized frequency correction")
}

// IDs and frequencies compete independently. In the frequency plane a
// single body occurrence is the implicit value. Charge only different rows.
// In a dense tile a literal bitmap can beat recursive median coding and
// supports intersection before any TF payload has to be decoded.
fn plane(rows: &[Row], max: u32, tiled: bool) -> Result<Vec<u8>> {
    let mut data = joint::encode(rows, max, false)?;
    let end = boundary(&data)?;
    let mut delta = Vec::new();
    let mut start = 0;
    for (i, &(_, w)) in rows.iter().enumerate() {
        if w != 5 {
            put((i - start) as u32, &mut delta);
            put(w, &mut delta);
            start = i + 1;
            if delta.len() >= data.len() - end { break; }
        }
    }
    if delta.len() < data.len() - end {
        data.truncate(end);
        data[0] = DEFAULT_FIVE;
        data.extend(delta);
    }
    if tiled && end - 9 >= WIDTH / 8 {
        let mut bits = [0u8; WIDTH / 8];
        for &(d, _) in rows { bits[d as usize / 8] |= 1 << (d % 8); }
        data[0] |= BITMAP;
        data[5..9].copy_from_slice(&((WIDTH / 8) as u32).to_le_bytes());
        data.splice(9..end, bits);
    }
    Ok(data)
}

fn mask(data: &[u8]) -> Result<Mask> {
    let mut bits = [0u64; WIDTH / 64];
    let end = boundary(data)?;
    ensure!(data[0] & BITMAP != 0, "missing score bitmap");
    for (dst, src) in bits.iter_mut().zip(data[9..end].chunks_exact(8)) {
        *dst = u64::from_le_bytes(src.try_into()?);
    }
    ensure!(bits.iter().map(|b| u64::from(b.count_ones())).sum::<u64>() == df(data)?,
            "incorrect bitmap population");
    Ok(bits)
}

fn unpack(data: &[u8], max: u32) -> Result<Vec<Row>> {
    let count = df(data)? as usize;
    let end = boundary(data)?;
    ensure!(count <= max as usize && (data[0] & DEFAULT_FIVE == 0 || data[0] & 2 == 0),
            "invalid score plane size");
    if data[0] & (BITMAP | DEFAULT_FIVE) == 0 { return joint::decode(data, max); }
    // A dense [0,count) ordinal range takes zero bits. Reuse the same TF
    // decoder for both membership representations.
    let mut raw = data[..9].to_vec();
    raw[0] &= 2;
    let bitmap = data[0] & BITMAP != 0;
    if bitmap {
        ensure!(max <= WIDTH as u32, "oversized bitmap universe");
        raw[5..9].fill(0);
    } else {
        raw.extend_from_slice(&data[9..end]);
    }
    if data[0] & DEFAULT_FIVE == 0 {
        raw.extend_from_slice(&data[end..]);
    } else {
        let mut input = &data[end..];
        let mut i = 0;
        while !input.is_empty() {
            let gap = get(&mut input)? as usize;
            ensure!(gap < count - i, "frequency correction out of range");
            raw.resize(raw.len() + gap, 5);
            let weight = get(&mut input)?;
            ensure!(weight > 0 && weight != 5, "invalid frequency correction");
            put(weight, &mut raw);
            i += gap + 1;
        }
        raw.resize(raw.len() + count - i, 5);
    }
    let mut rows = joint::decode(&raw, if bitmap { count as u32 } else { max })?;
    if bitmap {
        let mut i = 0;
        for (k, mut bits) in mask(data)?.into_iter().enumerate() {
            while bits != 0 {
                let d = k as u32 * 64 + bits.trailing_zeros();
                ensure!(d < max, "bitmap outside ordinal interval");
                rows[i].0 = d;
                i += 1;
                bits &= bits - 1;
            }
        }
    }
    Ok(rows)
}

pub(crate) fn encode(rows: &[Row], model: &Corpus) -> Result<Vec<u8>> {
    let max = universe(model)?;
    ensure!(!rows.is_empty() && rows.len() as u64 <= model.total &&
            rows.iter().all(|&(d,w)| w > 0 && model.lens.get(d as usize + 1).is_some_and(|&n|n>0)),
            "invalid score column");
    let mut best = plane(rows, max, false)?;
    if rows.len() > WIDTH && max as usize > WIDTH {
        let mut tiled = vec![BLOCKED];
        tiled.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for group in rows.chunk_by(|a,b| a.0 / WIDTH as u32 == b.0 / WIDTH as u32) {
            let block = group[0].0 / WIDTH as u32;
            let base = block * WIDTH as u32;
            let mut peak = 0f64;
            let mut local = Vec::with_capacity(group.len());
            for &(d,w) in group {
                peak = peak.max(saturation(model,d,w)?);
                local.push((d-base,w));
            }
            let bytes = plane(&local, (max-base).min(WIDTH as u32), true)?;
            // A power-of-two scale preserves the significand. Rounding up
            // cannot lose the maximum even when a score lies on the grid.
            let ceiling = (peak*SCALE).ceil() as u16;
            tiled.extend_from_slice(&(block as u16).to_le_bytes());
            tiled.extend_from_slice(&ceiling.to_le_bytes());
            tiled.extend_from_slice(&u16::try_from(bytes.len())?.to_le_bytes());
            tiled.extend(bytes);
        }
        // Avoid large overhead on scattered lists. Keep huge lists tiled
        // regardless so query scratch stays bounded even on repetitive data.
        if tiled.len() <= best.len() + best.len()/8 || rows.len() > 65_536 { best=tiled; }
    }
    ensure!(decode(&best,model)? == rows, "score column round trip failed");
    Ok(best)
}

#[derive(Clone, Copy)]
struct Tile<'a> {
    base: u32,
    width: u32,
    upper: f64,
    body: &'a [u8],
}

fn tiles<'a>(data: &'a [u8], max: u32, mut visit: impl FnMut(Tile<'a>) -> Result<()>) -> Result<()> {
    let expected = df(data)?;
    let mut input = &data[5..];
    let mut count = 0;
    let mut next = 0;
    while !input.is_empty() {
        ensure!(input.len() >= 6, "short block directory");
        let index = u16::from_le_bytes(input[..2].try_into()?);
        let ceiling = u16::from_le_bytes(input[2..4].try_into()?);
        let size = u16::from_le_bytes(input[4..6].try_into()?) as usize;
        let base = u32::from(index) * WIDTH as u32;
        ensure!(size <= input.len() - 6 && base >= next && base < max && ceiling > 0 &&
                ceiling <= (2.2 * SCALE).ceil() as u16, "invalid block directory");
        let body = &input[6..6+size];
        let width = (max-base).min(WIDTH as u32);
        let n = df(body)?;
        ensure!(n <= u64::from(width), "block DF exceeds width");
        boundary(body)?;
        count += n;
        visit(Tile { base, width, upper:f64::from(ceiling)/SCALE, body })?;
        next = base + width;
        input = &input[6+size..];
    }
    ensure!(count == expected, "inconsistent term DF");
    Ok(())
}

pub(crate) fn decode(data: &[u8], model: &Corpus) -> Result<Vec<Row>> {
    let max = universe(model)?;
    let count = df(data)?;
    ensure!(count <= model.total, "column exceeds corpus");
    if data[0] != BLOCKED {
        let rows = unpack(data,max)?;
        for &(d,_) in &rows { model.len(i64::from(d)+1)?; }
        return Ok(rows);
    }
    let mut out = Vec::with_capacity(count as usize);
    tiles(data,max,|t| {
        let mut peak = 0f64;
        for (local,w) in unpack(t.body,t.width)? {
            let d = t.base+local;
            peak = peak.max(saturation(model,d,w)?);
            out.push((d,w));
        }
        ensure!((peak*SCALE).ceil() == t.upper*SCALE, "inconsistent block maximum");
        Ok(())
    })?;
    Ok(out)
}

// SSE2 is a baseline feature on mainstream x86-64 targets. Avoid requiring
// a runtime ISA probe or aligned addresses. The portable path is identical.
fn meet(left: &mut Mask, right: &Mask) {
    #[cfg(all(target_arch="x86_64",target_feature="sse2"))]
    {
        use std::arch::x86_64::{_mm_and_si128,_mm_loadu_si128,_mm_storeu_si128};
        for i in (0..left.len()).step_by(2) {
            // SAFETY: two adjacent u64s occupy exactly 16 valid bytes.
            // Both arrays contain 16 elements, i ranges from 0 to 14,
            // unaligned access is explicit and the mutable array is unique.
            unsafe {
                let p = left.as_mut_ptr().add(i).cast();
                let a = _mm_loadu_si128(p);
                let b = _mm_loadu_si128(right.as_ptr().add(i).cast());
                _mm_storeu_si128(p,_mm_and_si128(a,b));
            }
        }
    }
    #[cfg(not(all(target_arch="x86_64",target_feature="sse2")))]
    for (a,b) in left.iter_mut().zip(right) { *a &= *b; }
}

#[derive(PartialEq)]
struct Hit(i64,f64);
impl Eq for Hit {}
impl Ord for Hit {
    fn cmp(&self,other:&Self)->Ordering {
        // Keep the weakest score (largest ID for exact ties) at the root.
        other.1.total_cmp(&self.1).then(self.0.cmp(&other.0))
    }
}
impl PartialOrd for Hit {
    fn partial_cmp(&self,other:&Self)->Option<Ordering> { Some(self.cmp(other)) }
}

enum Piece<'a> {
    Packed(Tile<'a>),
    Plain(Vec<Row>),
}
#[derive(Default)]
struct Job<'a> {
    base: u32,
    bound: f64,
    pieces: Vec<(f64,Piece<'a>)>,
}
#[derive(Default)]
struct Counters {
    tiles: usize,
    decoded: usize,
    scored: usize,
}

// Scores are accumulated in original atom order. Reordering *blocks* is
// independent of this order. The sum of per-term upper bounds is safe
// because all terms are nonnegative and addition is monotone in each.
fn run<'a>(data:&[&'a [u8]], model:&Corpus, limit:usize, all:bool,
           stats:&mut Counters) -> Result<Hits> {
    let max = universe(model)?;
    ensure!((1..=64).contains(&data.len()), "invalid score column count");
    if limit == 0 { return Ok(Vec::new()); }
    let mut jobs: Vec<Job<'a>> = (0..max as usize).step_by(WIDTH)
        .map(|i|Job {base:i as u32,..Job::default()}).collect();
    for &bytes in data {
        let n = df(bytes)?;
        ensure!(n <= model.total, "invalid term DF");
        let idf = packed::inverse_frequency(model.total,n);
        if bytes[0] == BLOCKED {
            tiles(bytes,max,|t| {
                let job = &mut jobs[t.base as usize / WIDTH];
                job.bound += idf*t.upper;
                job.pieces.push((idf,Piece::Packed(t)));
                stats.tiles += 1;
                Ok(())
            })?;
        } else {
            // Short lists have no directory. Build their small exact maps
            // once, so an OR with a rare operand can still prune dense ones.
            let rows = unpack(bytes,max)?;
            for group in rows.chunk_by(|a,b| a.0 / WIDTH as u32 == b.0 / WIDTH as u32) {
                let job = &mut jobs[group[0].0 as usize / WIDTH];
                let mut local = Vec::with_capacity(group.len());
                let mut peak = 0f64;
                for &(d,w) in group {
                    peak = peak.max(saturation(model,d,w)?);
                    local.push((d-job.base,w));
                }
                job.bound += idf*peak;
                job.pieces.push((idf,Piece::Plain(local)));
            }
        }
    }
    jobs.retain(|job| !job.pieces.is_empty() && (!all || job.pieces.len()==data.len()));
    jobs.sort_unstable_by(|a,b| b.bound.total_cmp(&a.bound).then(a.base.cmp(&b.base)));
    let mut heap = BinaryHeap::<Hit>::with_capacity(limit.min(max as usize));
    'blocks: for job in jobs {
        // Retain equality: a later block can still improve the ID tie break.
        if heap.len()==limit && heap.peek().is_some_and(|h|h.1 > job.bound) { break; }
        let mut allowed: Mask = [if all {u64::MAX} else {0}; WIDTH / 64];
        if all {
            // Reject disjoint membership before reading either TF stream.
            for (_,piece) in &job.pieces {
                if let Piece::Packed(t) = piece {
                    if t.body[0]&BITMAP != 0 {
                        meet(&mut allowed,&mask(t.body)?);
                        if allowed.iter().all(|&x|x==0) { continue 'blocks; }
                    }
                }
            }
        }
        let mut scores = [0.0; WIDTH];
        for (idf,piece) in job.pieces {
            let rows = match piece {
                Piece::Plain(rows) => rows,
                Piece::Packed(t) => {
                    stats.decoded += 1;
                    unpack(t.body,t.width)?
                }
            };
            let mut here = [0u64; WIDTH / 64];
            for (ord,w) in rows {
                let i = ord as usize;
                let bit = 1u64 << (i % 64);
                if all && allowed[i/64]&bit == 0 { continue; }
                here[i/64] |= bit;
                scores[i] += idf*saturation(model,job.base+ord,w)?;
                stats.scored += 1;
            }
            if all {
                meet(&mut allowed,&here);
                if allowed.iter().all(|&x|x==0) { continue 'blocks; }
            } else {
                for (a,b) in allowed.iter_mut().zip(here) { *a |= b; }
            }
        }
        for (word,mut bits) in allowed.into_iter().enumerate() {
            while bits != 0 {
                let local = word*64 + bits.trailing_zeros() as usize;
                let hit = Hit(i64::from(job.base)+local as i64+1,scores[local]);
                if heap.len() < limit { heap.push(hit); }
                else if heap.peek().is_some_and(|worst|hit < *worst) {
                    *heap.peek_mut().unwrap() = hit;
                }
                bits &= bits-1;
            }
        }
    }
    Ok(heap.into_sorted_vec().into_iter().map(|Hit(d,s)|(d,s)).collect())
}

/// Single or flat positive OR. Pass columns in canonical atom order.
pub(crate) fn search(data:&[&[u8]], model:&Corpus, limit:usize) -> Result<Hits> {
    run(data,model,limit,false,&mut Counters::default())
}

/// Flat positive AND. Missing operand lists are the caller's fallback case.
pub(crate) fn intersect(data:&[&[u8]], model:&Corpus, limit:usize) -> Result<Hits> {
    run(data,model,limit,true,&mut Counters::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn corpus(n: usize) -> Result<Corpus> {
        let mut lens = vec![100;n+1];
        lens[0] = 0;
        Corpus::new(lens,vec![0.5;n+1])
    }
    fn mix(mut x:u32)->u32 {
        x = (x^(x>>16)).wrapping_mul(0x7feb352d);
        x = (x^(x>>15)).wrapping_mul(0x846ca68b);
        x^(x>>16)
    }
    fn exhaustive(cols: &[&[Row]], model:&Corpus, k:usize, all:bool)->Result<Hits> {
        let mut scores = BTreeMap::<u32,(usize,f64)>::new();
        for col in cols {
            let idf = packed::inverse_frequency(model.total,col.len() as u64);
            for &(d,w) in *col {
                let (count,value) = scores.entry(d).or_default();
                *count += 1;
                *value += idf*saturation(model,d,w)?;
            }
        }
        let mut out:Hits = scores.into_iter().filter(|(_,r)| !all || r.0==cols.len())
            .map(|(d,(_,s))|(i64::from(d)+1,s)).collect();
        out.sort_unstable_by(|a,b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        out.truncate(k);
        Ok(out)
    }

    #[test]
    fn exact_pruning_even_at_the_full_candidate_window() -> Result<()> {
        let n = 32_768;
        let model = corpus(n)?;
        let make = |seed:u32| (0..n as u32).filter(|&d|mix(d^seed)<0x76000000)
            .map(|d|(d,if d<6144 {45+d%7} else {5})).collect::<Vec<_>>();
        let a = make(71);
        let b = make(1099);
        let x = encode(&a,&model)?;
        let y = encode(&b,&model)?;
        let data = [x.as_slice(),y.as_slice()];
        assert_eq!((x[0],y[0]),(BLOCKED,BLOCKED));
        let whole_bytes = plane(&a,n as u32,false)?.len()+plane(&b,n as u32,false)?.len();
        for all in [false,true] {
            for k in [10,1101] {
                let mut stats = Counters::default();
                let ranked = run(&data,&model,k,all,&mut stats)?;
                assert_eq!(ranked,exhaustive(&[&a,&b],&model,k,all)?);
                assert!(stats.decoded > 0 && stats.decoded < stats.tiles/2);
                println!("BLOCKS15 {}",serde_json::json!({
                    "documents":n,"and":all,"limit":k,"tiles":stats.tiles,
                    "decoded":stats.decoded,"scored":stats.scored,"postings":a.len()+b.len(),
                    "column_bytes":x.len()+y.len(),"unsplit_bytes":whole_bytes
                }));
            }
        }

        let complementary = (0..n as u32).filter(|&d|mix(d^71)>=0x76000000)
            .map(|d|(d,5)).collect::<Vec<_>>();
        let c = encode(&complementary,&model)?;
        let mut stats = Counters::default();
        assert!(run(&[&x,&c],&model,1101,true,&mut stats)?.is_empty());
        assert_eq!(stats.decoded,0);
        let mut bad = x;
        bad[7..9].fill(0);
        assert!(decode(&bad,&model).is_err());
        Ok(())
    }

    #[test]
    fn mixed_sparse_repeated_terms_gaps_and_ties() -> Result<()> {
        let n = 8201;
        let mut lens = (0..=n).map(|i|if i%113==0 {0} else {100+i%7}).collect::<Vec<u32>>();
        lens[n as usize] = 997;
        let model = Corpus::new(lens,vec![0.5;n as usize+1])?;
        let a = (0..n).filter(|&d|(d+1)%113!=0 && mix(d)%2==0)
            .map(|d|(d,if d%2==0 {25} else {2})).collect::<Vec<_>>();
        let b = vec![(3,5),(21,5),(1023,10),(1024,5),(2005,u32::MAX),(8200,5)];
        let x = encode(&a,&model)?;
        let y = encode(&b,&model)?;
        assert_eq!(df(&x)?,a.len() as u64);
        assert_eq!(decode(&y,&model)?,b);
        for k in [0,1,7,100,1101,10_000] {
            assert_eq!(search(&[&x],&model,k)?,exhaustive(&[&a],&model,k,false)?);
            assert_eq!(search(&[&x,&y,&x],&model,k)?,exhaustive(&[&a,&b,&a],&model,k,false)?);
            assert_eq!(intersect(&[&x,&y],&model,k)?,exhaustive(&[&a,&b],&model,k,true)?);
        }
        Ok(())
    }

    #[test]
    fn residuals_and_invalid_inputs() -> Result<()> {
        let model = corpus(2048)?;
        let mut rows = (0..1000).map(|d|(d,5)).collect::<Vec<_>>();
        rows[800].1 = 2;
        let data = encode(&rows,&model)?;
        assert_eq!(data[0],DEFAULT_FIVE);
        assert_eq!(decode(&data,&model)?,rows);
        assert!(decode(&data[..data.len()-1],&model).is_err());
        let mut bad = data;
        bad.extend_from_slice(&[0x80;5]);
        assert!(decode(&bad,&model).is_err());
        assert!(encode(&[(0,1),(0,10)],&model).is_err());
        assert!(encode(&[(2048,5)],&model).is_err());
        assert!(encode(&[(0,0)],&model).is_err());
        assert!(decode(&[],&model).is_err());
        let mut mask = [u64::MAX; WIDTH / 64];
        let keep = std::array::from_fn(|i|0x1234_u64.rotate_right(i as u32));
        meet(&mut mask,&keep);
        assert_eq!(mask,keep);
        Ok(())
    }
}
