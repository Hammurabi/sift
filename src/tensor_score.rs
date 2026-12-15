//! Immutable additive OR scores. A checksummed directory holds the champions,
//! exact tail membership and per-block maxima. Tail scores are separately
//! checksummed and accessed only for refinement. Skips measure decoded scores,
//! not bytes read from a store that supplies entire term blobs.
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, BTreeSet};

const BLOCK: usize = 64;
const MAGIC: &[u8; 4] = b"TSC1";
type Hit = (u32, f64);

#[derive(Debug)]
pub(crate) struct Outcome {
    pub(crate) hits: Vec<(u32, f64)>,
    /// Strict membership proof before refinement. Does not certify order.
    pub(crate) certified: bool,
    /// Number of cold scores decoded, including neighbors in the same block.
    pub(crate) restored: usize,
}

fn order(a: &Hit, b: &Hit) -> std::cmp::Ordering {
    b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0))
}

fn take<'a>(src: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    ensure!(len <= src.len(), "truncated score stream");
    let (bytes, rest) = src.split_at(len);
    *src = rest;
    Ok(bytes)
}

fn word(src: &mut &[u8]) -> Result<usize> {
    Ok(u32::from_le_bytes(take(src, 4)?.try_into()?) as usize)
}

fn digest(data: &[u8]) -> [u8; 8] {
    let mut tag = [0; 8];
    tag.copy_from_slice(&blake3::hash(data).as_bytes()[..8]);
    tag
}

// Each group is one partial permutation in [0, n!/(n-m)!). Start a new
// rank before the exact radix product would overflow a machine u128.
fn group(n: usize, left: usize) -> (usize, u128, usize) {
    let mut ways = 1u128;
    let mut count = 0;
    while count < left.min(16) {
        let Some(next) = ways.checked_mul((n - count) as u128) else { break };
        ways = next;
        count += 1;
    }
    let bytes = (128 - (ways - 1).leading_zeros()).div_ceil(8) as usize;
    (count, ways, bytes)
}

pub(crate) fn pack_ids(n: usize, mut hits: &[Hit], out: &mut Vec<u8>) {
    while !hits.is_empty() {
        let (count, _, bytes) = group(n, hits.len());
        let mut rank = 0u128;
        for (i, &(doc, _)) in hits[..count].iter().enumerate() {
            let smaller = hits[..i].iter().filter(|h| h.0 < doc).count();
            rank = rank * (n - i) as u128 + (doc as usize - smaller) as u128;
        }
        out.extend_from_slice(&rank.to_le_bytes()[..bytes]);
        hits = &hits[count..];
    }
}

pub(crate) fn unpack_ids(n: usize, mut left: usize, src: &mut &[u8]) -> Result<Vec<u32>> {
    let mut ids = Vec::new();
    while left != 0 {
        let (count, ways, bytes) = group(n, left);
        let mut buf = [0; 16];
        buf[..bytes].copy_from_slice(take(src, bytes)?);
        let mut rank = u128::from_le_bytes(buf);
        ensure!(rank < ways, "invalid champion rank");
        let mut digits = [0u32; 16];
        for i in (0..count).rev() {
            let radix = (n - i) as u128;
            digits[i] = (rank % radix) as u32;
            rank /= radix;
        }
        let mut used = [0u32; 16];
        for (i, mut doc) in digits[..count].iter().copied().enumerate() {
            for &slot in &used[..i] {
                if slot > doc { break; }
                doc += 1;
            }
            used[i] = doc;
            used[..=i].sort_unstable();
            ids.push(doc);
        }
        left -= count;
    }
    Ok(ids)
}

fn put(mut x: u64, out: &mut Vec<u8>) {
    while x >= 128 {
        out.push((x as u8) | 128);
        x >>= 7;
    }
    out.push(x as u8);
}

fn get(src: &mut &[u8]) -> Result<u64> {
    // Both positive f64 bit patterns and their XOR fit in 63 bits.
    let mut x = 0;
    for shift in (0..63).step_by(7) {
        let byte = take(src, 1)?[0];
        x |= u64::from(byte & 127) << shift;
        if byte < 128 {
            ensure!(shift == 0 || byte != 0, "noncanonical score integer");
            return Ok(x);
        }
    }
    anyhow::bail!("oversized score integer")
}

fn score(bits: u64) -> Result<f64> {
    let x = f64::from_bits(bits);
    ensure!(x.is_finite() && x > 0.0, "invalid term contribution");
    Ok(x)
}

// XOR each IEEE 754 value against its predecessor. Repeated scores take a
// single byte, and no score undergoes quantization. Restart at each block.
fn put_scores(hits: &[Hit], out: &mut Vec<u8>) {
    let mut prev = 0;
    for &(_, value) in hits {
        put(value.to_bits() ^ prev, out);
        prev = value.to_bits();
    }
}

