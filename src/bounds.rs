//! Conservative score intervals for the lexical candidate window.
//!
//! The on-disk rank fields remain authoritative. There are 255 bins for
//! the multiplier and one unknown code. Every hit whose upper bound
//! reaches the kth lower bound is hydrated with its full-precision values.
//! The table is private to a query thread. No cache miss writes to SQLite.
use super::{store, Candidate, FRESH_WEIGHT, MAX_BONUS, MONTH};
use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::mem::size_of;

const PAGE: usize = 1024;
const BIN: f64 = MAX_BONUS / 255.0;
// Outward slack for the finite sequence of f64 operations and quantization.
// This exceeds the accumulated rounding error over multipliers in [1,1.2].
const EPS: f64 = 1e-12;
const REFRESH: i64 = 6 * 3600;

struct Line {
    page: u64,
    generation: u64,
    codes: [u8; PAGE],
}

type Slot = Option<Box<Line>>;
const COST: usize = size_of::<Line>() + size_of::<Slot>() + 32;

#[derive(Default)]
struct Counters {
    queries: u64,
    candidates: u64,
    lookups: u64,
    hits: u64,
    invalidations: u64,
}

#[derive(Default)]
struct Cache {
    lines: Vec<Slot>,
    allocated: usize,
    generation: u64,
    store: [u8; 16],
    path: String,
    score: i64,
    origin: i64,
    counts: Counters,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

/// Per-thread counters for packed lexical retrieval. No query text or IDs.
pub fn bound_stats() -> Value {
    CACHE.with(|cache| {
        let c = cache.borrow();
        json!({
            "queries": c.counts.queries,
            "candidates": c.counts.candidates,
            "metadata_lookups": c.counts.lookups,
            "bound_hits": c.counts.hits,
            "pruned": c.counts.candidates - c.counts.lookups,
            "invalidations": c.counts.invalidations,
            "cache_bytes": c.lines.capacity() * size_of::<Slot>() + c.allocated * size_of::<Line>()
        })
    })
}

/// Keep warm pages when starting a timed interval.
pub fn reset_bound_stats() {
    CACHE.with(|cache| cache.borrow_mut().counts = Counters::default());
}

pub(super) fn record_exact(n: usize) {
    CACHE.with(|cache| {
        let mut c = cache.borrow_mut();
        c.counts.queries += 1;
        c.counts.candidates += n as u64;
        c.counts.lookups += n as u64;
    });
}

fn code(boost: f64) -> u8 {
    // All values above the last boundary (including exactly 1.20) share
    // bin 255. Code zero is reserved for an uncached document.
    ((boost - 1.0) / BIN).clamp(0.0, 254.0) as u8 + 1
}

fn interval(q: u8, drift: f64) -> (f64, f64) {
    if q == 0 {
        return (1.0 - EPS, 1.0 + MAX_BONUS + EPS);
    }
    let start = 1.0 + f64::from(q - 1) * BIN;
    (start - drift - EPS, start + BIN + EPS)
}

fn drift(seconds: i64) -> f64 {
    // Freshness can only fall as time advances. For age a >= 0 the
    // largest drop of T/(T+a) over dt seconds occurs at a == 0.
    // Future timestamps spend part or all of dt at freshness 1.
    let dt = seconds as f64;
    FRESH_WEIGHT * dt / (MONTH + dt)
}

impl Cache {
    fn prepare(&mut self, budget: usize, path: &str, store: [u8; 16], score: i64, now: i64) -> bool {
        // Only the pointer array is allocated upfront. Bound that overhead
        // too, even if a caller requests a multi-terabyte resident cache.
        let slots = (budget / COST).min(1 << 22);
        if slots == 0 { return false; }
        if self.lines.len() != slots {
            self.lines = Vec::new();
            self.allocated = 0;
            if self.lines.try_reserve_exact(slots).is_err() { return false; }
            self.lines.resize_with(slots, || None);
        }
        let age = now.saturating_sub(self.origin);
        if self.generation == 0 || self.path != path || self.store != store ||
           self.score != score || !(0..REFRESH).contains(&age) {
            if self.generation != 0 { self.counts.invalidations += 1; }
            // Invalidate in O(1). Lines are reused only after checking the
            // generation AND the full page tag, even on a slot collision.
            self.generation = self.generation.wrapping_add(1);
            if self.generation == 0 {
                self.lines.iter_mut().for_each(|p| *p = None);
                self.allocated = 0;
                self.generation = 1;
            }
            self.path.clear();
            self.path.push_str(path);
            self.store = store;
            self.score = score;
            self.origin = now;
        }
        true
    }

