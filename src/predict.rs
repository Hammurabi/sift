//! Bounded discovery priorities. Learn how often a URL family yields
//! a new page or a changed body, and the decoded response cost of trying.
//! Persist aggregate counts only, never text sketches, terms or factors.
#[path = "discovery.rs"]
mod discovery;
#[path = "family_cache.rs"]
mod family_cache;
use std::{collections::hash_map::RandomState, path::PathBuf};
use url::{Position, Url};

const SLOTS: usize = 4096;

#[derive(Clone, Copy, Default)]
struct Counts {
    seen: u16,
    useful: u16,
    kib: u32,
}

impl Counts {
    fn add(&mut self, useful: bool, bytes: usize) {
        // Keep enough memory to distinguish noisy families, but let newly
        // productive sections recover. Bound even a stream of huge pages.
        if self.seen == 64 {
            self.seen /= 2;
            self.useful /= 2;
            self.kib /= 2;
        }
        self.seen += 1;
        self.useful += u16::from(useful);
        self.kib += bytes.div_ceil(1024).min(2048) as u32;
    }

    fn adjustment(&self, weight: i64) -> i64 {
        if self.seen < 4 {
            return 0;
        }
        // Beta(4,4) success prior, and eight prior observations of 32 KiB.
        // Utility is E[success] / (32 KiB + E[KiB]). Normalizing by the
        // prior utility cancels both denominators. The signed contrast
        // (ratio - 1) / (ratio + 1) bounds the effect without floats.
        let yield_units = 128 * (i64::from(self.useful) + 4);
        let cost_units = i64::from(self.kib) + 32 * i64::from(self.seen) + 512;
        weight * (yield_units - cost_units) / (yield_units + cost_units)
    }
}

#[derive(Clone, Copy, Default)]
struct Bucket {
    tag: u64,
    initial: Counts,
    revisit: Counts,
}

#[derive(Default)]
pub(super) struct Predictor {
    hash: RandomState,
    family_salt: [u8; 32],
    dir: PathBuf,
    cache: family_cache::Cache,
    slots: Vec<Bucket>,
    signals: discovery::Signals,
}

impl Predictor {
    fn key(&self, url: &Url) -> u64 {
        // Group by origin, first directory, and presence of a query.
        // Never use individual article IDs, query values or raw text.
        let mut h = blake3::Hasher::new_keyed(&self.family_salt);
        h.update(url[..Position::BeforePath].as_bytes());
        h.update(&[0]);
        let path = url.path().trim_start_matches('/');
        h.update(path.split_once('/').map_or("", |(dir, _)| dir).as_bytes());
        h.update(&[u8::from(url.query().is_some())]);
        u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap())
    }

    pub(super) fn observe(&mut self, raw: &str, revisit: bool, useful: bool, bytes: usize) {
        let Ok(url) = Url::parse(raw) else { return };
        let tag = self.key(&url);
        if self.slots.is_empty() {
            self.slots.resize(SLOTS, Bucket::default());
        }
        let slot = &mut self.slots[tag as usize % SLOTS];
        // A collision replaces stale evidence, never borrows another site's
        // score. A keyed hash makes targeted replacement harder.
        if slot.tag != tag {
            *slot = Bucket { tag, ..Bucket::default() };
        }
        let counts = if revisit { &mut slot.revisit } else { &mut slot.initial };
        counts.add(useful, bytes);
        self.cache.mark(tag as usize % SLOTS);
        if !revisit { self.signals.train(&self.hash, &url, useful, bytes); }
    }

    pub(super) fn score(&self, url: &Url, base: i64) -> i64 {
        // Leave trap sampling, sitemap hints and rotation eligibility intact.
        if base < 25 || url.path().rsplit('.').next()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xml") || ext.eq_ignore_ascii_case("gz"))
        {
            return base;
        }
        let base = (base + super::demand::bonus(&self.dir, url)).min(60);
        if self.slots.is_empty() { return base; }
        let tag = self.key(url);
        let slot = &self.slots[tag as usize % SLOTS];
        if slot.tag != tag {
            return base;
        }
        // Evergreen pages can be valuable even with mostly unchanged visits.
        // Let the new-document history dominate the smaller freshness signal.
        let shape = if slot.initial.seen >= 4 { self.signals.adjust(&self.hash, url) } else { 0 };
        (base + slot.initial.adjustment(12) + slot.revisit.adjustment(4) + shape).clamp(25, 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confidence_cost_and_freshness_affect_new_discovery() {
        let url = Url::parse("https://blog.example/articles/next").unwrap();
        let previous = "https://blog.example/articles/previous";
        let mut model = Predictor::default();
        assert!(model.slots.is_empty());
        for _ in 0..3 {
            model.observe(previous, false, true, 1024);
        }
        assert_eq!(model.score(&url, 35), 35);
        for _ in 0..29 {
            model.observe(previous, false, true, 1024);
        }
        let initial = model.score(&url, 35);
        assert!(initial > 35);
        for _ in 0..32 {
            model.observe(previous, true, false, 0);
        }
        assert!(model.score(&url, 35) < initial);
        assert!(model.score(&url, 35) > 35);
        for different in [
            "https://blog.example/images/next",
            "https://blog.example/articles/next?q=x",
            "https://other.example/articles/next",
            "https://blog.example/articles/sitemap.xml",
        ] {
            assert_eq!(model.score(&Url::parse(different).unwrap(), 35), 35);
        }
        for _ in 0..256 {
            model.observe(previous, false, true, 1024 * 1024);
        }
        assert!(model.score(&url, 35) < 35);
        for _ in 0..512 {
            model.observe(previous, false, true, 1024);
        }
        assert!(model.score(&url, 35) > 35);
    }

    #[test]
    fn memory_and_priority_are_bounded_under_churn() {
        let mut model = Predictor::default();
        for i in 0..SLOTS * 2 {
            model.observe(&format!("https://h{i}.example/news/x"), false, false, usize::MAX);
        }
        assert_eq!(model.slots.len(), SLOTS);
        assert!(SLOTS * std::mem::size_of::<Bucket>() <= 96 * 1024);
        let url = Url::parse("https://page.example/docs/view").unwrap();
        for useful in [false, true] {
            for _ in 0..1024 {
                model.observe(url.as_str(), false, useful, if useful { 1 } else { usize::MAX });
            }
            for base in 0..=60 {
                let score = model.score(&url, base);
                if base < 25 { assert_eq!(score, base); }
                else { assert!((25..=60).contains(&score)); }
            }
        }
    }
}
