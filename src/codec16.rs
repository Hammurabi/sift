//! Exact sparse columns for immutable segments. Boundaries, checksums and
//! the ordinal universe belong to the outer container. IDs and integer
//! weights compete separately, then share a single final partial byte.
use anyhow::{ensure, Context, Result};

type Row = (u32, u32);
const LIMIT: u32 = 1_000_000;

#[derive(Default)]
struct Bits {
    data: Vec<u8>,
    n: usize,
}

impl Bits {
    fn bit(&mut self, one: bool) {
        if self.n % 8 == 0 { self.data.push(0); }
        self.data[self.n / 8] |= u8::from(one) << (7 - self.n % 8);
        self.n += 1;
    }
    fn put(&mut self, value: u32, width: u32) {
        for s in (0..width).rev() { self.bit(value >> s & 1 != 0); }
    }
    fn gamma(&mut self, x: u32) {
        let n = x.ilog2();
        self.put(0, n);
        self.put(x, n + 1);
    }
    fn bounded(&mut self, x: u32, range: u32) {
        let k = range.ilog2();
        let short = (2u32 << k) - range;
        if x < short { self.put(x, k); }
        else { self.put(x + short, k + 1); }
    }
    fn append(&mut self, src: &Self) {
        for i in 0..src.n {
            self.bit(src.data[i / 8] >> (7 - i % 8) & 1 != 0);
        }
    }
}

struct Read<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Read<'_> {
    fn bit(&mut self) -> Result<u32> {
        let b = self.data.get(self.pos / 8).context("truncated posting column")?;
        self.pos += 1;
        Ok(u32::from((*b >> (7 - (self.pos - 1) % 8)) & 1))
    }
    fn get(&mut self, width: u32) -> Result<u32> {
        let mut v = 0;
        for _ in 0..width { v = (v << 1) | self.bit()?; }
        Ok(v)
    }
    fn gamma(&mut self) -> Result<u32> {
        let mut n = 0;
        while self.bit()? == 0 {
            n += 1;
            ensure!(n < 32, "oversized gamma integer");
        }
        Ok((1u32 << n) | self.get(n)?)
    }
    fn bounded(&mut self, range: u32) -> Result<u32> {
        let k = range.ilog2();
        let short = (2u32 << k) - range;
        let x = self.get(k)?;
        Ok(if x < short { x } else { 2*x + self.bit()? - short })
    }
    fn finish(&mut self) -> Result<()> {
        while self.pos % 8 != 0 { ensure!(self.bit()? == 0, "nonzero column padding"); }
        ensure!(self.pos / 8 == self.data.len(), "trailing column data");
        Ok(())
    }
}

// Median decomposition over half-open ranges. Dense intervals need no bits.
fn medians(ids: &[u32], lo: u32, hi: u32, bits: &mut Bits) {
    if ids.is_empty() || hi - lo == ids.len() as u32 { return; }
    let i = ids.len()/2;
    let x = ids[i];
    bits.bounded(x - lo - i as u32, hi - lo - ids.len() as u32 + 1);
    medians(&ids[..i], lo, x, bits);
    medians(&ids[i+1..], x+1, hi, bits);
}

fn restore_medians(ids: &mut [u32], lo: u32, hi: u32, r: &mut Read<'_>) -> Result<()> {
    if ids.is_empty() { return Ok(()); }
    ensure!(hi >= lo && hi-lo >= ids.len() as u32, "inconsistent median range");
    if hi-lo == ids.len() as u32 {
        for (dst, x) in ids.iter_mut().zip(lo..hi) { *dst = x; }
        return Ok(());
    }
    let i = ids.len()/2;
    let x = lo + i as u32 + r.bounded(hi-lo-ids.len() as u32 + 1)?;
    ids[i] = x;
    restore_medians(&mut ids[..i], lo, x, r)?;
    restore_medians(&mut ids[i+1..], x+1, hi, r)
}

// Even the product immediately before division fits u128 in each band.
// E.g. 22000^10 / 9! < 2^128. Ranks need at most 127 bits.
fn small_set(m: u32, k: usize) -> bool {
    k <= 6 || (k <= 8 && m <= 100_000) || (k <= 10 && m <= 22_000)
}

fn choose(n: u32, k: usize) -> u128 {
    if k > n as usize { return 0; }
    let mut c = 1u128;
    for i in 0..k { c = c * (n as u128 - i as u128) / (i as u128 + 1); }
    c
}