    #[inline]
    fn address(&self, id: i64) -> (usize, u64, usize) {
        let page = id as u64 / PAGE as u64;
        (page as usize % self.lines.len(), page, id as usize % PAGE)
    }

    #[inline]
    fn get(&self, id: i64) -> u8 {
        let (i, page, offset) = self.address(id);
        match &self.lines[i] {
            Some(line) if line.generation == self.generation && line.page == page => line.codes[offset],
            _ => 0,
        }
    }

    fn set(&mut self, id: i64, value: u8) {
        let (i, page, offset) = self.address(id);
        let slot = &mut self.lines[i];
        if slot.is_none() { self.allocated += 1; }
        let generation = self.generation;
        let line = slot.get_or_insert_with(|| Box::new(Line { page, generation, codes: [0; PAGE] }));
        if line.page != page || line.generation != generation {
            line.codes.fill(0);
            line.page = page;
            line.generation = generation;
        }
        line.codes[offset] = value;
    }

    fn rank(
        &mut self, hits: &[(i64, f64)], k: usize, now: i64,
        mut load: impl FnMut(usize, i64, f64) -> Result<Candidate>,
    ) -> Result<Vec<Candidate>> {
        debug_assert!(0 < k && k < hits.len());
        let delta = drift(now.saturating_sub(self.origin));
        let mut lower = Vec::with_capacity(hits.len());
        let mut upper = Vec::with_capacity(hits.len());
        let mut known = 0u64;
        for &(id, bm25) in hits {
            let bin = self.get(id);
            known += u64::from(bin != 0);
            let (lo, hi) = interval(bin, delta);
            lower.push(bm25 * lo);
            upper.push(bm25 * hi);
        }
        let cutoff = *lower.select_nth_unstable_by(k - 1, |a, b| b.total_cmp(a)).1;
        let mut ranked = Vec::with_capacity(k);
        for (index, (&(id, bm25), hi)) in hits.iter().zip(upper).enumerate() {
            if hi < cutoff { continue; } // Equal scores need the ID tiebreaker.
            let mut item = load(index, id, bm25)?;
            let boost = item.boost(now);
            item.score = bm25 * boost;
            // All codes refer to a single clock instant, including the
            // ones first seen minutes after this generation started.
            self.set(id, code(if now == self.origin { boost } else { item.boost(self.origin) }));
            ranked.push(item);
        }
        self.counts.queries += 1;
        self.counts.candidates += hits.len() as u64;
        self.counts.lookups += ranked.len() as u64;
        self.counts.hits += known;
        Ok(ranked)
    }
}

pub(super) fn select(
    db: &Connection, hits: &[(i64, f64)], k: usize,
    read: impl FnMut(usize, i64, f64) -> Result<Candidate>,
) -> Result<Option<Vec<Candidate>>> {
    with_cache(db, hits, |cache, now| cache.rank(hits, k, now, read))
}

fn with_cache<T>(
    db: &Connection, hits: &[(i64, f64)],
    visit: impl FnOnce(&mut Cache, i64) -> Result<T>,
) -> Result<Option<T>> {
    let budget = crate::memory::bounds_bytes();
    if budget < COST { return Ok(None); }
    // A one-shot CLI query on a small index should not allocate an
    // address table sized for the machine's entire RAM allowance. Grow
    // geometrically with the observed ID range, retaining warm capacity.
    let mut pages = 1u64;
    for &(id, b) in hits {
        if !b.is_finite() || b < 0.0 { return Ok(None); }
        pages = pages.max(id as u64 / PAGE as u64 + 1);
    }
    let slots = (pages.min(1 << 22) as usize).next_power_of_two().max(64);
    // A missing generation (legacy store) is always an exhaustive lookup.
    // The generation and the hits must be from the same read transaction.
    let Ok(mut epoch) = db.prepare_cached("SELECT store,score FROM sift_epoch WHERE id=1") else {
        return Ok(None);
    };
    let Ok((store_id, score)) = epoch.query_row([], |r| {
        Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?))
    }) else {
        return Ok(None);
    };
    let Ok(key) = <[u8; 16]>::try_from(store_id) else { return Ok(None) };
    let now = store::now();
    CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let working = slots.max(cache.lines.len()).saturating_mul(COST);
        if !cache.prepare(budget.min(working), db.path().unwrap_or(""), key, score, now) {
            return Ok(None);
        }
        Ok(Some(visit(&mut cache, now)?))
    })
}

