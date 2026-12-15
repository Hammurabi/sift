//! Verified immutable bytes, scoped to a pinned read snapshot. This layer
//! never caches deletion masks, scores, document fields, or query results.
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

static ENABLED: AtomicBool = AtomicBool::new(true);
static MAPPED: AtomicBool = AtomicBool::new(false);
static MAP_HITS: AtomicU64 = AtomicU64::new(0);
static MAP_MISSES: AtomicU64 = AtomicU64::new(0);
static LIST_HITS: AtomicU64 = AtomicU64::new(0);
static LIST_MISSES: AtomicU64 = AtomicU64::new(0);
static FILE_HITS: AtomicU64 = AtomicU64::new(0);
static FILE_REJECTS: AtomicU64 = AtomicU64::new(0);

/// Set once before opening the first store or starting any workers.
pub fn configure(enabled: bool, mmap: bool) {
    ENABLED.store(enabled, Relaxed);
    MAPPED.store(mmap, Relaxed);
}

pub(crate) fn primary_mmap_bytes() -> usize {
    crate::memory::mmap_bytes() / if MAPPED.load(Relaxed) { 2 } else { 1 }
}

pub(crate) fn dictionary_bytes() -> usize {
    crate::memory::dictionary_bytes() / if ENABLED.load(Relaxed) { 2 } else { 1 }
}

pub fn stats() -> Value {
    json!({
        "enabled": ENABLED.load(Relaxed), "mmap_requested": MAPPED.load(Relaxed),
        "map_hits": MAP_HITS.load(Relaxed), "map_misses": MAP_MISSES.load(Relaxed),
        "impact_hits": LIST_HITS.load(Relaxed), "impact_misses": LIST_MISSES.load(Relaxed),
        "file_hits": FILE_HITS.load(Relaxed), "file_rejects": FILE_REJECTS.load(Relaxed),
        "impact_budget_per_reader": crate::memory::dictionary_bytes() - dictionary_bytes(),
        "scope": "process"
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Identity {
    pub store: [u8; 16],
    pub layout: i64,
}

fn identity(db: &Connection) -> Result<Option<Identity>> {
    // An older directory remains searchable before its first writer open.
    if !db.prepare_cached(
        "SELECT 1 FROM sqlite_schema WHERE name='sift_sealed_update' AND type='trigger'"
    )?.exists([])? { return Ok(None); }
    let Some((store, layout)) = db.prepare_cached("SELECT store,layout FROM sift_epoch WHERE id=1")?
        .query_row([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get(1)?))).optional()?
        else { return Ok(None) };
    Ok(Some(Identity { store: store.try_into().ok().context("invalid store identity")?, layout }))
}

pub(crate) struct Impact {
    pub df: u32,
    pub data: Box<[u8]>,
}

struct Entry {
    list: Rc<Impact>,
    hot: bool,
}

// Two-level keys permit borrowed term lookups without allocating on hits.
// A second chance protects frequent terms from one-off scans.
#[derive(Default)]
struct Lists {
    words: HashMap<Rc<str>, HashMap<i64, Entry>>,
    ring: VecDeque<(Rc<str>, i64)>,
    bytes: usize,
}

const MAX_TERM: usize = 256;
const MAX_LIST: usize = 512 * 1024;

impl Lists {
    fn get(&mut self, seg: i64, term: &str) -> Option<Rc<Impact>> {
        let entry = self.words.get_mut(term)?.get_mut(&seg)?;
        entry.hot = true;
        Some(Rc::clone(&entry.list))
    }

    fn insert(&mut self, seg: i64, term: &str, df: u32, data: &[u8], budget: usize) {
        // Includes hash buckets, queue, reference counts and allocator slack.
        let charge = 512 + term.len() + data.len();
        if charge > budget / 4 || data.len() > MAX_LIST || term.len() > MAX_TERM ||
            self.words.get(term).is_some_and(|m| m.contains_key(&seg)) { return; }
        while self.bytes + charge > budget || self.ring.len() >= 32_768 {
            let Some((word, id)) = self.ring.pop_front() else { return };
            let row = self.words.get_mut(&word).unwrap();
            if std::mem::take(&mut row.get_mut(&id).unwrap().hot) {
                self.ring.push_back((word, id));
                continue;
            }
            self.bytes -= 512 + word.len() + row.remove(&id).unwrap().list.data.len();
            if row.is_empty() { self.words.remove(&word); }
            else if row.capacity() > 16 && row.len() * 4 < row.capacity() { row.shrink_to_fit(); }
        }
        let word: Rc<str> = Rc::from(term);
        self.words.entry(Rc::clone(&word)).or_default().insert(seg, Entry {
            list: Rc::new(Impact { df, data: data.into() }), hot: false,
        });
        self.ring.push_back((word, seg));
        self.bytes += charge;
    }
}

#[derive(Default)]
struct Reader {
    // Pointer equality only while the scope borrows the live connection.
    active: Option<usize>,
    identity: Option<Identity>,
    enabled: bool,
    mapped: bool,
    file: Option<Connection>,
    lists: Lists,
    counts: [u64; 5],
}

thread_local! {
    static READER: RefCell<Reader> = RefCell::new(Reader::default());
}

pub(crate) struct Scope<'a>(&'a Connection);

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        READER.with(|cell| {
            let mut r = cell.borrow_mut();
            debug_assert_eq!(r.active, Some(self.0 as *const Connection as usize));
            r.active = None;
            // Avoid contention on a shared counter for every term in every run.
            let counters = [&MAP_HITS, &MAP_MISSES, &LIST_HITS, &LIST_MISSES, &FILE_HITS];
            for (counter, n) in counters.into_iter().zip(std::mem::take(&mut r.counts)) {
                if n > 0 { counter.fetch_add(n, Relaxed); }
            }
        });
    }
}

