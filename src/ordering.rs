//! Reorder only the interior posting ordinals of an immutable segment.
//! No external IDs change. The two endpoint ordinals retain the bounds
//! used by the deletion triggers, byte accounting and range filters.

use super::{Builder, Corpus, Tape};
use crate::{lexicon, packed::Map, posting};
use anyhow::{ensure, Result};

// The document × left word × right word incidence tensor is sparse. Take
// the four smallest distinct pair hashes per document without materializing
// its vocabulary-sized axes. Under a random permutation the probability
// of equal minima is the Jaccard similarity of the two sets of pairs.
// Here the permutation is deterministic. A collision can only suggest
// a bad order, never drop or combine any positions.
type Sketch = [u64; 4];

fn sketch(row: &[u32]) -> Sketch {
    let mut keys = [u64::MAX; 4];
    for pair in row.windows(2) {
        if pair[1] == 0 { break; } // title and URL padding
        let mut h = (u64::from(pair[0]) << 32) | u64::from(pair[1]);
        h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
        if h >= keys[3] || keys.contains(&h) { continue; }
        let mut i = 3;
        while i > 0 && h < keys[i - 1] {
            keys[i] = keys[i - 1];
            i -= 1;
        }
        keys[i] = h;
    }
    keys
}

fn affinity(order: &[usize], keys: &[Sketch]) -> usize {
    order.windows(2).map(|p| {
        let (a, b) = (&keys[p[0]], &keys[p[1]]);
        a.iter().filter(|&&key| key != u64::MAX && b.contains(&key)).count()
    }).sum()
}

fn propose(corpus: &Corpus) -> Option<Vec<usize>> {
    let n = corpus.base.len() - 1;
    if n < 128 { return None; }
    let keys: Vec<_> = corpus.base.windows(2)
        .map(|pair| sketch(&corpus.tokens[pair[0]..pair[1]])).collect();
    let mut order: Vec<_> = (0..n).collect();
    let previous = affinity(&order, &keys);
    order[1..n-1].sort_unstable_by_key(|&d| (keys[d], d));
    // Avoid a second encode for weak signals or already grouped input.
    (affinity(&order, &keys) > previous + n / 2).then_some(order)
}

// A block of 16 adjacent posting ordinals proxies a local storage read.
// The measured compressed posting pages, not this proxy, decide publication.
// Corpus uses 1-based term IDs and pads title/URL slots with zero.
fn geometry_order(corpus: &Corpus) -> Option<Vec<usize>> {
    let n = corpus.base.len() - 1;
    if n < 128 { return None; }
    let order = crate::geometry::propose(n, n * 8, 16, |d| {
        let row = &corpus.tokens[corpus.base[d]..corpus.base[d+1]];
        &row[..row.iter().position(|&id| id == 0).unwrap_or(row.len())]
    });
    (!order.iter().copied().eq(0..n)).then_some(order)
}

fn wins(bytes: usize, best: usize, source: usize) -> bool {
    bytes < best && bytes.saturating_add((source / 128).max(256)) < source
}

impl Builder<'_> {
    pub(super) fn choose_order(
        &mut self,
        corpus: &Corpus,
        tape: &Tape,
        map: &Map,
        original: Vec<u8>,
        buffered: bool,
    ) -> Result<Vec<u8>> {
        // Keep the original MinHash trial as a control even when geometry
        // is enabled. Run the two encoders serially, never holding three
        // page streams. Skip the optional graph on low-memory writers.
        let fits = tape.0.len() <= self.staging_limit / 2;
        let sketch = if fits { propose(corpus) } else { None };
        let geometry = if fits && self.staging_limit >= 8 * 1024 * 1024
            && std::env::var("SIFT_GEOMETRY").as_deref() == Ok("1")
        {
            geometry_order(corpus).filter(|order| Some(order) != sketch.as_ref())
        } else {
            None
        };
        let has_trial = sketch.is_some() || geometry.is_some();
        if !buffered {
            if has_trial { self.index.buffer(); }
            tape.visit(|_, term, df, bytes| self.index.push(term, df, bytes))?;
        }
        if !has_trial { return Ok(original); }
        let baseline = self.index.footprint()? + original.len();
        let mut stored = original;
        let mut best = baseline;
        for order in [sketch, geometry].into_iter().flatten() {
            let (candidate, lengths) = map.permuted(&order)?;
            let mut inverse = vec![0u32; order.len()];
            for (new, &old) in order.iter().enumerate() { inverse[old] = new as u32; }

            let mut trial = lexicon::Builder::new(self.db, self.seg)?;
            trial.buffer();
            let mut seen = 0usize;
            tape.visit(|_, term, df, bytes| {
                if seen > self.staging_limit { return Ok(()); }
                let mut rows = posting::decode(bytes, order.len())?;
                ensure!(rows.len() == df as usize, "invalid staged posting count");
                for post in &mut rows { post.doc = inverse[post.doc as usize]; }
                if !rows.is_sorted_by_key(|p| p.doc) { rows.sort_unstable_by_key(|p| p.doc); }
                let reordered = posting::encode_ordered(&rows, &lengths)?;
                seen += term.len() + reordered.len() + 12;
                trial.push(term, df, &reordered)
            })?;
            if seen > self.staging_limit { continue; }
            // The complete compressed map, term pages, offsets, checksums
            // and estimated cell overhead all count. Margin is always
            // relative to source, even if MinHash already won.
            let bytes = trial.footprint()? + candidate.len();
            if wins(bytes, best, baseline) {
                best = bytes;
                self.index = trial;
                stored = candidate;
            }
        }
        Ok(stored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometry_keeps_range_endpoints_and_ignores_padding() {
        let mut corpus = Corpus::new(&[8; 192]);
        for (i, row) in corpus.tokens.chunks_exact_mut(8).enumerate() {
            row[0] = 1 + (i % 24) as u32;
        }
        let order = geometry_order(&corpus).unwrap();
        assert_eq!((order[0], order[191]), (0, 191));
        for row in corpus.tokens.chunks_exact_mut(8) { row[2..].fill(42); }
        assert_eq!(geometry_order(&corpus), Some(order));
        corpus.tokens.fill(0);
        assert!(geometry_order(&corpus).is_none());
    }

    #[test]
    fn geometry_must_beat_both_source_margin_and_best_competitor() {
        assert!(!wins(10_000 - 256, 10_000, 10_000));
        assert!(!wins(100_000 - 780, 100_000, 100_000));
        assert!(!wins(88_000, 87_999, 100_000));
        assert!(wins(87_999, 88_000, 100_000));
    }

    #[test]
    fn interleaved_topics_gain_adjacency_and_keep_boundaries() {
        let mut corpus = Corpus::new(&[12; 512]);
        for (i, row) in corpus.tokens.chunks_exact_mut(12).enumerate() {
            for (p, key) in row.iter_mut().enumerate() {
                *key = 1 + (i % 16 * 12 + p) as u32;
            }
        }
        let mut order = propose(&corpus).unwrap();
        assert_eq!((order[0], order[511]), (0, 511));
        assert!(order.windows(2).filter(|p| p[0] % 16 == p[1] % 16).count() > 490);
        order.sort_unstable();
        assert!(order.iter().copied().eq(0..512));
        corpus.tokens.fill(7);
        assert!(propose(&corpus).is_none());
    }
}