fn rank_set(ids: &[u32], m: u32, bits: &mut Bits) {
    let count = choose(m, ids.len());
    let rank: u128 = ids.iter().enumerate().map(|(i, &id)| choose(id, i + 1)).sum();
    for shift in (0..128 - (count - 1).leading_zeros()).rev() {
        bits.bit(rank >> shift & 1 != 0);
    }
}

fn unrank_set(ids: &mut [u32], m: u32, r: &mut Read<'_>) -> Result<()> {
    ensure!(small_set(m, ids.len()), "combinatorial rank exceeds radix");
    let count = choose(m, ids.len());
    let mut rank = 0u128;
    for _ in 0..128 - (count - 1).leading_zeros() {
        rank = (rank << 1) | u128::from(r.bit()?);
    }
    ensure!(rank < count, "unused combinatorial rank");
    let mut hi = m;
    for k in (1..=ids.len()).rev() {
        let mut lo = k as u32 - 1;
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if choose(mid, k) <= rank { lo = mid; }
            else { hi = mid; }
        }
        ids[k-1] = lo;
        rank -= choose(lo, k);
        hi = lo;
    }
    ensure!(rank == 0, "invalid set rank");
    Ok(())
}

// Elias-Fano, no trailing unary zeros after the final high digit.
fn ef(ids: &[u32], m: u32, bits: &mut Bits) {
    let low = (m / ids.len() as u32).ilog2();
    for &d in ids { bits.put(d, low); }
    let mut high = 0;
    for &d in ids {
        while high < d >> low { high += 1; bits.bit(false); }
        bits.bit(true);
    }
}

fn restore_ef(ids: &mut [u32], m: u32, r: &mut Read<'_>) -> Result<()> {
    let low = (m / ids.len() as u32).ilog2();
    for v in ids.iter_mut() { *v = r.get(low)?; }
    let mut high = 0u32;
    for v in ids {
        while r.bit()? == 0 {
            high += 1;
            ensure!(high <= (m-1) >> low, "Elias-Fano upper overflow");
        }
        *v |= high << low;
    }
    Ok(())
}

fn runs(ids: &[u32], bits: &mut Bits) {
    let mut next = 0;
    for group in ids.chunk_by(|a, b| *b == *a+1) {
        bits.gamma(group[0] - next + 1);
        bits.gamma(group.len() as u32);
        next = group[0] + group.len() as u32;
    }
}

fn restore_runs(mut ids: &mut [u32], m: u32, r: &mut Read<'_>) -> Result<()> {
    let mut next = 0;
    while !ids.is_empty() {
        let gap = r.gamma()? - 1;
        let n = r.gamma()?;
        ensure!(gap < m-next && (next == 0 || gap != 0), "invalid run gap");
        let start = next + gap;
        ensure!(n as usize <= ids.len() && n <= m-start, "invalid run length");
        next = start+n;
        let (part, rest) = ids.split_at_mut(n as usize);
        for (x, v) in part.iter_mut().zip(start..next) { *x = v; }
        ids = rest;
    }
    Ok(())
}

fn complement(ids: &[u32], m: u32) -> Vec<u32> {
    let mut missing = Vec::with_capacity(m as usize - ids.len());
    let mut next = 0;
    for &x in ids {
        missing.extend(next..x);
        next = x+1;
    }
    missing.extend(next..m);
    missing
}

fn membership(rows: &[Row], m: u32) -> (u32, Bits) {
    let ids = rows.iter().map(|r| r.0).collect::<Vec<_>>();
    let mut best = Bits::default();
    medians(&ids, 0, m, &mut best);
    if best.n == 0 { return (0, best); }
    let mut tag = 0;
    // The frequency plane always follows positive IDs, regardless of which
    // side of the partition is stored in this ordinal plane.
    let sparse = if ids.len()*2 > m as usize { complement(&ids, m) } else { ids };
    let mut trial = Bits::default();
    for mode in 1..=3 {
        trial.data.clear();
        trial.n = 0;
        match mode {
            1 if small_set(m, sparse.len()) => rank_set(&sparse, m, &mut trial),
            1 => continue,
            2 => ef(&sparse, m, &mut trial),
            _ => runs(&sparse, &mut trial),
        }
        if trial.n < best.n {
            std::mem::swap(&mut best, &mut trial);
            tag = mode;
        }
    }
    (tag, best)
}