pub(crate) fn open(db: &Connection) -> Result<Option<Scope<'_>>> {
    open_with(db, ENABLED.load(Relaxed), MAPPED.load(Relaxed))
}

fn open_with(db: &Connection, enabled: bool, mapped: bool) -> Result<Option<Scope<'_>>> {
    if !(enabled || mapped) || db.is_autocommit() ||
        READER.with(|cell| cell.borrow().active.is_some()) ||
        !db.prepare_cached("PRAGMA query_only")?.query_row([], |r| r.get::<_, bool>(0))? {
        return Ok(None);
    }
    let Some(token) = identity(db)? else { return Ok(None) };
    READER.with(|cell| {
        let mut r = cell.borrow_mut();
        if r.identity != Some(token) || r.mapped != mapped || r.enabled != enabled {
            *r = Reader { identity: Some(token), enabled, mapped, ..Reader::default() };
            if mapped {
                match open_file(db, token) {
                    Ok(file) => r.file = Some(file),
                    Err(_) => { FILE_REJECTS.fetch_add(1, Relaxed); }
                }
            }
        }
        r.active = Some(db as *const Connection as usize);
    });
    Ok(Some(Scope(db)))
}

pub(crate) fn current(db: &Connection) -> Option<Identity> {
    READER.with(|cell| {
        let r = cell.borrow();
        if r.active == Some(db as *const Connection as usize) && r.enabled {
            r.identity
        } else { None }
    })
}

pub(crate) fn count_map(hit: bool) {
    READER.with(|cell| cell.borrow_mut().counts[usize::from(!hit)] += 1);
}

pub(crate) fn lookup(db: &Connection, seg: i64, term: &str) -> Option<Rc<Impact>> {
    if term.len() > MAX_TERM { return None; }
    READER.with(|cell| {
        let mut r = cell.borrow_mut();
        if r.active != Some(db as *const Connection as usize) { return None; }
        if r.enabled {
            if let Some(list) = r.lists.get(seg, term) {
                r.counts[2] += 1;
                return Some(list);
            }
            r.counts[3] += 1;
        }
        match read_file(r.file.as_ref()?, r.identity?, seg, term) {
            Ok(Some(list)) => {
                r.counts[4] += 1;
                if r.enabled {
                    r.lists.insert(seg, term, list.df, &list.data, crate::memory::dictionary_bytes()/2);
                }
                Some(Rc::new(list))
            }
            Ok(None) => None,
            Err(_) => {
                r.file = None;
                FILE_REJECTS.fetch_add(1, Relaxed);
                None
            }
        }
    })
}

pub(crate) fn admit(db: &Connection, seg: i64, term: &str, df: u32, list: &[u8]) -> Result<()> {
    if current(db).is_none() { return Ok(()); }
    let end = crate::posting::streams::split_at(list)?.unwrap_or(list.len());
    READER.with(|cell| cell.borrow_mut().lists.insert(
        seg, term, df, &list[..end], crate::memory::dictionary_bytes()/2));
    Ok(())
}