pub(crate) fn encode(n: usize, scores: &[(u32, f64)], keep: usize) -> Result<Vec<u8>> {
    ensure!(n <= u32::MAX as usize && scores.len() <= n, "invalid score universe");
    let mut ids = BTreeSet::new();
    for &(doc, value) in scores {
        ensure!((doc as usize) < n && ids.insert(doc), "invalid or repeated score ID");
        score(value.to_bits())?;
    }
    let mut sorted = scores.to_vec();
    sorted.sort_unstable_by(order);
    let (hot, cold) = sorted.split_at_mut(keep.min(scores.len()));
    let mut dir = Vec::new();
    for value in [n, scores.len(), hot.len()] {
        dir.extend_from_slice(&(value as u32).to_le_bytes());
    }
    pack_ids(n, hot, &mut dir);
    put_scores(hot, &mut dir);
    cold.sort_unstable_by_key(|h| h.0);
    let mut payload = Vec::new();
    let mut base = 0;
    for block in cold.chunks(BLOCK) {
        let mut cap = 0.0f64;
        for &(doc, value) in block {
            put(u64::from(doc - base), &mut dir);
            base = doc + 1;
            cap = cap.max(value);
        }
        let start = payload.len();
        put_scores(block, &mut payload);
        let data = &payload[start..];
        dir.extend_from_slice(&cap.to_le_bytes());
        dir.extend_from_slice(&(data.len() as u16).to_le_bytes());
        dir.extend_from_slice(&digest(data));
    }
    let mut blob = MAGIC.to_vec();
    blob.extend_from_slice(&u32::try_from(dir.len())?.to_le_bytes());
    blob.extend_from_slice(&dir);
    blob.extend_from_slice(&digest(&dir));
    blob.extend_from_slice(&payload);
    Ok(blob)
}

struct Block<'a> {
    docs: Vec<u32>,
    cap: f64,
    tag: [u8; 8],
    data: &'a [u8],
}

struct Term<'a> {
    hot: Vec<Hit>,
    blocks: Vec<Block<'a>>,
}

fn open(n: usize, mut blob: &[u8]) -> Result<Term<'_>> {
    ensure!(take(&mut blob, 4)? == MAGIC, "unknown score format");
    let size = word(&mut blob)?;
    let mut dir = take(&mut blob, size)?;
    ensure!(take(&mut blob, 8)? == digest(dir), "damaged score directory");
    ensure!(word(&mut dir)? == n, "score universe mismatch");
    let df = word(&mut dir)?;
    let keep = word(&mut dir)?;
    ensure!(keep <= df && df <= n && df <= dir.len(), "invalid score counts");
    let mut hot = Vec::new();
    let mut seen = BTreeSet::new();
    let mut bits = 0;
    for doc in unpack_ids(n, keep, &mut dir)? {
        ensure!(seen.insert(doc), "duplicate champion");
        bits ^= get(&mut dir)?;
        let hit = (doc, score(bits)?);
        if let Some(last) = hot.last() {
            ensure!(order(last, &hit).is_lt(), "unordered champions");
        }
        hot.push(hit);
    }
    let mut blocks = Vec::new();
    let mut base = 0u64;
    for i in (keep..df).step_by(BLOCK) {
        let count = BLOCK.min(df - i);
        let mut docs = Vec::with_capacity(count);
        for _ in 0..count {
            let doc = base + get(&mut dir)?;
            ensure!(doc < n as u64 && !seen.contains(&(doc as u32)), "invalid tail ID");
            docs.push(doc as u32);
            base = doc + 1;
        }
        let cap = score(u64::from_le_bytes(take(&mut dir, 8)?.try_into()?))?;
        if let Some(last) = hot.last() {
            ensure!(cap <= last.1, "invalid tail maximum");
        }
        let len = u16::from_le_bytes(take(&mut dir, 2)?.try_into()?) as usize;
        ensure!((count..=9 * count).contains(&len), "invalid score block length");
        let tag = take(&mut dir, 8)?.try_into()?;
        blocks.push(Block { docs, cap, tag, data: take(&mut blob, len)? });
    }
    ensure!(dir.is_empty() && blob.is_empty(), "trailing score bytes");
    Ok(Term { hot, blocks })
}

fn top(scores: impl Iterator<Item = Hit>, k: usize) -> Vec<Hit> {
    let mut hits: Vec<_> = scores.collect();
    if k < hits.len() {
        hits.select_nth_unstable_by(k, order);
        hits.truncate(k);
    }
    hits.sort_unstable_by(order);
    hits
}

fn add(value: &mut f64, contribution: f64) -> Result<()> {
    *value += contribution;
    ensure!(value.is_finite(), "query score overflow");
    Ok(())
}

