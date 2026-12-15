//! Optional negative evidence for exact phrase search. A retained ordered
//! pair must have appeared in the candidate document's mask. A positive
//! bit is never sufficient: collisions and nonadjacent pairs are possible.
//! The caller still verifies the complete token sequence.
//!
//! Build one candidate per hash bucket. Only the lowest-priority number
//! ever observed in a bucket survives. Since that priority can only fall,
//! a final winner necessarily won on its first appearance and was never
//! evicted. Its mask therefore covers every occurrence, even if a different
//! pair owned the bucket earlier. Missing keys always pass through.
use std::cmp::Reverse;
use std::mem::{size_of, take};
use anyhow::{ensure, Result};

const SLOTS: usize = 1 << 16;
const WORDS: usize = 4;
const BITS: usize = WORDS * 64;
const RECORD: usize = 8 * (1 + WORDS);

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Entry {
    key: u64,
    docs: [u64; WORDS],
}

fn key(pair: &[u32]) -> u64 {
    (u64::from(pair[0]) << 32) | u64::from(pair[1])
}

// SplitMix64's finalizer is a permutation, so distinct full keys cannot
// tie on priority. The complete pair key is retained for membership tests.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn location(pair: u64, doc: u32) -> (usize, u64) {
    // Each aligned block of 256 document IDs maps bijectively to the
    // mask, with a permutation selected by the block and pair.
    let slot = (u64::from(doc) ^ mix(pair ^ u64::from(doc >> 8))) as usize % BITS;
    (slot / 64, 1u64 << (slot % 64))
}

impl Entry {
    fn value(&self) -> u64 {
        // With no query log, use occupied bits as a proxy for demand and
        // empty bits for rejection probability. This heuristic peaks at
        // 25% occupancy. It affects filter selection only.
        let used: u64 = self.docs.iter().map(|w| u64::from(w.count_ones())).sum();
        used * (BITS as u64 - used).pow(3)
    }
}

/// Candidate and resident payloads each have a hard ceiling of 65,536
/// entries (2.5 MiB). Selection uses in-place unstable sorts. Shrinking
/// the allocation may temporarily require the old and new buffers.
pub(crate) struct Pairs {
    entries: Box<[Entry]>,
    sealed: bool,
}

impl Pairs {
    pub(crate) fn new() -> Self {
        Self { entries: Box::default(), sealed: false }
    }

    /// Observe each full document in the same ID space used by possible().
    pub(crate) fn observe(&mut self, doc: u32, ids: &[u32]) {
        if ids.len() < 2 { return; }
        if self.sealed {
            // A late document invalidates coverage. Disable the gate and
            // keep it disabled rather than admit a partial filter.
            self.entries = Box::default();
            return;
        }
        if self.entries.is_empty() {
            self.entries = vec![Entry::default(); SLOTS].into_boxed_slice();
        }
        for pair in ids.windows(2) {
            let k = key(pair);
            let priority = mix(k);
            let entry = &mut self.entries[priority as usize % SLOTS];
            if entry.key != k {
                if entry.docs != [0; WORDS] && mix(entry.key) < priority {
                    continue;
                }
                *entry = Entry { key: k, docs: [0; WORDS] };
            }
            let (word, bit) = location(k, doc);
            entry.docs[word] |= bit;
        }
    }

    /// Keep up to budget bytes of keys and masks. Zero disables filtering.
    pub(crate) fn finish(&mut self, budget: usize) {
        let limit = budget / size_of::<Entry>();
        self.sealed = true;
        if limit == 0 {
            self.entries = Box::default();
            return;
        }
        let mut rows = take(&mut self.entries).into_vec();
        rows.retain(|entry| entry.value() != 0);
        if rows.len() > limit {
            rows.select_nth_unstable_by_key(limit, |e| (Reverse(e.value()), e.key));
            rows.truncate(limit);
        }
        rows.sort_unstable_by_key(|e| e.key);
        self.entries = rows.into_boxed_slice();
    }

