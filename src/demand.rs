//! Optional, process-local feedback for the live crawler. Only previously
//! discovered, eligible links can be promoted. Never construct a URL from a
//! query, change the content of a request, or persist a term or sketch.
use crate::query::Search;
use std::{
    collections::hash_map::RandomState,
    hash::BuildHasher,
    path::Path,
    sync::{atomic::{AtomicBool, Ordering}, OnceLock, RwLock},
    time::{Duration, Instant},
};
use url::Url;

const SLOTS: usize = 1024;
const TTL: Duration = Duration::from_secs(30 * 60);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static MODEL: OnceLock<RwLock<Demand>> = OnceLock::new();

pub fn configure_demand(enabled: bool) {
    ACTIVE.store(enabled, Ordering::Release);
    if !enabled {
        if let Some(model) = MODEL.get() {
            if let Ok(mut state) = model.write() { *state = Demand::default(); }
        }
    }
}

#[derive(Clone, Copy)]
struct Hit {
    key: u64,
    since: Instant,
    repeats: u8,
}

#[derive(Default)]
struct Demand {
    salt: RandomState,
    slots: Vec<Option<Hit>>,
}

impl Demand {
    fn term(&self, scope: u64, word: &str) -> Option<u64> {
        if word.len() > 64 || word.chars().take(3).count() < 3
            || !word.chars().all(char::is_alphabetic)
        { return None; }
        Some(self.salt.hash_one((scope, word.to_lowercase())))
    }

    fn record(&mut self, dir: &Path, q: &str, now: Instant) {
        let scope = self.salt.hash_one(dir);
        let mut keys = [0; 8];
        let mut n = 0;
        for word in q.split_whitespace() {
            if n == keys.len() || ["and", "or", "not"].iter().any(|s| word.eq_ignore_ascii_case(s))
                || !word.chars().all(char::is_alphabetic)
            { return; }
            let Some(key) = self.term(scope, word) else { continue };
            if !keys[..n].contains(&key) {
                keys[n] = key;
                n += 1;
            }
        }
        if n == 0 { return; }
        if self.slots.is_empty() { self.slots.resize(SLOTS, None); }
        for &key in &keys[..n] {
            let slot = &mut self.slots[key as usize % SLOTS];
            match slot {
                Some(h) if key == h.key && now.duration_since(h.since) < TTL => {
                    h.repeats = h.repeats.saturating_add(1);
                }
                _ => *slot = Some(Hit { key, since: now, repeats: 1 }),
            }
        }
    }

    fn bonus(&self, dir: &Path, url: &Url, now: Instant) -> i64 {
        if self.slots.is_empty() { return 0; }
        let scope = self.salt.hash_one(dir);
        // Decode percent escapes using the URL library. All delimiters
        // including '+' separate words. Never inspect host or query values.
        let path = url.path().as_bytes();
        let found = url::form_urlencoded::parse(path)
            .flat_map(|(k, v)| [k, v]).take(16).any(|part| {
                part.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
                    .take(24).filter_map(|w| self.term(scope, w)).any(|key| {
                        self.slots[key as usize % SLOTS].is_some_and(|h| {
                            key == h.key && h.repeats >= 2 && now.duration_since(h.since) < TTL
                        })
                    })
            });
        if found { 4 } else { 0 }
    }
}

pub(crate) fn record_miss(dir: &Path, s: &Search, response: &str) {
    // The compact JSON check screens out hits without parsing their bodies.
    if !ACTIVE.load(Ordering::Acquire) || s.offset != 0 || !s.site.is_empty()
        || !s.lang.is_empty() || !s.category.is_empty() || s.vector.is_some()
        || s.evidence_only || s.q.len() > 256 || !response.contains(r#""results":[]"#)
    { return; }
    let Ok(reply) = serde_json::from_str::<serde_json::Value>(response) else { return };
    if !reply["results"].as_array().is_some_and(Vec::is_empty) { return; }
    if let Ok(mut state) = MODEL.get_or_init(Default::default).try_write() {
        if ACTIVE.load(Ordering::Acquire) { state.record(dir, &s.q, Instant::now()); }
    }
}

pub(super) fn bonus(dir: &Path, url: &Url) -> i64 {
    if !ACTIVE.load(Ordering::Acquire) { return 0; }
    let Some(state) = MODEL.get().and_then(|m| m.try_read().ok()) else { return 0 };
    state.bonus(dir, url, Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demand_is_local_temporary_and_path_only() {
        let mut model = Demand::default();
        let dir = Path::new("test");
        let now = Instant::now();
        let target = Url::parse("https://example.test/climate-forecast").unwrap();
        model.record(dir, "climate CLIMATE", now);
        assert_eq!(model.bonus(dir, &target, now), 0);
        for _ in 0..3 {
            for q in ["climate site:example.test", "climate -forecast", "climate OR forecast"] {
                model.record(dir, q, now);
            }
        }
        assert_eq!(model.bonus(dir, &target, now), 0);
        model.record(dir, "climate", now);
        assert_eq!(model.bonus(dir, &target, now), 4);
        assert_eq!(model.bonus(Path::new("other"), &target, now), 0);
        let unrelated = Url::parse("https://climate.example.test/news?q=climate").unwrap();
        assert_eq!(model.bonus(dir, &unrelated, now), 0);
        assert_eq!(model.bonus(dir, &target, now + TTL), 0);
        assert_eq!(model.slots.len(), SLOTS);
    }
}
