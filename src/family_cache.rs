//! A disposable checkpoint of per-family yield and decoded cost. Thirty-two
//! independent rows fit the entire table. No per-page writes or raw URLs.
use super::{Bucket, Counts, Predictor, SLOTS};
use crate::store::Store;
use anyhow::{ensure, Result};
use rusqlite::{params, Connection};
use std::time::{Duration, Instant};

const GROUP: usize = 128;
const ROWS: usize = SLOTS / GROUP;
const BYTES: usize = GROUP * 24;
const INTERVAL: u32 = 2048;

#[derive(Default)]
pub(super) struct Cache {
    dirty: u32,
    updates: u32,
    since: Option<Instant>,
}

impl Cache {
    pub(super) fn mark(&mut self, slot: usize) {
        self.dirty |= 1 << (slot / GROUP);
        self.updates = self.updates.saturating_add(1);
        self.since.get_or_insert_with(Instant::now);
    }

    fn ready(&self, force: bool) -> bool {
        self.dirty != 0 && (force || self.updates >= INTERVAL ||
            self.since.is_some_and(|t| t.elapsed() >= Duration::from_secs(300)))
    }
}

fn encode(buckets: &[Bucket]) -> Vec<u8> {
    let mut data = Vec::with_capacity(BYTES + 16);
    for b in buckets {
        data.extend_from_slice(&b.tag.to_le_bytes());
        for c in [b.initial, b.revisit] {
            data.extend_from_slice(&c.seen.to_le_bytes());
            data.extend_from_slice(&c.useful.to_le_bytes());
            data.extend_from_slice(&c.kib.to_le_bytes());
        }
    }
    let digest = blake3::hash(&data);
    data.extend_from_slice(&digest.as_bytes()[..16]);
    data
}

fn decode(group: usize, data: &[u8]) -> Option<[Bucket; GROUP]> {
    if data.len() != BYTES + 16 || group >= ROWS { return None; }
    let (payload, checksum) = data.split_at(BYTES);
    if &blake3::hash(payload).as_bytes()[..16] != checksum { return None; }
    let mut buckets = [Bucket::default(); GROUP];
    for (i, record) in payload.chunks_exact(24).enumerate() {
        let tag = u64::from_le_bytes(record[..8].try_into().ok()?);
        let counts = |a: &[u8]| {
            let seen = u16::from_le_bytes(a[..2].try_into().ok()?);
            let useful = u16::from_le_bytes(a[2..4].try_into().ok()?);
            let kib = u32::from_le_bytes(a[4..8].try_into().ok()?);
            (seen <= 64 && useful <= seen && kib <= u32::from(seen) * 2048)
                .then_some(Counts { seen, useful, kib })
        };
        let initial = counts(&record[8..16])?;
        let revisit = counts(&record[16..])?;
        if (tag != 0 || initial.seen != 0 || revisit.seen != 0)
            && tag as usize % SLOTS != group * GROUP + i { return None; }
        buckets[i] = Bucket { tag, initial, revisit };
    }
    Some(buckets)
}

impl Predictor {
    pub(in crate::crawl) fn restore(&mut self, store: &Store) {
        self.dir = store.dir.clone();
        if let Err(e) = self.load(&store.db) {
            eprintln!("Skim skipped family history: {e}");
        }
    }

    fn load(&mut self, db: &Connection) -> Result<()> {
        let id: Vec<u8> = db.query_row("SELECT store FROM sift_epoch WHERE id=1", [], |r| r.get(0))?;
        ensure!(id.len() == 16, "invalid store identity");
        self.family_salt = blake3::derive_key("SIFT family history v1", &id);
        if !db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='skim_family_v1'")?
            .exists([])? { return Ok(()); }
        let mut stmt = db.prepare(
            "SELECT id,data FROM skim_family_v1 WHERE id BETWEEN 0 AND 31 AND length(data)=3088")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let group = row.get::<_, i64>(0)? as usize;
            let Some(buckets) = decode(group, row.get_ref(1)?.as_blob()?) else { continue };
            if self.slots.is_empty() { self.slots.resize(SLOTS, Bucket::default()); }
            self.slots[group * GROUP..(group + 1) * GROUP].copy_from_slice(&buckets);
        }
        Ok(())
    }

    fn save(&self, db: &mut Connection) -> Result<()> {
        let tx = db.transaction()?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS skim_family_v1(
            id INTEGER PRIMARY KEY CHECK(id BETWEEN 0 AND 31),
            data BLOB NOT NULL CHECK(length(data)=3088)
        )")?;
        {
            let mut write = tx.prepare("INSERT INTO skim_family_v1 VALUES(?1,?2)
                ON CONFLICT(id) DO UPDATE SET data=excluded.data WHERE data<>excluded.data")?;
            for (group, buckets) in self.slots.chunks_exact(GROUP).enumerate() {
                if self.cache.dirty & (1 << group) != 0 {
                    write.execute(params![group as i64, encode(buckets)])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(in crate::crawl) fn checkpoint(&mut self, store: &mut Store, force: bool) {
        if !self.cache.ready(force) { return; }
        // If the write fails or the budget is tight, retain dirty bits but
        // wait for another batch before retrying. Never fail a crawl for hints.
        self.cache.since = Some(Instant::now());
        self.cache.updates = 0;
        if crate::wear::paused() || store.pressured().unwrap_or(true) { return; }
        match self.save(&mut store.db) {
            Ok(()) => self.cache = Cache::default(),
            Err(e) => eprintln!("Skim deferred family history: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    #[test]
    fn checkpoint_is_batched_bounded_and_safe_to_forget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path(), None)?;
        let mut model = Predictor::default();
        model.restore(&store);
        let url = Url::parse("https://example.test/news/article")?;
        for _ in 0..24 {
            model.observe(url.as_str(), false, true, 512);
            model.observe(url.as_str(), true, false, 0);
        }
        assert!(!model.cache.ready(false));
        model.checkpoint(&mut store, true);
        assert!(!model.cache.ready(true));
        let stat = |s: &Store| s.db.query_row(
            "SELECT count(*),sum(length(data)) FROM skim_family_v1", [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)));
        assert_eq!(stat(&store)?, (1, 3088));
        drop(store);
        let mut store = Store::open(dir.path(), None)?;
        let mut restarted = Predictor::default();
        restarted.restore(&store);
        assert!(restarted.score(&url, 35) > 35);
        let slot = restarted.slots[restarted.key(&url) as usize % SLOTS];
        assert_eq!(slot.revisit.seen, 24);
        assert_eq!(slot.initial.useful, 24);
        assert_eq!(slot.initial.kib, 24);
        store.db.execute("UPDATE skim_family_v1 SET data=zeroblob(3088)", [])?;
        let mut empty = Predictor::default();
        empty.restore(&store);
        assert_eq!(empty.score(&url, 35), 35);
        for i in 0..INTERVAL {
            empty.observe(&format!("https://e{i}.test/path"), false, true, 512);
        }
        assert!(empty.cache.ready(false));
        empty.checkpoint(&mut store, false);
        assert_eq!(stat(&store)?, (32, 32 * 3088));
        Ok(())
    }
}