    pub(crate) fn possible(&self, doc: u32, query: &[u32]) -> bool {
        if !self.sealed || self.entries.is_empty() { return true; }
        query.windows(2).all(|pair| {
            let k = key(pair);
            match self.entries.binary_search_by_key(&k, |e| e.key) {
                Ok(i) => {
                    let (word, bit) = location(k, doc);
                    self.entries[i].docs[word] & bit != 0
                }
                Err(_) => true,
            }
        })
    }

    /// Strictly increasing numeric keys. Each record contains five
    /// little-endian u64 values: the pair key followed by mask words 0..3.
    /// The enclosing snapshot provides the frame length and checksum.
    pub(crate) fn save(&self) -> Vec<u8> {
        if !self.sealed { return Vec::new(); }
        let mut out = Vec::with_capacity(self.entries.len() * RECORD);
        for entry in self.entries.iter() {
            out.extend_from_slice(&entry.key.to_le_bytes());
            for word in entry.docs {
                out.extend_from_slice(&word.to_le_bytes());
            }
        }
        out
    }

    pub(crate) fn load(src: &[u8]) -> Result<Self> {
        ensure!(src.len() <= SLOTS * RECORD && src.len() % RECORD == 0,
            "invalid pair filter length");
        let mut rows = Vec::<Entry>::with_capacity(src.len() / RECORD);
        for record in src.chunks_exact(RECORD) {
            let key = u64::from_le_bytes(record[..8].try_into()?);
            if let Some(last) = rows.last() {
                ensure!(last.key < key, "unordered pair filter keys");
            }
            let mut docs = [0; WORDS];
            for (slot, word) in docs.iter_mut().zip(record[8..].chunks_exact(8)) {
                *slot = u64::from_le_bytes(word.try_into()?);
            }
            let entry = Entry { key, docs };
            ensure!(entry.value() != 0, "empty or saturated pair filter");
            rows.push(entry);
        }
        Ok(Self { entries: rows.into_boxed_slice(), sealed: true })
    }

