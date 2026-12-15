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

impl Builder<'_> {
    pub(super) fn choose_order(
        &mut self,
        corpus: &Corpus,
        tape: &Tape,
        map: &Map,
        original: Vec<u8>,
        buffered: bool,
    ) -> Result<Vec<u8>> {
        // Bound trials by the RAM allocation. Leave headroom for the two
        // encoded dictionaries and for rebuilding one term at a time.
        let order = if tape.0.len() <= self.staging_limit / 2 {
            propose(corpus)
        } else {
            None
        };
        if !buffered {
            if order.is_some() { self.index.buffer(); }
            tape.visit(|_, term, df, bytes| self.index.push(term, df, bytes))?;
        }
        let Some(order) = order else { return Ok(original) };
        let baseline = self.index.footprint()? + original.len();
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
        // Require a margin beyond the complete compressed map, term pages
        // and estimated cell overhead. Losing trials never reach SQLite.
        if seen <= self.staging_limit &&
            trial.footprint()? + candidate.len() + (baseline / 128).max(256) < baseline
        {
            self.index = trial;
            Ok(candidate)
        } else {
            Ok(original)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