// Involutive permutation. Put common multiples of five near the origin while
// leaving the whole u32 domain representable, including URL-only weight two.
fn swap(w: u32) -> u32 {
    match w {
        5 => 1, 1 => 5, 10 => 3, 3 => 10, 25 => 4, 4 => 25,
        15 => 6, 6 => 15, 20 => 8, 8 => 20, 30 => 9, 9 => 30,
        35 => 11, 11 => 35, 40 => 12, 12 => 40, 45 => 13, 13 => 45,
        50 => 14, 14 => 50, _ => w,
    }
}

// Adaptive arithmetic competition on long columns. The length decisions of
// each gamma word use their own contexts. The first six suffix bits use a
// binary prefix tree shared across weights, pooled thereafter by depth.
// Counts start at one. With <= 1M rows each context total is <= 1,000,002.
const QUARTER: u64 = 1 << 30;
const HALF: u64 = QUARTER * 2;
const ALL: u64 = QUARTER * 4;

struct Interval {
    lo: u64,
    hi: u64,
    seen: [[u32; 2]; 128],
}

impl Interval {
    fn new() -> Self {
        Self { lo: 0, hi: ALL-1, seen: [[1,1];128] }
    }
    fn split(&self, cx: usize) -> u64 {
        let [a,b] = self.seen[cx];
        self.lo + (self.hi-self.lo+1)*u64::from(a) / u64::from(a+b)
    }
    fn narrow(&mut self, cx: usize, one: bool, split: u64) {
        self.seen[cx][usize::from(one)] += 1;
        if one { self.lo = split; } else { self.hi = split-1; }
    }
    fn shift(&mut self) -> Option<u64> {
        let base = if self.hi < HALF { 0 }
            else if self.lo >= HALF { HALF }
            else if self.lo >= QUARTER && self.hi < HALF+QUARTER { QUARTER }
            else { return None };
        self.lo = (self.lo-base)*2;
        self.hi = (self.hi-base)*2 + 1;
        Some(base)
    }
}

fn suffix_context(prefix: u32, depth: u32) -> usize {
    if depth < 6 { 32 + prefix as usize }
    else { 96 + depth as usize }
}

fn arithmetic(rows: &[Row], bits: &mut Bits) {
    let mut interval = Interval::new();
    let mut pending = 0;
    for &(_,weight) in rows {
        let w = swap(weight);
        let len = w.ilog2();
        let mut emit = |cx: usize, one: bool| {
            let split = interval.split(cx);
            interval.narrow(cx, one, split);
            while let Some(base) = interval.shift() {
                if base == QUARTER { pending += 1; }
                else {
                    bits.bit(base == HALF);
                    for _ in 0..pending { bits.bit(base != HALF); }
                    pending = 0;
                }
            }
        };
        for i in 0..len { emit(i as usize, false); }
        emit(len as usize, true);
        let mut prefix = 1;
        for i in 0..len {
            let next = w >> (len-1-i) & 1;
            emit(suffix_context(prefix, i), next != 0);
            prefix = 2*prefix + next;
        }
    }
    // Send the low endpoint exactly. The decoder's 32-bit lookahead will
    // finish at this endpoint without reading beyond the encoded stream.
    let first = interval.lo >= HALF;
    bits.bit(first);
    for _ in 0..pending { bits.bit(!first); }
    bits.put(interval.lo as u32, 31);
}

fn restore_arithmetic(rows: &mut [Row], r: &mut Read<'_>) -> Result<()> {
    let mut interval = Interval::new();
    let mut code = u64::from(r.get(32)?);
    let mut read = |cx: usize| -> Result<u32> {
        let split = interval.split(cx);
        let one = code >= split;
        interval.narrow(cx, one, split);
        while let Some(base) = interval.shift() {
            code = 2*(code-base) + u64::from(r.bit()?);
        }
        Ok(u32::from(one))
    };
    for row in rows {
        let mut len = 0;
        while read(len as usize)? == 0 {
            len += 1;
            ensure!(len < 32, "oversized arithmetic frequency");
        }
        let mut w = 1;
        for i in 0..len { w = 2*w + read(suffix_context(w, i))?; }
        row.1 = swap(w);
    }
    ensure!(code == interval.lo, "incorrect arithmetic endpoint");
    Ok(())
}