pub(crate) fn search(n: usize, terms: &[&[u8]], k: usize, exact: bool) -> Result<Outcome> {
    run(n, terms, k, exact, None)
}

/// Simulate unsigned, per-term linear quantization of the hot scores only.
/// A hit rounded to zero remains eligible. The on-disk stream is unchanged.
pub(crate) fn search_quantized(n: usize, terms: &[&[u8]], k: usize, bits: u8) -> Result<Outcome> {
    ensure!(matches!(bits, 2 | 4 | 6 | 8 | 12 | 16), "unsupported score precision");
    run(n, terms, k, false, Some(f64::from((1u32 << bits) - 1)))
}

fn run(n: usize, terms: &[&[u8]], k: usize, exact: bool, levels: Option<f64>) -> Result<Outcome> {
    let lists = terms.iter().map(|&data| open(n, data)).collect::<Result<Vec<_>>>()?;
    let mut bounds = BTreeMap::<u32, (f64, f64)>::new();
    let mut hot_ids = BTreeSet::new();
    let mut changed = false;
    // In the same term order as exhaustive summation, nonnegative IEEE
    // addition is monotone. Exact membership gives zero outside each list.
    for list in &lists {
        let peak = list.hot.first().map_or(1.0, |h| h.1);
        for &(doc, value) in &list.hot {
            let rounded = levels.map_or(value, |m| (value / peak * m).round() / m * peak);
            changed |= rounded != value;
            hot_ids.insert(doc);
            let (lo, hi) = bounds.entry(doc).or_default();
            add(lo, rounded)?;
            *hi += value;
        }
        for block in &list.blocks {
            for &doc in &block.docs {
                bounds.entry(doc).or_default().1 += block.cap;
            }
        }
    }
    let hits = top(hot_ids.into_iter().map(|d| (d, bounds[&d].0)), k);
    let winners = hits.iter().map(|h| h.0).collect::<BTreeSet<_>>();
    let full = lists.iter().all(|list| list.blocks.is_empty());
    let cutoff = if hits.len() == k { hits.last().map_or(0.0, |h| h.1) } else { 0.0 };
    let proof = full || (hits.len() == k &&
        bounds.iter().all(|(doc, &(_, hi))| winners.contains(doc) || hi < cutoff));
    let certified = k == 0 || (!changed && proof);
    let mut out = Outcome { hits, certified, restored: 0 };
    if !exact || full || k == 0 { return Ok(out); }

    // On a proof only winners need rescoring. Otherwise refine every possible
    // challenger, including equal scores, in the original query term order.
    let mut scores = BTreeMap::<u32, f64>::new();
    for (&doc, &(_, hi)) in &bounds {
        let refine = if certified { winners.contains(&doc) } else { hi >= cutoff };
        if refine {
            scores.insert(doc, 0.0);
        }
    }
    for list in lists {
        for (doc, value) in list.hot {
            if let Some(total) = scores.get_mut(&doc) { add(total, value)?; }
        }
        for block in list.blocks {
            if !block.docs.iter().any(|d| scores.contains_key(d)) { continue; }
            ensure!(digest(block.data) == block.tag, "damaged score payload");
            out.restored = out.restored.checked_add(block.docs.len()).context("count overflow")?;
            let mut data = block.data;
            let mut bits = 0;
            let mut max = 0.0f64;
            for doc in block.docs {
                bits ^= get(&mut data)?;
                let value = score(bits)?;
                max = max.max(value);
                if let Some(total) = scores.get_mut(&doc) { add(total, value)?; }
            }
            ensure!(data.is_empty() && max == block.cap, "invalid score block");
        }
    }
    out.hits = top(scores.into_iter(), k);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permutation_groups_and_small_universes() -> Result<()> {
        for n in [1, 2, 4, 17, 240, 65_536, u32::MAX as usize] {
            let ids: Vec<_> = (0..n.min(65)).map(|i| (n - 1 - i) as u32).collect();
            let hits: Vec<_> = ids.iter().map(|&d| (d, 1.0)).collect();
            let mut buf = vec![];
            pack_ids(n, &hits, &mut buf);
            let mut src = buf.as_slice();
            assert_eq!(unpack_ids(n, ids.len(), &mut src)?, ids);
            assert!(src.is_empty());
        }
        assert_eq!(group(240, 16).2, 16);
        assert!(unpack_ids(3, 1, &mut &[3u8][..]).is_err());
        Ok(())
    }

    #[test]
    fn proof_does_not_imply_order() -> Result<()> {
        let a = encode(3, &[(0, 10.0), (1, 9.0)], 2)?;
        let b = encode(3, &[(1, 2.0), (2, 4.0)], 1)?;
        let hot = search(3, &[&a, &b], 2, false)?;
        assert!(hot.certified);
        assert_eq!(hot.restored, 0);
        assert_eq!(hot.hits, [(0, 10.0), (1, 9.0)]);
        let exact = search(3, &[&a, &b], 2, true)?;
        assert!(exact.certified);
        assert_eq!(exact.restored, 1);
        assert_eq!(exact.hits, [(1, 11.0), (0, 10.0)]);
        Ok(())
    }

    #[test]
    fn cold_only_winner_ties_and_block_skips() -> Result<()> {
        let a = encode(3, &[(0, 5.0), (1, 4.0)], 1)?;
        let b = encode(3, &[(1, 3.0), (2, 6.0)], 1)?;
        let result = search(3, &[&a, &b], 1, true)?;
        assert!(!result.certified);
        assert_eq!(result.hits, [(1, 7.0)]);
        let tied = encode(3, &[(2, 1.0), (0, 1.0)], 1)?;
        let result = search(3, &[&tied], 1, true)?;
        assert!(!result.certified);
        assert_eq!(result.hits, [(0, 1.0)]);
        let mut scores = vec![(0, 100.0)];
        scores.extend((1..=128).map(|i| (i, if i <= 64 { 90.0 } else { 80.0 })));
        let x = encode(129, &scores, 1)?;
        let y = encode(129, &[(1, 11.0)], 1)?;
        let single = search(129, &[&x], 1, true)?;
        assert!(single.certified);
        assert_eq!(single.restored, 0);
        let both = search(129, &[&x, &y], 1, true)?;
        assert_eq!(both.restored, BLOCK);
        assert_eq!(both.hits, [(1, 101.0)]);
        Ok(())
    }

    #[test]
    fn quantization_preserves_membership_of_zero_weight_hits() -> Result<()> {
        let a = encode(4, &[(0, 3.0), (1, 0.5), (2, 0.01), (3, 0.2)], 3)?;
        let result = search_quantized(4, &[&a], 5, 2)?;
        assert_eq!(result.hits, [(0, 3.0), (1, 1.0), (3, 0.0)]);
        assert_eq!(result.restored, 0);
        assert!(!result.certified);
        for bits in [2, 4, 6, 8, 12, 16] {
            assert_eq!(search_quantized(4, &[&a], 5, bits)?.hits.len(), 3);
        }
        assert!(search_quantized(4, &[&a], 1, 0).is_err());
        Ok(())
    }

    #[test]
    fn matches_exhaustive_in_original_order() -> Result<()> {
        assert!(search(0, &[], 10, true)?.hits.is_empty());
        let empty = encode(0, &[], 0)?;
        assert!(search(0, &[&empty], 10, true)?.certified);
        let n = 181;
        let mut state = 17u32;
        let mut next = || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            state
        };
        let mut inputs = Vec::new();
        let mut totals = BTreeMap::<u32, f64>::new();
        for _ in 0..7 {
            let mut rows = vec![];
            for doc in 0..n as u32 {
                if next() % 5 == 0 { continue; }
                let value = f64::from(next() % 1024 + 1) / 37.0;
                rows.push((doc, value));
                *totals.entry(doc).or_default() += value;
            }
            inputs.push(rows);
        }
        let mut reference: Vec<_> = totals.into_iter().collect();
        reference.sort_unstable_by(order);
        for keep in [0, 1, 8, 16, 29, 64, 128, n] {
            let blobs = inputs.iter().map(|rows| encode(n, rows, keep)).collect::<Result<Vec<_>>>()?;
            let terms: Vec<_> = blobs.iter().map(Vec::as_slice).collect();
            for k in [0, 1, 10, 64, n + 5] {
                let hot = search(n, &terms, k, false)?;
                let exact = search(n, &terms, k, true)?;
                let expected = &reference[..k.min(reference.len())];
                assert_eq!(exact.hits.as_slice(), expected);
                assert_eq!(hot.certified, exact.certified);
                assert_eq!(hot.restored, 0);
                if hot.certified {
                    let ids = |h: &[Hit]| h.iter().map(|x| x.0).collect::<BTreeSet<_>>();
                    assert_eq!(ids(&hot.hits), ids(expected));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_streams_and_inputs() -> Result<()> {
        for value in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(encode(1, &[(0, value)], 1).is_err());
        }
        assert!(encode(2, &[(1, 1.0), (1, 2.0)], 1).is_err());
        assert!(encode(2, &[(2, 1.0)], 1).is_err());
        let blob = encode(3, &[(1, 1.0), (2, 2.0)], 1)?;
        assert!(search(4, &[&blob], 3, true).is_err());
        for len in 0..blob.len() {
            assert!(search(3, &[&blob[..len]], 3, true).is_err());
        }
        for i in 0..blob.len() {
            let mut corrupt = blob.clone();
            corrupt[i] ^= 1;
            assert!(search(3, &[&corrupt], 3, true).is_err());
        }
        Ok(())
    }
}