    /// Allocated entry payload, including every full key and mask.
    /// Excludes the fixed Pairs handle and allocator bookkeeping.
    pub(crate) fn bytes(&self) -> usize {
        std::mem::size_of_val(&*self.entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn little_endian_round_trip_and_disabled_gate() -> Result<()> {
        let mut gate = Pairs::new();
        let pair = [0x0102_0304, 0x0506_0708];
        gate.observe(23, &pair);
        assert!(gate.save().is_empty());
        gate.finish(40);
        let encoded = gate.save();
        assert_eq!(encoded.len(), 40);
        assert_eq!(&encoded[..8], &[8, 7, 6, 5, 4, 3, 2, 1]);
        let (word, bit) = location(key(&pair), 23);
        assert_eq!(&encoded[8 + word * 8..16 + word * 8], &bit.to_le_bytes());
        let loaded = Pairs::load(&encoded)?;
        assert_eq!(loaded.save(), encoded);
        assert!(loaded.possible(23, &pair));
        assert!(!loaded.possible(24, &pair));
        gate.finish(0);
        let empty = Pairs::load(&gate.save())?;
        assert!(empty.save().is_empty());
        assert!(empty.possible(24, &pair));
        Ok(())
    }

    #[test]
    fn reject_invalid_pair_frames() {
        let mut row = [0u8; RECORD];
        row[8] = 1;
        assert!(Pairs::load(&row[..RECORD - 1]).is_err());
        assert!(Pairs::load(&[0; RECORD]).is_err());
        assert!(Pairs::load(&[255; RECORD]).is_err());
        assert!(Pairs::load(&vec![0; RECORD * (SLOTS + 1)]).is_err());
        let mut rows = row.to_vec();
        rows.extend_from_slice(&row);
        assert!(Pairs::load(&rows).is_err());
        rows[0] = 1;
        assert!(Pairs::load(&rows).is_err());
        rows[RECORD] = 2;
        assert_eq!(Pairs::load(&rows).unwrap().save(), rows);
    }

    #[test]
    fn directed_pairs_repeats_and_missing_keys() {
        let mut gate = Pairs::new();
        assert_eq!(gate.bytes(), 0);
        gate.observe(0, &[0, 0, 1, 2]);
        gate.observe(1, &[1, 2, 0, 0]);
        gate.observe(u32::MAX, &[u32::MAX, u32::MAX]);
        assert!(gate.possible(1, &[0, 1]));
        gate.finish(usize::MAX);
        assert!(gate.possible(0, &[0, 0, 1, 2]));
        assert!(gate.possible(1, &[1, 2, 0, 0]));
        assert!(gate.possible(u32::MAX, &[u32::MAX, u32::MAX]));
        assert!(!gate.possible(1, &[0, 0, 1]));
        assert!(!gate.possible(0, &[2, 0]));
        assert!(gate.possible(0, &[2, 1])); // no filter for the reverse pair
        assert!(gate.possible(123, &[]));
        assert!(gate.possible(123, &[0]));
        // A mask cannot establish that two adjacent pairs form a triple.
        assert!(gate.possible(0, &[0, 0, 0]));
    }

    #[test]
    fn byte_budget_selectivity_and_fallback() {
        let width = size_of::<Entry>();
        assert_eq!(width, 40);
        let mut gate = Pairs::new();
        for doc in 0..256 {
            if doc < 64 { gate.observe(doc, &[4, 5]); }
            if doc == 0 { gate.observe(doc, &[6, 7]); }
            gate.observe(doc, &[8, 9]);
        }
        assert_eq!(gate.bytes(), SLOTS * width);
        gate.finish(2 * width - 1);
        assert_eq!(gate.bytes(), width);
        assert!(!gate.possible(100, &[4, 5]));
        assert!(gate.possible(100, &[6, 7]));
        assert!(gate.possible(100, &[8, 9]));
        gate.finish(width - 1);
        assert_eq!(gate.bytes(), 0);
        assert!(gate.possible(100, &[4, 5]));
    }

    #[test]
    fn bucket_winner_has_complete_coverage_in_any_order() {
        let mut first = vec![None; SLOTS];
        let (a, b) = (0..=SLOTS as u64).find_map(|k| {
            let slot = mix(k) as usize % SLOTS;
            first[slot].replace(k).map(|old| (old, k))
        }).unwrap();
        let (winner, loser) = if mix(a) < mix(b) { (a, b) } else { (b, a) };
        let w = [0, winner as u32];
        let l = [0, loser as u32];
        for reverse in [false, true] {
            let mut gate = Pairs::new();
            if reverse { gate.observe(3, &l); }
            gate.observe(1, &w);
            gate.observe(2, &l);
            gate.observe(4, &w);
            gate.finish(usize::MAX);
            assert_eq!(gate.bytes(), size_of::<Entry>());
            assert!(gate.possible(1, &w));
            assert!(gate.possible(4, &w));
            assert!(!gate.possible(7, &w));
            assert!(gate.possible(7, &l));
            gate.observe(7, &w);
            assert!(gate.possible(7, &w));
            assert_eq!(gate.bytes(), 0);
        }
    }

    #[test]
    fn every_true_subphrase_passes_across_document_blocks() {
        let mut gate = Pairs::new();
        let mut docs = Vec::new();
        let mut state = 0x54a9u32;
        for doc in 0..1250 {
            let mut ids = Vec::new();
            for _ in 0..15 {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                ids.push((state >> 16) % 70);
            }
            gate.observe(doc, &ids);
            docs.push(ids);
        }
        gate.finish(64 * 1024);
        assert!(gate.bytes() <= 64 * 1024 && gate.bytes() > 0);
        for (doc, ids) in docs.iter().enumerate() {
            assert!(gate.possible(doc as u32, ids));
            for subphrase in ids.windows(5) {
                assert!(gate.possible(doc as u32, subphrase));
            }
        }
    }
}