fn frequencies(rows: &[Row]) -> (u32, Bits) {
    let mut best = Bits::default();
    if rows.iter().all(|r| r.1 == rows[0].1) {
        best.gamma(swap(rows[0].1));
        return (0, best);
    }
    for &(_,w) in rows { best.gamma(swap(w)); }
    let mut tag = 1;
    let mut trial = Bits::default();
    let mut start = 0;
    for (i,&(_,w)) in rows.iter().enumerate() {
        if w == 5 { continue; }
        trial.gamma((i-start+1) as u32);
        trial.gamma(swap(w)-1);
        start = i+1;
    }
    if start < rows.len() { trial.gamma((rows.len()-start+1) as u32); }
    if trial.n < best.n {
        std::mem::swap(&mut best, &mut trial);
        tag = 2;
    }
    if rows.len() >= 32 && best.n > 32 {
        trial.data.clear();
        trial.n = 0;
        arithmetic(rows, &mut trial);
        if trial.n < best.n { return (3, trial); }
    }
    (tag, best)
}

pub(crate) fn encode(rows: &[(u32,u32)], universe: u32) -> Result<Vec<u8>> {
    ensure!(universe <= LIMIT && rows.len() <= universe as usize, "invalid column size");
    ensure!(rows.windows(2).all(|p| p[0].0 < p[1].0) &&
            rows.iter().all(|&(d,w)| d < universe && w > 0), "invalid weighted posting");
    if rows.is_empty() { return Ok(vec![0]); }
    let (a, ids) = membership(rows, universe);
    let (b, weights) = frequencies(rows);
    let mut out = Bits::default();
    out.bit(true);
    out.gamma(rows.len() as u32);
    out.put(a, 2);
    out.put(b, 2);
    out.append(&ids);
    out.append(&weights);
    Ok(out.data)
}