// The heap contains fully scored documents. No candidate can be emitted
// until every remaining upper bound is strictly below its score. Equal
// scores therefore still resolve by the original ascending document ID.
struct Ready(Candidate);

impl Ord for Ready {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.score.total_cmp(&other.0.score).then(other.0.id.cmp(&self.0.id))
    }
}
impl PartialOrd for Ready {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) }
}
impl PartialEq for Ready {
    fn eq(&self, other: &Self) -> bool { self.cmp(other).is_eq() }
}
impl Eq for Ready {}

/// Enumerate the exact score order until the caller has enough *verified*
/// hits. Unlike top-k selection, this has no assumed evidence survival rate.
pub(super) fn walk(
    db: &Connection, hits: &[(i64, f64)],
    mut read: impl FnMut(usize, i64, f64) -> Result<Option<Candidate>>,
    mut visit: impl FnMut(&Candidate) -> Result<bool>,
) -> Result<()> {
    let mut traverse = |mut cache: Option<&mut Cache>, now: i64| -> Result<(usize, u64)> {
        let mut known = 0;
        let mut lookups = 0;
        let mut order: Vec<_> = hits.iter().enumerate().map(|(i, &(id, bm25))| {
            let bin = cache.as_ref().map_or(0, |c| c.get(id));
            known += u64::from(bin != 0);
            // Age can only reduce the bonus, so the upper bound never rises.
            (i, bm25 * interval(bin, 0.0).1)
        }).collect();
        if known > 0 {
            order.sort_unstable_by(|a,b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        }
        let mut ready = std::collections::BinaryHeap::<Ready>::new();
        for (i, upper) in order {
            while ready.peek().is_some_and(|row| row.0.score > upper) {
                if visit(&ready.pop().unwrap().0)? { return Ok((lookups, known)); }
            }
            let (id, bm25) = hits[i];
            lookups += 1;
            if let Some(mut row) = read(i, id, bm25)? {
                row.score = bm25 * row.boost(now);
                if let Some(c) = cache.as_mut() {
                    let bin = code(row.boost(c.origin));
                    c.set(id, bin);
                }
                ready.push(Ready(row));
            }
        }
        while let Some(row) = ready.pop() {
            if visit(&row.0)? { break; }
        }
        Ok((lookups, known))
    };
    let (lookups, known) = match with_cache(db, hits, |c, now| traverse(Some(c), now))? {
        Some(stats) => stats,
        None => traverse(None, store::now())?,
    };
    CACHE.with(|slot| {
        let mut c = slot.borrow_mut();
        c.counts.queries += 1;
        c.counts.candidates += hits.len() as u64;
        c.counts.lookups += lookups as u64;
        c.counts.hits += known;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{order_prefix, search, Search, WINDOW};
    use crate::store::{Document, Store};

    #[test]
    fn quantization_and_clock_drift_are_outward() {
        for quality in [0.0, 0.125, 0.77, 1.0] {
            for ts in [i64::MIN, 0, 1_000_000, 1_000_020, i64::MAX] {
                for step in 0..=255 {
                    let item = Candidate {
                        timestamp: ts, quality, seo: step as f64 / 255.0,
                        pagerank: step as f64 / 255.0, ..Default::default()
                    };
                    let start = 1_000_000;
                    let bin = code(item.boost(start));
                    assert!(bin > 0);
                    for dt in [0, 1, 3599, REFRESH - 1, 31_536_000] {
                        let (lo, hi) = interval(bin, drift(dt));
                        assert!((lo..=hi).contains(&item.boost(start + dt)));
                    }
                }
            }
        }
        assert_eq!(code(1.0), 1);
        assert_eq!(code(1.2), 255);
    }

    #[test]
    fn budget_collisions_identity_and_clock_reversal_fail_open() {
        let mut c = Cache::default();
        assert!(!c.prepare(0, "a", [1;16], 1, 100));
        assert!(c.prepare(COST, "a", [1;16], 1, 100));
        c.set(2, 10);
        assert_eq!(c.get(2), 10);
        c.set(2 + PAGE as i64, 50);
        assert_eq!(c.get(2), 0);
        assert_eq!(c.allocated, 1);
        for (path, store, score, now) in [
            ("b", 1, 1, 100), ("b", 2, 1, 100), ("b", 2, 7, 100),
            ("b", 2, 7, 99), ("b", 2, 7, 99 + REFRESH),
        ] {
            c.set(1, 200);
            assert!(c.prepare(COST, path, [store;16], score, now));
            assert_eq!(c.get(1), 0);
        }
        assert_eq!(c.counts.invalidations, 5);
    }

    #[test]
    fn lexical_bounds_agree_with_full_precision_across_ties_and_prefix_sizes() -> Result<()> {
        let mut c = Cache::default();
        let base = 1_800_000_000;
        for mode in 0..3 {
            let hits: Vec<_> = (1..=WINDOW as i64).rev().map(|id| {
                let score = if mode == 0 { 0.01 * ((id * 73) % 79) as f64 } else { 1.0 };
                (id, score)
            }).collect();
            let load = |i: usize, id: i64, bm25: f64| -> Result<Candidate> {
                let v = if mode == 2 { 0 } else { id };
                Ok(Candidate {
                    id, bm25, lexical_rank: i + 1,
                    timestamp: base + (v - 950) * 333,
                    quality: (v % 7) as f64 / 7.0,
                    seo: (v % 101) as f64 / 101.0,
                    pagerank: (v % 3) as f64 / 3.0,
                    ..Default::default()
                })
            };
            for dt in [0, 3, 10_000] {
                let now = base + dt;
                assert!(c.prepare(3 * COST, "a", [3;16], mode, now));
                let mut oracle = Vec::new();
                for (i, &(id, bm25)) in hits.iter().enumerate() {
                    let mut row = load(i, id, bm25)?;
                    row.score = bm25 * row.boost(now);
                    oracle.push(row);
                }
                order_prefix(&mut oracle, WINDOW);
                for k in [1, 10, 30, 101, 1001, WINDOW - 1] {
                    let mut subset = c.rank(&hits, k, now, load)?;
                    order_prefix(&mut subset, k);
                    let ids = |rows: &[Candidate]| rows[..k].iter()
                        .map(|r| (r.id, r.score.to_bits())).collect::<Vec<_>>();
                    assert_eq!(ids(&subset), ids(&oracle));
                    if mode == 2 { assert_eq!(subset.len(), WINDOW); }
                    if mode == 1 && dt > 0 && k == 10 { assert!(subset.len() < 100); }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn reader_preserves_window_and_observes_committed_rank_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut writer = Store::open(dir.path(), None)?;
        writer.put_batch((1..=1120).map(|id| Document {
            url: format!("https://test.example/doc/{id}"),
            title: format!("Sample {id}"),
            text: format!("coastal observation number {id}"),
            quality: id as f64 / 2400.0,
            timestamp: 4_000_000_000,
            ..Default::default()
        }).collect())?;
        writer.pack()?;
        let s = Store::reader(dir.path())?;
        let mut opts = Search { q: "coastal".into(), lexical: true, ..Search::default() };
        let verify = |options: &Search| -> Result<Value> {
            // Search in an existing transaction always takes the exhaustive
            // path and cannot cache rows the transaction might roll back.
            let expected = {
                let tx = s.db.unchecked_transaction()?;
                let full = search(&s.db, options)?;
                tx.commit()?;
                full
            };
            let result = search(&s.db, options)?;
            for field in ["results", "candidates", "has_more", "window_limited"] {
                assert_eq!(result[field], expected[field], "{field}");
            }
            assert_eq!(result["candidates"], WINDOW);
            Ok(result)
        };
        let first = verify(&opts)?;
        assert_ne!(first["results"][0]["id"], 1);
        reset_bound_stats();
        verify(&opts)?;
        if crate::memory::bounds_bytes() >= 2 * COST {
            assert!(bound_stats()["pruned"].as_u64().unwrap() > 900);
        }
        writer.db.execute("UPDATE ranks SET pagerank=1 WHERE id=1", [])?;
        let updated = verify(&opts)?;
        assert_eq!(updated["results"][0]["id"], 1);
        opts.explore = true;
        opts.offset = 9;
        verify(&opts)?;
        opts.offset = 1000;
        opts.limit = 100;
        verify(&opts)?;
        opts.evidence_only = true;
        opts.explore = false;
        opts.offset = 0;
        opts.limit = 10;
        verify(&opts)?;
        reset_bound_stats();
        verify(&opts)?;
        if crate::memory::bounds_bytes() >= 2 * COST {
            assert!(bound_stats()["pruned"].as_u64().unwrap() > 900);
        }
        opts.offset = 1000;
        opts.limit = 100;
        verify(&opts)?;
        Ok(())
    }
}