// SQLite's read-only mapping keeps native pointer handling, page boundaries
// and platform-specific locking inside SQLite. Only hot scoring prefixes
// are duplicated. A missing row can never be interpreted as an absent term.
const FILE: &str = "sift-impacts.sqlite3";
const BUILD: &str = "sift-impacts.build.sqlite3";
const APP_ID: i64 = 0x53494649;
const FORMAT: i64 = 1;
const MIN_DF: u32 = 64;

fn directory(db: &Connection) -> Result<&Path> {
    db.path().and_then(|p| Path::new(p).parent()).context("expected on-disk SIFT store")
}

fn regular_size(path: &Path) -> Result<Option<u64>> {
    match path.symlink_metadata() {
        Ok(m) => {
            ensure!(m.is_file() && !m.is_symlink(), "expected regular file {}", path.display());
            Ok(Some(m.len()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn file_bytes(dir: &Path) -> Result<u64> {
    Ok(regular_size(&dir.join(FILE))?.unwrap_or(0)
        .saturating_add(regular_size(&dir.join(BUILD))?.unwrap_or(0)))
}

fn read_only(path: &Path) -> Result<Connection> {
    regular_size(path)?.context("missing mapped index")?;
    let file = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    file.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY;")?;
    ensure!(file.pragma_query_value(None,"application_id", |r| r.get::<_,i64>(0))? == APP_ID,
        "unrecognized mapped file");
    Ok(file)
}

fn open_file(db: &Connection, token: Identity) -> Result<Connection> {
    let file = read_only(&directory(db)?.join(FILE))?;
    let allowance = crate::memory::mmap_bytes()/2;
    ensure!(allowance >= 16_384, "insufficient mapped page budget");
    let page_kib = (allowance / 4096).min(128);
    file.execute_batch(&format!("PRAGMA cache_size=-{page_kib}; PRAGMA mmap_size={};",
        allowance - page_kib * 1024))?;
    ensure!(file.pragma_query_value(None, "mmap_size", |r| r.get::<_,i64>(0))? > 0,
        "SQLite file mapping unavailable");
    ensure!(file.prepare("SELECT 1 FROM manifest WHERE id=1 AND version=? AND store=? AND layout=?")?
        .exists(params![FORMAT, token.store.as_slice(), token.layout])?, "stale mapped file");
    Ok(file)
}

fn digest(token: Identity, seg: i64, word: &str, df: u32, data: &[u8]) -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    h.update(b"SIFT impacts v1");
    h.update(&token.store);
    h.update(&token.layout.to_le_bytes());
    h.update(&seg.to_le_bytes());
    h.update(&df.to_le_bytes());
    h.update(&(word.len() as u32).to_le_bytes());
    h.update(word.as_bytes());
    h.update(data);
    h.finalize().as_bytes()[..16].try_into().unwrap()
}

fn read_file(file: &Connection, token: Identity, seg: i64, word: &str) -> Result<Option<Impact>> {
    let mut q = file.prepare_cached("SELECT df,data,tag FROM impacts WHERE seg=? AND term=?")?;
    let mut rows = q.query(params![seg,word])?;
    let Some(row) = rows.next()? else { return Ok(None) };
    let df: u32 = row.get(0)?;
    let data = row.get_ref(1)?.as_blob()?;
    ensure!((MIN_DF..=65_536).contains(&df) && (1..=MAX_LIST).contains(&data.len()) &&
        row.get_ref(2)?.as_blob()? == digest(token,seg,word,df,data).as_slice(),
        "invalid mapped posting");
    Ok(Some(Impact { df, data: data.into() }))
}

struct Staging<'a>(&'a Path);
impl Drop for Staging<'_> {
    fn drop(&mut self) { let _ = fs::remove_file(self.0); }
}

fn populate(source: &Connection, token: Identity, staging: &Path, cap: u64) -> Result<u64> {
    let mut out = Connection::open_with_flags(staging, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // The disposable staging file has no readers. Never disable journaling
    // on the main store. Both indexes are populated in primary-key order.
    out.execute_batch(&format!(
        "PRAGMA page_size=4096; PRAGMA max_page_count={}; PRAGMA journal_mode=OFF;
         PRAGMA synchronous=OFF; PRAGMA temp_store=MEMORY; PRAGMA cache_size=-{};
         PRAGMA application_id={APP_ID};
         CREATE TABLE manifest(id INTEGER PRIMARY KEY,version INTEGER,store BLOB,layout INTEGER);
         CREATE TABLE impacts(seg INTEGER,term TEXT,df INTEGER,data BLOB,tag BLOB,
             PRIMARY KEY(seg,term)) WITHOUT ROWID;", cap/4096, crate::memory::page_kib().min(2048)))?;
    let tx = out.transaction()?;
    let mut count = 0u64;
    {
        let mut insert = tx.prepare("INSERT INTO impacts VALUES(?,?,?,?,?)")?;
        let mut q = source.prepare("SELECT seg,last,data FROM packed_blocks ORDER BY seg,last")?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let seg: i64 = row.get(0)?;
            let last = row.get_ref(1)?.as_str()?;
            let data = row.get_ref(2)?.as_blob()?;
            crate::lexicon::visit_scoring(data, last, |term, df, list| {
                if df < MIN_DF || term.len() > MAX_TERM { return Ok(()); }
                let Some(end) = crate::posting::streams::split_at(list)? else { return Ok(()) };
                if end > MAX_LIST { return Ok(()); }
                let prefix = &list[..end];
                let tag = digest(token, seg, term, df, prefix);
                insert.execute(params![seg, term, df, prefix, tag.as_slice()])?;
                count += 1;
                Ok(())
            })?;
        }
    }
    tx.execute("INSERT INTO manifest VALUES(1,?,?,?)",
        params![FORMAT, token.store.as_slice(), token.layout])?;
    tx.commit()?;
    Ok(count)
}

/// Build an optional sidecar from one committed snapshot. Caller holds
/// the ordinary offline writer lease. Publish only after a complete sync.
pub fn build(db: &Connection) -> Result<Value> {
    ensure!(db.is_autocommit(), "cannot export a pending transaction");
    let dir = directory(db)?;
    let target = dir.join(FILE);
    let staging = dir.join(BUILD);
    if regular_size(&target)?.is_some() { read_only(&target)?; }
    let snapshot = db.unchecked_transaction()?;
    let token = identity(&snapshot)?.context("open a current SIFT store before exporting")?;
    let budget = snapshot.query_row("SELECT bytes FROM limits WHERE id=1", [], |r|r.get::<_,i64>(0))?;
    let budget = u64::try_from(budget)?;
    let ceiling = budget / 10 * 9;
    let cap = (budget / 20).min(ceiling.saturating_sub(crate::store::occupied(&snapshot, dir)?));
    ensure!(cap >= 16_384, "insufficient headroom for mapped index");
    // Refuse to truncate any pre-existing file, including a symlink or a
    // stale staging file left by a killed process.
    let handle = OpenOptions::new().create_new(true).write(true).open(&staging)?;
    let _cleanup = Staging(&staging);
    let count = populate(&snapshot, token, &staging, cap)
        .context("building mapped index within 5% of storage budget")?;
    handle.sync_all()?;
    drop(handle);
    let bytes = fs::metadata(&staging)?.len();
    ensure!(bytes <= cap && crate::store::occupied(&snapshot, dir)? <= ceiling,
        "insufficient space for publication");
    snapshot.commit()?;
    ensure!(identity(db)? == Some(token), "layout changed during export");
    fs::rename(&staging, &target)?;
    Ok(json!({"file": FILE, "version": FORMAT, "lists": count, "bytes": bytes,
        "min_df": MIN_DF, "limit_bytes": cap, "layout": token.layout}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lexicon, posting::{self, Posting}, store::Store};

    #[test]
    fn clock_bounds_and_keys_include_segment_and_exact_term() {
        let mut cache = Lists::default();
        let budget = 4096;
        for i in 0..7 { cache.insert(i, "word", 7, &[i as u8; 8], budget); }
        assert!(cache.get(0, "wor").is_none());
        assert_eq!(cache.get(0, "word").unwrap().data.as_ref(), &[0; 8]);
        cache.insert(7, "word", 7, &[7; 8], budget);
        assert!(cache.get(0, "word").is_some());
        assert!(cache.get(1, "word").is_none());
        for i in 8..512 {
            cache.insert(i, &format!("word{i}"), 1, &[9; 64], budget);
            assert!(cache.bytes <= budget);
        }
        cache.insert(1000, "large", 1, &[0;1024], budget);
        assert!(cache.get(1000, "large").is_none());
    }

    #[test]
    fn cache_identity_cannot_alias_another_store_or_a_rolled_back_edit() -> Result<()> {
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let sa = Store::open(a.path(), None)?;
        let sb = Store::open(b.path(), None)?;
        let original = identity(&sa.db)?.unwrap();
        assert!(identity(&sb.db)?.unwrap() != original);
        let pending = sa.db.unchecked_transaction()?;
        pending.execute("INSERT INTO packed_segments(lo,hi,slots,tokens) VALUES(1,1,1,4)", [])?;
        assert!(identity(&pending)?.unwrap() != original);
        assert!(build(&pending).is_err());
        assert!(!a.path().join(FILE).exists());
        pending.rollback()?;
        assert!(identity(&sa.db)?.unwrap() == original);
        Ok(())
    }

    // One synthetic long split list. Keep the primary offsets external so
    // the test would fail if the sidecar needed to read position bytes.
    fn long_list(db: &Connection) -> Result<usize> {
        let n = 8192;
        let mut x = 73u32;
        let posts = (0..n).map(|doc| {
            let mut last = 0;
            let positions = (0..8).map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                last += (x >> 24) + 1;
                last
            }).collect();
            Posting { doc: doc as u32, positions }
        }).collect::<Vec<_>>();
        let data = posting::encode_ordered(&posts, &vec![4096; n])?;
        db.execute("INSERT INTO packed_segments(seg,lo,hi,slots,tokens) VALUES(7,1,8192,8192,65536)", [])?;
        let mut writer = lexicon::Builder::new(db, 7)?;
        writer.push("word", n as u32, &data)?;
        writer.finish()?;
        db.execute("UPDATE packed_segments SET blocks=1 WHERE seg=7", [])?;
        Ok(n)
    }

    #[test]
    fn mapped_export_is_bound_to_source_and_corruption_falls_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), None)?;
        let n = long_list(&store.db)?;
        let info = build(&store.db)?;
        assert_eq!(info["lists"], 1);
        assert_eq!(info["bytes"], file_bytes(dir.path())?);
        assert!(!dir.path().join(BUILD).exists());
        let token = identity(&store.db)?.unwrap();
        let reader = Store::reader(dir.path())?;
        let file = read_only(&dir.path().join(FILE))?;
        let expected = read_file(&file, token, 7, "word")?.unwrap();
        assert_eq!(posting::frequencies(&expected.data, n, None)?.len(), n);
        assert!(read_file(&file, token, 8, "word")?.is_none());
        let other = Identity { layout: token.layout ^ 1, ..token };
        assert!(read_file(&file, other, 7, "word").is_err());
        drop(file);
        {
            let tx = reader.db.unchecked_transaction()?;
            let _scope = open_with(&tx, true, true)?.unwrap();
            let mut seen = 0;
            lexicon::lookup_impacts(&tx,7,"word",false, |_,df,bytes| {
                assert_eq!(df as usize, n);
                seen = posting::frequencies(bytes,n,None)?.len();
                Ok(false)
            })?;
            assert_eq!(seen,n);
            READER.with(|cell| {
                let r = cell.borrow();
                if r.file.is_some() { assert_eq!(r.counts[4],1); }
            });
        }
        READER.with(|cell| *cell.borrow_mut() = Reader::default());
        let damaged = Connection::open(dir.path().join(FILE))?;
        damaged.execute("UPDATE impacts SET tag=zeroblob(16)", [])?;
        assert!(read_file(&damaged,token,7,"word").is_err());
        drop(damaged);
        {
            let tx = reader.db.unchecked_transaction()?;
            let _scope = open_with(&tx,false,true)?.unwrap();
            let mut seen = 0;
            lexicon::lookup_impacts(&tx,7,"word",false,|_,_,bytes| {
                seen = posting::frequencies(bytes,n,None)?.len();
                Ok(false)
            })?;
            assert_eq!(seen,n);
            READER.with(|cell| assert!(cell.borrow().file.is_none()));
        }
        store.db.execute("UPDATE packed_blocks SET data=data", [])?;
        assert!(open_file(&reader.db, identity(&reader.db)?.unwrap()).is_err());
        Ok(())
    }

    #[test]
    fn export_refuses_pressure_and_unrecognized_destinations() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), None)?;
        store.db.execute("UPDATE limits SET bytes=1024 WHERE id=1",[])?;
        assert!(build(&store.db).is_err());
        assert!(!dir.path().join(BUILD).exists());
        let target = dir.path().join(FILE);
        fs::write(&target, b"unrelated")?;
        assert!(build(&store.db).is_err());
        assert_eq!(fs::read(target)?, b"unrelated");
        Ok(())
    }
}