pub(crate) fn decode(bytes: &[u8], universe: u32) -> Result<Vec<(u32,u32)>> {
    ensure!(universe <= LIMIT, "oversized ordinal universe");
    if bytes == [0] { return Ok(Vec::new()); }
    let mut r = Read { data: bytes, pos: 0 };
    ensure!(r.bit()? == 1, "invalid column prefix");
    let n = r.gamma()?;
    ensure!(n <= universe, "impossible column frequency");
    let a = r.get(2)?;
    let b = r.get(2)?;
    let inverted = a != 0 && n > universe / 2;
    let stored = if inverted { universe-n } else { n };
    ensure!(a == 0 || stored != 0, "empty inverted ordinal plane");
    let mut ids = vec![0; stored as usize];
    match a {
        0 => restore_medians(&mut ids, 0, universe, &mut r)?,
        1 => unrank_set(&mut ids, universe, &mut r)?,
        2 => restore_ef(&mut ids, universe, &mut r)?,
        _ => restore_runs(&mut ids, universe, &mut r)?,
    }
    ensure!(ids.windows(2).all(|p| p[0] < p[1]) &&
            ids.last().is_some_and(|&x| x < universe), "invalid posting order");
    if inverted { ids = complement(&ids, universe); }
    let mut rows: Vec<Row> = ids.into_iter().map(|d| (d,5)).collect();
    match b {
        0 => {
            let w = swap(r.gamma()?);
            for row in &mut rows { row.1 = w; }
        }
        1 => for row in &mut rows { row.1 = swap(r.gamma()?); },
        2 => {
            let mut i = 0;
            while i < n {
                let gap = r.gamma()? - 1;
                ensure!(gap <= n-i, "invalid sparse weight index");
                i += gap;
                if i < n {
                    let x = r.gamma()?.checked_add(1).context("oversized sparse weight")?;
                    rows[i as usize].1 = swap(x);
                    i += 1;
                }
            }
        }
        _ => {
            ensure!(n >= 32, "short arithmetic column");
            restore_arithmetic(&mut rows, &mut r)?;
        }
    }
    r.finish()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next(state: &mut u64) -> u32 {
        *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (*state >> 32) as u32
    }

    fn check(rows: &[Row], m: u32) -> Result<()> {
        let data = encode(rows, m)?;
        assert_eq!(decode(&data, m)?, rows);
        assert!(decode(&data[..data.len()-1], m).is_err());
        let mut trailing = data;
        trailing.push(0);
        assert!(decode(&trailing, m).is_err());
        Ok(())
    }

    #[test]
    fn all_small_subsets_and_individual_membership_modes() -> Result<()> {
        for m in 0..=12u32 {
            for mask in 0..1u32 << m {
                let ids = (0..m).filter(|&x| mask & (1u32 << x) != 0).collect::<Vec<_>>();
                let rows = ids.iter().map(|&x| (x, [5,2,7,10,25,u32::MAX][x as usize % 6]))
                    .collect::<Vec<_>>();
                check(&rows, m)?;
                if ids.is_empty() { continue; }
                assert_eq!(complement(&complement(&ids,m),m), ids);
                for mode in 0..4 {
                    let mut bits = Bits::default();
                    match mode {
                        0 => medians(&ids, 0, m, &mut bits),
                        1 if small_set(m,ids.len()) => rank_set(&ids, m, &mut bits),
                        1 => continue,
                        2 => ef(&ids, m, &mut bits),
                        _ => runs(&ids, &mut bits),
                    }
                    let mut r = Read { data: &bits.data, pos: 0 };
                    let mut got = vec![0; ids.len()];
                    match mode {
                        0 => restore_medians(&mut got, 0, m, &mut r)?,
                        1 => unrank_set(&mut got, m, &mut r)?,
                        2 => restore_ef(&mut got, m, &mut r)?,
                        _ => restore_runs(&mut got, m, &mut r)?,
                    }
                    assert_eq!(ids, got);
                    assert_eq!(bits.n, r.pos);
                    r.finish()?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn dense_sparse_runs_and_wide_weights() -> Result<()> {
        let mut seed = 1616;
        for (m,k) in [(LIMIT,6u32),(100_000,8),(22_000,10)] {
            let ids = (m-k..m).collect::<Vec<_>>();
            let mut bits = Bits::default();
            rank_set(&ids, m, &mut bits);
            let mut got = vec![0; ids.len()];
            unrank_set(&mut got,m,&mut Read { data: &bits.data, pos: 0 })?;
            assert_eq!(ids,got);
        }
        for n in [1, 2, 31, 32, 127, 128, 4096, 20_955] {
            for mode in 0..6 {
                let mut rows = Vec::new();
                for d in 0..n {
                    let q = next(&mut seed);
                    let weight = match mode {
                        0 => 5,
                        1 if q % 97 == 0 => 25,
                        1 => 5,
                        2 if q % 3 == 0 => continue,
                        2 => u32::MAX,
                        3 if d % 130 >= 63 => continue,
                        3 => 2 + q % 7,
                        4 if q % 8 == 0 => continue,
                        4 => (q % 40 + 1) * 5,
                        _ => q.max(1),
                    };
                    rows.push((d,weight));
                }
                check(&rows,n)?;
                if rows.len() >= 32 {
                    let mut bits = Bits::default();
                    arithmetic(&rows, &mut bits);
                    let mut reader = Read { data: &bits.data, pos: 0 };
                    let mut got = vec![(0,0);rows.len()];
                    restore_arithmetic(&mut got, &mut reader)?;
                    assert_eq!(bits.n, reader.pos);
                    assert!(got.iter().zip(&rows).all(|(a,b)|a.1==b.1));
                }
            }
        }
        let rows = (0..128).map(|d|(d*7800,if d==65 {1} else {5})).collect::<Vec<_>>();
        assert_eq!(frequencies(&rows).0, 2);
        check(&rows,LIMIT)
    }

    #[test]
    fn malformed_columns() {
        assert!(encode(&[], LIMIT+1).is_err());
        assert!(encode(&[(0,0)], 2).is_err());
        assert!(encode(&[(0,1),(0,1)], 3).is_err());
        assert!(encode(&[(1,1),(0,1)], 2).is_err());
        assert!(encode(&[(2,5)], 2).is_err());
        assert!(decode(&[0], LIMIT+1).is_err());
        assert!(decode(&[0xc3], 1).is_err()); // nonzero padding
        assert!(decode(&[0x80,0,0,0,0,1], LIMIT).is_err());
        assert!(decode(&[], LIMIT).is_err());
        let mut r = Read { data: &[0xff], pos: 0 };
        assert!(unrank_set(&mut [0],3,&mut r).is_err());
        let mut seed = 42;
        for i in 0..4096 {
            let m = next(&mut seed) % 512;
            let bytes = (0..i%64).map(|_| next(&mut seed) as u8).collect::<Vec<_>>();
            if let Ok(rows) = decode(&bytes,m) {
                assert!(rows.windows(2).all(|p| p[0].0 < p[1].0));
                assert!(rows.iter().all(|&(d,w)|d<m && w>0));
                assert_eq!(decode(&encode(&rows,m).unwrap(),m).unwrap(), rows);
            }
        }
    }
}
