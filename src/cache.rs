//! Per-reader response cache. Use a transactionally updated visibility token
//! on v6+ stores. Fragmentary legacy stores fall back to SQLite data_version.
use crate::query::{self, Search};
use anyhow::{Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{atomic::{AtomicU64, Ordering::Relaxed}, Arc},
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(10);
const MAX_ENTRIES: usize = 256;
const MAX_REPLY: usize = 128 * 1024;
const OVERHEAD: usize = 192;
type Key = [u8; 32];

#[derive(Default)]
pub(crate) struct Metrics {
    limit: usize,
    hits: AtomicU64,
    misses: AtomicU64,
    bypasses: AtomicU64,
    invalidations: AtomicU64,
    evictions: AtomicU64,
    bytes: AtomicU64,
    entries: AtomicU64,
}

impl Metrics {
    pub(crate) fn new(mib: u32) -> Arc<Self> {
        Arc::new(Self { limit: mib as usize * 1024 * 1024, ..Self::default() })
    }

    fn snapshot(&self) -> Value {
        json!({
            "limit_bytes": self.limit, "bytes": self.bytes.load(Relaxed),
            "entries": self.entries.load(Relaxed), "hits": self.hits.load(Relaxed),
            "misses": self.misses.load(Relaxed), "bypasses": self.bypasses.load(Relaxed),
            "invalidations": self.invalidations.load(Relaxed), "evictions": self.evictions.load(Relaxed),
            "ttl_secs": TTL.as_secs(),
        })
    }
}

struct Entry {
    created: Instant,
    last_use: Instant,
    // A JSON object without its final brace. Never cache the query string
    // or prior request timing. Explicit vectors and model calls bypass us.
    prefix: Box<str>,
}

pub(crate) struct Cache {
    metrics: Arc<Metrics>,
    limit: usize,
    bytes: usize,
    version: Option<i64>,
    entries: HashMap<Key, Entry>,
}

impl Cache {
    pub(crate) fn new(metrics: Arc<Metrics>, workers: usize) -> Self {
        let limit = metrics.limit / workers;
        Self { metrics, limit, bytes: 0, version: None, entries: HashMap::new() }
    }

    pub(crate) fn stats(&self) -> Value {
        self.metrics.snapshot()
    }

    fn reset(&mut self) {
        self.metrics.bytes.fetch_sub(self.bytes as u64, Relaxed);
        self.metrics.entries.fetch_sub(self.entries.len() as u64, Relaxed);
        self.entries.clear();
        self.bytes = 0;
    }

    fn remove(&mut self, key: &Key) {
        if let Some(entry) = self.entries.remove(key) {
            let cost = entry.prefix.len() + OVERHEAD;
            self.bytes -= cost;
            self.metrics.bytes.fetch_sub(cost as u64, Relaxed);
            self.metrics.entries.fetch_sub(1, Relaxed);
        }
    }

    fn insert(&mut self, key: Key, prefix: String, now: Instant) {
        let cost = prefix.len() + OVERHEAD;
        if cost > self.limit || cost > MAX_REPLY {
            return;
        }
        self.remove(&key);
        while self.bytes + cost > self.limit || self.entries.len() >= MAX_ENTRIES {
            let victim = self.entries.iter()
                .min_by_key(|(_, v)| (now.saturating_duration_since(v.created) < TTL, v.last_use))
                .map(|(k, _)| *k);
            let Some(victim) = victim else { return };
            self.remove(&victim);
            self.metrics.evictions.fetch_add(1, Relaxed);
        }
        self.bytes += cost;
        self.metrics.bytes.fetch_add(cost as u64, Relaxed);
        self.metrics.entries.fetch_add(1, Relaxed);
        self.entries.insert(key, Entry {
            created: now, last_use: now, prefix: prefix.into_boxed_str(),
        });
    }

    fn lookup(&mut self, key: &Key, version: i64, now: Instant) -> Option<&str> {
        if self.version != Some(version) {
            if !self.entries.is_empty() {
                self.reset();
                self.metrics.invalidations.fetch_add(1, Relaxed);
            }
            self.version = Some(version);
        }
        if self.entries.get(key).is_some_and(|v| now.saturating_duration_since(v.created) >= TTL) {
            self.remove(key);
        }
        let entry = self.entries.get_mut(key)?;
        entry.last_use = now;
        self.metrics.hits.fetch_add(1, Relaxed);
        Some(&entry.prefix)
    }

    pub(crate) fn search(&mut self, db: &Connection, options: &Search, bypass: bool) -> Result<String> {
        let start = Instant::now();
        let eligible = self.limit > 0 && !bypass && db.is_autocommit()
            && options.limit <= 30 && options.vector.is_none()
            && (options.lexical || (std::env::var_os("SIFT_EMBED_URL").is_none()
                && std::env::var_os("SIFT_RERANK_URL").is_none()));
        if !eligible {
            self.metrics.bypasses.fetch_add(1, Relaxed);
            let mut reply = query::search(db, options)?;
            reply["cached"] = json!(false);
            return Ok(reply.to_string());
        }
        let key = *blake3::hash(&serde_json::to_vec(options)?).as_bytes();
        // Read before search. A concurrent commit between this read and
        // completing a miss invalidates the entry on the very next lookup.
        let version = if db.prepare_cached(
            "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='sift_mutation'"
        )?.exists([])? {
            db.prepare_cached("SELECT visible FROM sift_mutation WHERE id=1")?
                .query_row([], |r| r.get::<_,i64>(0))?
        } else {
            db.prepare_cached("PRAGMA main.data_version")?.query_row([], |r|r.get::<_,i64>(0))?
        };
        if let Some(prefix) = self.lookup(&key, version, start) {
            return reply(prefix, &options.q, start, true);
        }
        self.metrics.misses.fetch_add(1, Relaxed);
        let mut result = query::search(db, options)?;
        let obj = result.as_object_mut().context("expected search response object")?;
        obj.remove("elapsed_ms");
        obj.remove("query");
        let mut prefix = serde_json::to_string(&result)?;
        anyhow::ensure!(prefix.pop() == Some('}') && prefix.len() > 1, "invalid response object");
        let body = reply(&prefix, &options.q, start, false)?;
        if start.elapsed() < TTL {
            self.insert(key, prefix, start);
        }
        Ok(body)
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        self.reset();
    }
}

fn reply(prefix: &str, q: &str, start: Instant, hit: bool) -> Result<String> {
    // Reuse serialized hit objects without deserializing snippets on a hit.
    let tail = json!({"query": q, "cached": hit,
                      "elapsed_ms": start.elapsed().as_secs_f64() * 1000.0}).to_string();
    Ok(format!("{prefix},{}", tail.strip_prefix('{').context("invalid search metadata")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_lru_version_and_absolute_expiration() {
        let metrics = Metrics::new(1);
        let mut c = Cache::new(metrics, 1);
        c.limit = 2 * (OVERHEAD + 3);
        let t = Instant::now();
        assert!(c.lookup(&[1; 32], 7, t).is_none());
        c.insert([1; 32], "one".into(), t);
        c.insert([2; 32], "two".into(), t);
        assert_eq!(c.lookup(&[1; 32], 7, t + Duration::from_secs(1)), Some("one"));
        c.insert([3; 32], "new".into(), t + Duration::from_secs(2));
        assert!(c.lookup(&[2; 32], 7, t + Duration::from_secs(2)).is_none());
        assert_eq!(c.bytes, c.limit);
        assert!(c.lookup(&[1; 32], 7, t + TTL).is_none());
        assert!(c.lookup(&[3; 32], 8, t + TTL).is_none());
        assert_eq!(c.stats()["entries"], 0);
        assert_eq!(c.stats()["bytes"], 0);
        assert_eq!(c.stats()["evictions"], 1);
    }

    #[test]
    fn user_text_cannot_change_cached_json() -> Result<()> {
        let q = "test\"},\n\"cached\":false, \"مرحبا";
        let res: Value = serde_json::from_str(&reply("{\"results\":[]", q, Instant::now(), true)?)?;
        assert_eq!(res["query"], q);
        assert_eq!(res["cached"], true);
        assert_eq!(res["results"], json!([]));
        Ok(())
    }
}
