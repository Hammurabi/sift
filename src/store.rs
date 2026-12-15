//! One SQLite transaction owns each document's fields, postings, vector and identity.
//! FTS and immutable segments retain positions for every indexed token.
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

#[path = "urls.rs"]
pub(crate) mod urls;
#[path = "density.rs"]
pub mod density;

pub(crate) const DB: &str = "sift.sqlite3";
const DEFAULT_BUDGET: u64 = 1_000_000_000_000;
const MIN_BUDGET: u64 = 16 * 1024 * 1024;
// The live SQLite file receives 70% of the operating budget. Its largest
// possible page number is 2^32-2. Derive the bound from that file format
// rather than choosing an arbitrary server size. It also keeps all existing
// percentage arithmetic and SQLite's signed size counters in range.
const SQLITE_PAGES: u64 = u32::MAX as u64 - 1;
const SQLITE_MAX_PAGE_SIZE: u64 = 65_536;
const MAX_BUDGET: u64 = SQLITE_PAGES * SQLITE_MAX_PAGE_SIZE * 10 / 7;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const SCHEMA: &str = include_str!("schema.sql");
const MAX_VICTIMS: usize = 8;

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Import,
    Direct,
    Live,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Document {
    pub url: String,
    pub title: String,
    #[serde(alias = "body")]
    pub text: String,
    #[serde(alias = "language")]
    pub lang: String,
    pub tier: String,
    pub description: String,
    pub timestamp: i64,
    pub quality: f64,
    pub embedding: Option<Vec<f32>>,
    /// Public, followed links from HTML or supplied explicitly in JSONL.
    pub links: Vec<String>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            url: String::new(),
            title: String::new(),
            text: String::new(),
            description: String::new(),
            lang: String::new(),
            tier: "auto".into(),
            timestamp: 0,
            quality: 0.5,
            embedding: None,
            links: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Indexed,
    Updated,
    Duplicate,
    Blocked,
    Full,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn canonical_url(raw: &str) -> Result<String> {
    ensure!(
        raw.len() <= 8192 && !raw.chars().any(char::is_control),
        "invalid URL size or characters"
    );
    let mut u = Url::parse(raw.trim()).context("invalid document URL")?;
    ensure!(
        matches!(u.scheme(), "http" | "https")
            && u.has_host()
            && u.username().is_empty()
            && u.password().is_none(),
        "expected HTTP(S) without credentials"
    );
    u.set_fragment(None);
    // Query order, case and repeated parameters can be significant.
    ensure!(u.as_str().len() <= 8192, "normalized URL too long");
    Ok(u.into())
}

fn prefix(text: &str, bytes: usize) -> &str {
    let mut n = bytes.min(text.len());
    while !text.is_char_boundary(n) {
        n -= 1;
    }
    &text[..n]
}

pub(crate) fn clean(text: &str, limit: usize) -> String {
    let text = prefix(text, limit);
    let mut result = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !result.is_empty() {
            result.push(' ');
        }
        result.push_str(word);
    }
    if result.as_bytes().contains(&0) {
        result = result.replace('\0', " ");
    }
    result
}

// Reuse only the codec workspace. Frames remain independent, including
// across stores on the same thread. A failed call drops its codec.
thread_local! {
    static ENCODER: Cell<Option<zstd::bulk::Compressor<'static>>> = const { Cell::new(None) };
    static DECODER: Cell<Option<zstd::bulk::Decompressor<'static>>> = const { Cell::new(None) };
}

pub(crate) fn pack(text: &str) -> Result<Vec<u8>> {
    ENCODER.with(|slot| {
        let mut encoder = match slot.take() {
            Some(codec) => codec,
            None => zstd::bulk::Compressor::new(3)?,
        };
        let packed = encoder.compress(text.as_bytes())?;
        slot.set(Some(encoder));
        Ok(packed)
    })
}

pub fn unpack(bytes: &[u8]) -> Result<String> {
    if bytes.is_empty() {
        return Ok(String::new());
    }
    // SIFT's bulk frames carry their exact output size. Check it before
    // allocation instead of reserving 2 MiB for a 240-byte snippet.
    let capacity = match zstd::zstd_safe::get_frame_content_size(bytes) {
        Ok(Some(n)) => {
            ensure!(n <= MAX_TEXT as u64, "oversized compressed body");
            n as usize
        }
        Ok(None) => MAX_TEXT,
        Err(_) => anyhow::bail!("invalid compressed body"),
    };
    DECODER.with(|slot| {
        let mut decoder = match slot.take() {
            Some(codec) => codec,
            None => zstd::bulk::Decompressor::new()?,
        };
        let decoded = match decoder.decompress(bytes, capacity) {
            // The header describes only the first frame of a concatenated
            // stream. Keep the original upper bound for that uncommon case.
            Err(_) if capacity < MAX_TEXT && zstd::zstd_safe::find_frame_compressed_size(bytes)
                .is_ok_and(|n| n < bytes.len()) => decoder.decompress(bytes, MAX_TEXT)?,
            result => result?,
        };
        let text = String::from_utf8(decoded)?;
        slot.set(Some(decoder));
        Ok(text)
    })
}

pub struct Store {
    pub db: Connection,
    pub dir: PathBuf,
    pub budget: u64,
    admission: crate::admission::Model,
    pub(crate) tape: Option<crate::compile15::Tape>,
}

pub(crate) fn pragma(db: &Connection, name: &str) -> Result<u64> {
    Ok(db.pragma_query_value(None, name, |r| r.get::<_, i64>(0))?.try_into()?)
}

pub(crate) fn used(db: &Connection) -> Result<u64> {
    // Cache the compiled statement, never a byte count. Each execution
    // observes changes since the previous document in the transaction.
    Ok(db.prepare_cached(
        "SELECT (page_count - freelist_count) * page_size
        FROM pragma_page_count(),pragma_freelist_count(),pragma_page_size()",
    )?.query_row([], |row| row.get::<_, i64>(0))?.try_into()?)
}

pub(crate) fn file_bytes(dir: &Path) -> Result<u64> {
    let mut bytes = 0u64;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        match dir.join(format!("{DB}{suffix}")).metadata() {
            Ok(m) => bytes = bytes.saturating_add(m.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let id=match dir.join("sift.id").symlink_metadata(){
        Ok(m) if m.is_file()=>m.len(),
        Ok(_)=>0,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>0,
        Err(e)=>return Err(e.into()),
    };
    Ok(bytes.saturating_add(id).saturating_add(crate::segments::file_bytes(dir)?)
        .saturating_add(crate::volume::reserve_bytes(dir)?)
        .saturating_add(crate::volume::building(dir)?)
        .saturating_add(crate::volume::spare_size(dir)?))
}

pub(crate) fn occupied(db: &Connection, dir: &Path) -> Result<u64> {
    Ok(file_bytes(dir)?.saturating_add(crate::atlas_feed::published_bytes(db)?))
}

/// Frontier, seed and rank writers share the same disk budget as the
/// publisher. Check after their SQL changes, before SQLite can commit
/// the batch or advance its cursor. In-memory staging has its own cap.
pub(crate) fn commit_auxiliary(tx: rusqlite::Transaction<'_>) -> Result<()> {
    if crate::draft19::dynamic(&tx)? && !crate::draft19::memory_stage(&tx)? {
        let dir = tx.path().and_then(|path| Path::new(path).parent())
            .context("cannot identify snapshot directory for budget check")?;
        crate::draft19::commit_room(&tx, dir, crate::draft19::reserved(&tx)?)?;
    }
    tx.commit()?;
    Ok(())
}

fn db_path(dir: &Path) -> Result<PathBuf> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = dir.join(format!("{DB}{suffix}"));
        if let Ok(m) = path.symlink_metadata() {
            ensure!(
                m.is_file() && !m.is_symlink(),
                "expected regular file at {}",
                path.display()
            );
        }
    }
    Ok(dir.join(DB))
}

fn configure(db: &Connection) -> Result<()> {
    db.busy_timeout(Duration::from_secs(10))?;
    db.execute_batch(&format!(
        "PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;
        PRAGMA cache_size=-{}; PRAGMA mmap_size={};",
        crate::memory::page_kib(), crate::segments::primary_mmap_bytes(),
    ))?;
    Ok(())
}

// Direct archive batches use the regular positional encoder and SQLite's
// own unicode61 tokenizer. Only the temporary term stream lives in RAM.
// The docs, posting pages and counters are published in one transaction.
// The staging tables shadow the persistent tail on this connection only.
// Seal any older tail first so that ID ranges never overlap.
fn seal_pending(db: &Connection) -> Result<()> {
    while db.query_row("SELECT pending FROM packed_state WHERE id=1", [],
                       |r| r.get::<_, i64>(0))? > 0 {
        ensure!(crate::packed::seal(db, i64::MAX)? > 0, "cannot advance direct packing");
    }
    Ok(())
}

fn begin_direct(db: &Connection) -> Result<()> {
    ensure!(!db.is_autocommit() && pragma(db, "temp_store")? == 2,
            "direct packing requires a transaction and memory staging");
    seal_pending(db)?;
    ensure!(!db.prepare("SELECT 1 FROM main.fts_docsize LIMIT 1")?.exists([])?,
            "unexpected persistent FTS tail");
    db.execute_batch(
        "CREATE VIRTUAL TABLE temp.fts USING fts5(
            body,title,url,content='',contentless_delete=1,
            tokenize='unicode61 remove_diacritics 2'
         );
         CREATE VIRTUAL TABLE temp.occurrences USING fts5vocab(temp,fts,'instance');"
    )?;
    Ok(())
}

fn finish_direct(db: &Connection) -> Result<()> {
    seal_pending(db)?;
    db.execute_batch("DROP TABLE temp.occurrences; DROP TABLE temp.fts;")?;
    ensure!(!db.prepare("SELECT 1 FROM main.fts_docsize LIMIT 1")?.exists([])?,
            "direct packing left persistent staging rows");
    Ok(())
}

impl Store {
    pub fn open(dir: &Path, budget: Option<u64>) -> Result<Self> {
        Self::open_mode(dir, budget, false)
    }

    pub fn open_compact(dir: &Path, budget: Option<u64>) -> Result<Self> {
        Self::open_mode(dir, budget, true)
    }

    fn open_mode(dir: &Path, budget: Option<u64>, compact: bool) -> Result<Self> {
        crate::live::location::recheck(dir)?;
        let feed_requested = crate::atlas_feed::requested(dir);
        let projecting = crate::atlas_feed::projecting(dir);
        let exact = crate::atlas_feed::exact_requested(dir);
        ensure!(!dir.join("tensor.sft").exists() && !dir.join("atlas.sft").exists(),
                "use a separate directory for mutable stores");
        ensure!(!dir.as_os_str().is_empty(), "directory cannot be empty");
        if let Some(n) = budget {
            ensure!(
                (MIN_BUDGET..=MAX_BUDGET).contains(&n),
                "budget must be between {MIN_BUDGET} and {MAX_BUDGET} bytes for one SQLite store"
            );
        }
        let guarded=crate::live::location::requires_existing();
        if !guarded {std::fs::create_dir_all(dir)?;}
        let dir = dir.canonicalize()?;
        let mut db = if guarded {
            Connection::open_with_flags(db_path(&dir)?,OpenFlags::SQLITE_OPEN_READ_WRITE)?
        } else {Connection::open(db_path(&dir)?)?};
        crate::live::location::recheck(&dir)?;
        configure(&db)?;
        let version = pragma(&db, "user_version")?;
        ensure!(version <= 9, "newer SIFT schema, upgrade the binary");
        let tables: i64 = db.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            tables == 0 || pragma(&db, "application_id")? == 0x53494654,
            "unrecognized database in data directory"
        );
        if tables == 0 {
            // Page size cannot be changed in WAL mode. Leave the normal
            // 4 KiB layout alone (including at 3 TB), growing it only for
            // a new store that would otherwise exhaust page numbers.
            if let Some(size) = budget {
                let current = pragma(&db, "page_size")?;
                let mut page_size = current;
                while size * 70 / 100 / page_size > SQLITE_PAGES {
                    page_size *= 2;
                }
                if page_size > current {
                    db.pragma_update(None, "page_size", i64::try_from(page_size)?)?;
                }
            }
            db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        }
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let fresh = !tx.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' LIMIT 1")?.exists([])?;
        ensure!(!compact || fresh || urls::enabled(&tx)?,
                "--compact-urls requires a new directory or a compact URL store");
        // Assigning even an unchanged user_version dirties page one.
        if tables == 0 { tx.execute_batch("PRAGMA application_id=1397311060;")?; }
        if version < 9 { tx.execute_batch("PRAGMA user_version=9;")?; }
        if fresh && projecting && !compact {
            urls::init_sampled(&tx)?;
        } else {
            tx.execute_batch(SCHEMA)?;
        }
        // Legacy stores keep their full unique index without a table rewrite.
        if fresh { tx.execute_batch(include_str!("digests.sql"))?; }
        if compact && fresh { urls::init(&tx)?; }
        // FTS5 contentless deletes leave tombstones until their segment is
        // merged. Start recycling earlier than the 6% live-pool reserve.
        if !tx.prepare("SELECT 1 FROM fts_config WHERE k='deletemerge'")?.exists([])? {
            tx.execute("INSERT INTO fts(fts,rank) VALUES('deletemerge',4)", [])?;
        }
        let has_signature: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('docs') WHERE name='signature')",
            [], |r| r.get(0))?;
        if !has_signature {
            tx.execute_batch("ALTER TABLE docs ADD COLUMN signature BLOB;")?;
        }
        density::init(&tx)?;
        crate::ranking::init(&tx)?;
        crate::vector::init(&tx)?;
        crate::crawl::init(&tx)?;
        tx.execute_batch(include_str!("counts.sql"))?;
        tx.execute_batch(include_str!("packed.sql"))?;
        crate::routing::init(&tx)?;
        tx.execute_batch(include_str!("epoch.sql"))?;
        let existing=crate::atlas_feed::enabled(&tx)?;
        crate::atlas_feed::initialize(&tx, feed_requested, projecting)?;
        if exact {
            if !existing {crate::draft19::init_exact(&tx)?;}
            ensure!(crate::draft19::exact(&tx)?,
                "--exact-phrases requires a new snapshot store and a source reimport");
        }
        crate::columns::init(&tx)?;
        let saved: Option<u64> = tx
            .query_row("SELECT bytes FROM limits WHERE id=1", [], |r| r.get::<_, i64>(0))
            .optional()?.map(u64::try_from).transpose()?;
        let size = budget.or(saved).unwrap_or(DEFAULT_BUDGET);
        ensure!(
            (MIN_BUDGET..=MAX_BUDGET).contains(&size),
            "invalid stored budget"
        );
        // Persist the bucket count so a subsequent budget change does not
        // remap old withdrawals. Allocate rows lazily, at most 256 bytes of
        // fingerprints per 128 KiB of initial budget, capped at 1 GiB.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS removal_layout(
                id INTEGER PRIMARY KEY CHECK(id=1), slots INTEGER NOT NULL CHECK(slots>0));
             CREATE TABLE IF NOT EXISTS live_removals(
                slot INTEGER PRIMARY KEY, digests BLOB NOT NULL
                CHECK(length(digests)<=256 AND length(digests)%16=0));"
        )?;
        tx.execute("INSERT OR IGNORE INTO removal_layout VALUES(1,?)",
            [i64::try_from((size / 131_072).min(4_194_304))?])?;
        let page_size = pragma(&tx, "page_size")?;
        let swap = crate::draft19::enabled(&tx)?;
        let elastic = swap && crate::draft19::dynamic(&tx)?;
        let pages = if elastic {
            // The SQL pool may borrow unused Atlas space within SQLite's
            // page-number ceiling. Every admission checks the combined peak.
            (size / page_size).min(SQLITE_PAGES)
        } else if swap {size / 2 / page_size} else {size * 70 / 100 / page_size};
        ensure!(pages <= SQLITE_PAGES,
            "budget exceeds capacity at {page_size} bytes/page. Use a new directory for larger pages");
        ensure!(
            pragma(&tx, "page_count")? <= pages,
            "existing database exceeds requested live pool"
        );
        // Confirm that SQLite accepted the limit before persisting a
        // resize. An engine built with a lower ceiling can clamp it.
        let applied = tx.query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| r.get::<_,i64>(0))? as u64;
        ensure!(applied == pages, "SQLite only accepted {applied} of {pages} requested pages");
        if saved != Some(size) {
            if swap && saved.is_some() {
                ensure!(crate::draft19::reserved(&tx)?==0 && (elastic || file_bytes(&dir)?<=size/2),
                    "draft workspace in use or too large to resize");
            }
            ensure!(crate::atlas_feed::published_bytes(&tx)? <= if elastic {size} else if swap {size/2} else {size/5},
                    "existing Atlas publications exceed requested slot budget");
            tx.execute(
                "INSERT OR REPLACE INTO limits(id,bytes) VALUES (1,?)",
                [i64::try_from(size)?],
            )?;
            if elastic {crate::draft19::commit_room(&tx,&dir,0)?;}
        }
        tx.commit()?;
        if elastic {
            // Do not write uncommitted frames ahead of the budget check.
            db.execute_batch("PRAGMA cache_spill=OFF;")?;
        }
        let journal = (size / 50).min(64 * 1024 * 1024);
        let checkpoint = (journal / page_size).max(16);
        db.execute_batch(&format!(
            "PRAGMA journal_size_limit={journal};
            PRAGMA wal_autocheckpoint={checkpoint};"
        ))?;
        Ok(Self {
            db,
            dir,
            budget: size,
            admission: Default::default(),
            tape: None,
        })
    }

    /// Clone the initialized schema, settings and any URL restrictions. The
    /// staging connection has no file backing. Keep the regular writer and
    /// its checks, including duplicate handling and the SQLite ID sequence.
    pub(crate) fn ram_stage(&self, limit: u64) -> Result<Self> {
        use rusqlite::backup::{Backup, StepResult};
        let source = self.db.unchecked_transaction()?;
        let page_size = pragma(&source, "page_size")?;
        let pages = limit / page_size;
        ensure!(pragma(&source, "page_count")? <= pages, "schema exceeds RAM staging budget");
        let mut db = Connection::open_in_memory()?;
        db.pragma_update(None, "page_size", i64::try_from(page_size)?)?;
        {
            let copy = Backup::new(&source, &mut db)?;
            ensure!(matches!(copy.step(-1)?, StepResult::Done), "RAM staging copy busy");
        }
        source.commit()?;
        configure(&db)?;
        db.execute_batch("PRAGMA journal_mode=MEMORY;")?;
        let applied = db.query_row(&format!("PRAGMA max_page_count={pages}"), [],
                                   |r| r.get::<_, i64>(0))?;
        ensure!(u64::try_from(applied)? == pages, "cannot bound RAM staging pages");
        Ok(Self { db, dir:self.dir.clone(), budget:self.budget, admission:Default::default(), tape:None })
    }

    /// Reopen an initialized snapshot writer without replaying migrations
    /// on every edit. Older and non-snapshot stores use the normal path.
    pub(crate) fn publisher(dir: &Path) -> Result<Self> {
        ensure!(!dir.join("tensor.sft").exists() && !dir.join("atlas.sft").exists(),
                "use a separate directory for mutable stores");
        let path=dir.canonicalize()?;
        let db=Connection::open_with_flags(db_path(&path)?,OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        configure(&db)?;
        if pragma(&db,"application_id")?!=0x53494654 || pragma(&db,"user_version")?!=9
            || !crate::draft19::dynamic(&db)?
            || db.pragma_query_value(None,"journal_mode",|r|r.get::<_,String>(0))? != "wal" {
            drop(db);
            return Self::open(dir,None);
        }
        ensure!(crate::draft19::enabled(&db)? && db.prepare(
            "SELECT 1 FROM atlas_feed_meta WHERE id=1 AND version IN (4,5)")?.exists([])?,
            "incomplete or unsupported snapshot store");
        let budget=u64::try_from(db.query_row("SELECT bytes FROM limits WHERE id=1",
            [],|r|r.get::<_,i64>(0))?)?;
        ensure!((MIN_BUDGET..=MAX_BUDGET).contains(&budget),"invalid stored budget");
        let page=pragma(&db,"page_size")?;
        let pages=(budget/page).min(SQLITE_PAGES);
        let journal=(budget/50).min(64<<20);
        let checkpoint=(journal/page).max(16);
        let applied=db.query_row(&format!("PRAGMA max_page_count={pages}"),[],|r|r.get::<_,i64>(0))?;
        ensure!(applied==pages as i64,"invalid SQLite capacity for snapshot");
        db.execute_batch(&format!("PRAGMA cache_spill=OFF; PRAGMA synchronous=FULL;
            PRAGMA journal_size_limit={journal}; PRAGMA wal_autocheckpoint={checkpoint};"))?;
        Ok(Self{db,dir:path,budget,admission:Default::default(),tape:None})
    }

    pub fn reader(dir: &Path) -> Result<Self> {
        let dir = dir.canonicalize()?;
        let db = Connection::open_with_flags(db_path(&dir)?, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure(&db)?;
        ensure!(
            pragma(&db, "application_id")? == 0x53494654
                && matches!(pragma(&db, "user_version")?, 1..=9),
            "expected a SIFT data directory"
        );
        db.execute_batch("PRAGMA query_only=ON")?;
        let budget = db.query_row("SELECT bytes FROM limits WHERE id=1", [], |r| r.get::<_, i64>(0))?.try_into()?;
        ensure!((MIN_BUDGET..=MAX_BUDGET).contains(&budget), "invalid stored budget");
        Ok(Self { db, dir, budget, admission: Default::default(), tape: None })
    }

    /// Upper bound for an incremental build. The caller counts all files
    /// under atlas-live (published, staging and unreferenced generations).
    /// Leave room for the live database to grow, even on a fresh store.
    pub fn atlas_available(&self, accounted: u64) -> Result<u64> {
        if crate::draft19::dynamic(&self.db)? {
            let charged=crate::atlas_feed::published_bytes(&self.db)?
                .saturating_add(crate::draft19::reserved(&self.db)?);
            return Ok(crate::draft19::dynamic_room(&self.db,&self.dir,self.budget)?
                .saturating_sub(accounted.saturating_sub(charged)));
        }
        if crate::draft19::enabled(&self.db)? {
            return Ok((self.budget/2).saturating_sub(file_bytes(&self.dir)?));
        }
        let charged = accounted.max(crate::atlas_feed::published_bytes(&self.db)?);
        let headroom = (self.budget * 9 / 10).saturating_sub(file_bytes(&self.dir)?);
        Ok(headroom.min(self.budget / 5).saturating_sub(charged))
    }

    pub fn stats(&self) -> Result<Value> {
        // Read counters and the segment directory from a common generation.
        let _snapshot=if self.db.is_autocommit() {Some(self.db.unchecked_transaction()?)} else {None};
        let [full, passage, compact, blocked, queue, vectors, evictions] = self.db.query_row(
            "SELECT n_full,n_passage,n_compact,n_blocked,n_queue,
                    COALESCE((SELECT population FROM vector_meta WHERE singleton=1),0),
                    (SELECT evicted FROM counters WHERE id=1)
               FROM live_counts WHERE id=1",
            [],
            |r| -> rusqlite::Result<[i64; 7]> {
                Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?])
            },
        ).context("run init once to upgrade an older store")?;
        let live = used(&self.db)?;
        let atlas_bytes = crate::atlas_feed::published_bytes(&self.db)?;
        // The ordinary triggers count the mutable draft only. Published
        // rows have moved into Atlas and retain their own live population.
        let mut tiers=json!({"full":full, "passage":passage, "compact":compact});
        let mut documents=full + passage + compact;
        if crate::draft19::enabled(&self.db)? {
            let archived=crate::draft_keys::count(&self.db)?;
            documents+=i64::try_from(archived)?;
            tiers["snapshot"]=json!(archived);
        }
        let limit=if crate::draft19::dynamic(&self.db)? {
            self.budget.saturating_sub(atlas_bytes).saturating_sub(crate::draft19::reserved(&self.db)?)
                .min(SQLITE_PAGES*pragma(&self.db,"page_size")?)
        } else if crate::draft19::enabled(&self.db)? {self.budget/2} else {self.budget*70/100};
        Ok(json!({
            "index":crate::packed::stats(&self.db)?,
            "density":density::stats(&self.db, live, (full + passage + compact) as u64)?,
            "compact_urls":urls::enabled(&self.db)?,
            "atlas_feed":crate::atlas_feed::enabled(&self.db)?,
            "memory":crate::memory::report(),
            "documents":documents, "bytes":file_bytes(&self.dir)?.saturating_add(atlas_bytes),
            "atlas_published_bytes":atlas_bytes,
            "atlas":crate::atlas_feed::status(&self.db)?,
            "tiers":tiers,
            "vector_index":crate::vector::status(&self.db)?,
            "vectors":vectors, "budget_bytes":self.budget,
            "database_limit_bytes":limit,
            "database_used_bytes":live, "blocked":blocked,
            "queue":queue, "evictions":evictions,
            "volume":crate::volume::report(&self.dir),
            "runtime":crate::runtime::status(&self.db)?
        }))
    }

    /// Return the canonical URL, title and retained display text for a live ID.
    /// A passage or compact record may contain only an excerpt or summary.
    pub fn retained(&self, id: i64) -> Result<(String, String, String)> {
        let db = &self.db;
        let _snapshot = if db.is_autocommit() { Some(db.unchecked_transaction()?) } else { None };
        let mut query = db.prepare_cached(&urls::expand(db,
            "SELECT d.url,title,body,description FROM docs d WHERE id=?")?)?;
        let mut rows = query.query([id])?;
        let row = rows.next()?.context("document is not indexed")?;
        let url: String = row.get(0)?;
        let packed = row.get_ref(2)?.as_blob()?;
        let (title, text) = if packed.is_empty() {
            (row.get(1)?, row.get(3)?)
        } else {
            crate::columns::Reader::default().decode(
                db, id, packed, row.get_ref(1)?.as_str()?, &url)?
        };
        Ok((url, title, text))
    }

    pub fn put(&mut self, d: Document) -> Result<Outcome> {
        Ok(self.put_batch(vec![d])?[0])
    }

    /// Physical pressure includes WAL held open by readers. The admission
    /// threshold inside the main file is deliberately a separate decision.
    pub fn pressured(&self) -> Result<bool> {
        if !crate::draft19::memory_stage(&self.db)? && (crate::volume::room(&self.dir)?==0 ||
                crate::volume::wal_high(&self.dir)?) {return Ok(true);}
        if crate::draft19::enabled(&self.db)? {
            let room=crate::draft19::writer_pool(&self.db,&self.dir,self.budget)?;
            return Ok(!crate::draft19::memory_stage(&self.db)? && file_bytes(&self.dir)? >= room);
        }
        Ok(occupied(&self.db, &self.dir)? > self.budget * 9 / 10)
    }

    /// Try to recover space without deleting any documents. The caller must
    /// recheck pressure: a busy reader may have prevented WAL truncation.
    /// Returns physical bytes reclaimed, capped by the platform's usize.
    pub fn relieve_pressure(&mut self) -> Result<usize> {
        if crate::volume::room(&self.dir)?==0 {return Ok(0);}
        let before = occupied(&self.db, &self.dir)?;
        if self.pressured()? {
            self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
            if self.pressured()? {
                return Ok(0);
            }
        }
        if used(&self.db)? >= self.budget * 70 / 100 * 94 / 100 {
            self.db.execute_batch(
                "INSERT INTO fts(fts,rank) VALUES('merge',64);
                 PRAGMA incremental_vacuum(64);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )?;
        }
        Ok(usize::try_from(before.saturating_sub(occupied(&self.db, &self.dir)?))
            .unwrap_or(usize::MAX))
    }

    /// Manual imports retain their stop-on-full contract.
    pub fn put_batch(&mut self, docs: Vec<Document>) -> Result<Vec<Outcome>> {
        self.write_batch(docs, false, Source::Import)
    }

    /// Continuous writers skip individual Full decisions and keep going.
    /// Real disk exhaustion or a pinned WAL is an error, so the caller can
    /// pause work and retry without advancing its checkpoint.
    pub fn admit_batch(&mut self, docs: Vec<Document>) -> Result<Vec<Outcome>> {
        self.write_batch(docs, true, Source::Import)
    }

    pub fn put_direct_batch(&mut self, docs: Vec<Document>) -> Result<Vec<Outcome>> {
        self.write_batch(docs, false, Source::Direct)
    }

    pub(crate) fn admit_direct_batch(&mut self, docs: Vec<Document>) -> Result<Vec<Outcome>> {
        self.write_batch(docs, true, Source::Direct)
    }

    pub(crate) fn put_live_batch(&mut self, docs: Vec<Document>) -> Result<Vec<Outcome>> {
        self.write_batch(docs, true, Source::Live)
    }

    /// Only a permitted live fetch may supersede a live withdrawal.
    pub(crate) fn put_live(&mut self, doc: Document, continuous: bool) -> Result<Outcome> {
        Ok(self.write_batch(vec![doc], continuous, Source::Live)?[0])
    }

    fn write_batch(&mut self, mut docs: Vec<Document>, continuous: bool,
                   source: Source) -> Result<Vec<Outcome>> {
        let n = docs.len();
        if n == 0 {
            return Ok(vec![]);
        }
        if self.pressured()? {
            self.relieve_pressure()?;
            if self.pressured()? {
                ensure!(!continuous, "storage pressure persists after WAL checkpoint");
                return Ok(vec![Outcome::Full; n]);
            }
        }
        // Keep all network requests outside the SQLite write transaction.
        let embed = std::env::var_os("SIFT_EMBED_URL").is_some();
        for d in &mut docs {
            d.url = canonical_url(&d.url)?;
            ensure!(
                d.text.len() <= MAX_TEXT && !d.text.trim().is_empty(),
                "empty or oversized body"
            );
            ensure!(
                d.quality.is_finite() && (0.0..=1.0).contains(&d.quality),
                "quality outside [0,1]"
            );
            ensure!(
                matches!(
                    d.tier.as_str(),
                    "auto" | "" | "compact" | "passage" | "full"
                ),
                "unknown tier"
            );
            d.title = clean(&d.title, 1024);
            if source == Source::Live {
                density::auto_quality(d);
            }
            if d.title.is_empty() {
                d.title = clean(&d.text, 120);
            }
            d.lang = clean(&d.lang, 24).to_lowercase();
            d.description = clean(&d.description, 1024);
            if d.timestamp <= 0 {
                d.timestamp = now();
            }
            if d.embedding.is_none()
                && embed
                && crate::vector::should_embed(d.quality)?
                && !blocked(&self.db, &d.url)?
                && (source == Source::Live || !withdrawal(&self.db, &d.url, Marker::Check)?)
                && !self
                    .db
                    .prepare_cached(concat!("SELECT 1 FROM docs WHERE ",
                        urls::predicate!("?1"), " AND timestamp>?2"))?
                    .exists(params![urls::key(&self.db, &d.url, false)?, d.timestamp])?
            {
                d.embedding =
                    crate::vector::embed_document(&d.title, &d.text)?;
            }
        }
        let swap=crate::draft19::enabled(&self.db)?;
        let result = (|| -> Result<Vec<Outcome>> {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            // A lengthy embedding request may have overlapped another writer.
            // Recheck under SQLite's writer lock before changing any pages.
            let current: i64 = tx.query_row("SELECT bytes FROM limits WHERE id=1", [], |r| r.get(0))?;
            ensure!(current == self.budget as i64, "storage budget changed; reopen store");
            let pool=if swap {
                let room=crate::draft19::writer_pool(&tx,&self.dir,self.budget)?;
                ensure!(crate::draft19::memory_stage(&tx)? || file_bytes(&self.dir)?<room,
                    "draft space reserved for publication");
                room
            } else {
                if continuous {
                    ensure!(occupied(&tx, &self.dir)? <= self.budget * 9 / 10, "storage pressure before commit");
                }
                self.budget*70/100
            };
            let mut output = Vec::with_capacity(n);
            let mut input = 0u64;
            let mut samples = Vec::new();
            let mut display = crate::columns::Batch::for_docs(&docs);
            // Recheck inside every writer transaction. Another process can
            // enable the feed on an empty store while this handle is open.
            let feed = crate::atlas_feed::enabled(&tx)?;
            let unified=feed && crate::atlas_feed::unified(&tx)?;
            if source == Source::Direct && !unified { begin_direct(&tx)?; }
            for d in docs {
                if source != Source::Live && withdrawal(&tx, &d.url, Marker::Check)? {
                    output.push(Outcome::Blocked);
                    continue;
                }
                let live_url = (source == Source::Live).then(|| d.url.clone());
                let sample=crate::admission::Sample::new(&d.text);
                let bytes = (d.url.len() + d.title.len() + d.text.len()) as u64;
                let replay = self.tape.as_ref().map(|_| d.clone());
                let outcome=write_weighted(&tx,d,pool,self.admission.value(&sample),&mut display,density::policy(),feed,unified)?;
                if outcome==Outcome::Indexed {samples.push(sample);}
                if matches!(outcome, Outcome::Indexed | Outcome::Updated) {
                    if let (Some(tape), Some(doc)) = (&mut self.tape, replay) {
                        let id = tx.prepare_cached(concat!("SELECT id FROM docs WHERE ",
                            urls::predicate!("?1")))?
                            .query_row([urls::key(&tx,&doc.url,false)?], |r|r.get::<_,u32>(0))?;
                        tape.push(id,&doc)?;
                    }
                    input += bytes;
                    if let Some(url) = live_url {
                        withdrawal(&tx, &url, Marker::Clear)?;
                    }
                }
                output.push(outcome);
            }
            display.finish(&tx)?;
            if source == Source::Direct && !unified { finish_direct(&tx)?; }
            crate::vector::maintain(&tx)?;
            if swap {
                if crate::draft19::dynamic(&tx)? {
                    if !crate::draft19::memory_stage(&tx)? {
                        crate::draft19::commit_room(&tx,&self.dir,crate::draft19::reserved(&tx)?)?;
                    }
                } else {
                    ensure!(file_bytes(&self.dir)?.max(used(&tx)?)<=pool,"batch would consume the draft reserve");
                }
            }
            tx.commit()?;
            crate::wear::account_input(input);
            // Failed batches and duplicate captures never train the model.
            for sample in samples {self.admission.learn(sample);}
            Ok(output)
        })();
        // SQLITE_FULL rolls the batch back. A smaller import can resume at a record boundary.
        if let Err(e) = &result {
            if let Some(rusqlite::Error::SqliteFailure(code, _)) =
                e.downcast_ref::<rusqlite::Error>()
            {
                if !continuous && code.code == rusqlite::ErrorCode::DiskFull {
                    return Ok(vec![Outcome::Full; n]);
                }
            }
        }
        // Sealing is independent maintenance. An error here must never
        // turn an already committed batch into a reported write failure.
        if result.is_ok() && !self.pressured().unwrap_or(true) {
            if let Err(e)=crate::packed::maybe_seal(&self.db) {
                eprintln!("Packing deferred, writable index intact: {e:#}");
            }
        }
        result
    }

    /// Record an authoritative withdrawal even if the archive worker has
    /// not yet reached the URL. A manual block remains a separate policy.
    pub fn remove(&mut self, url: &str) -> Result<bool> {
        let url = canonical_url(url)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        withdrawal(&tx, &url, Marker::Record)?;
        let n = purge(&tx, &url)?;
        crate::vector::maintain(&tx)?;
        if crate::draft19::dynamic(&tx)? {
            crate::draft19::commit_room(&tx,&self.dir,crate::draft19::reserved(&tx)?)?;
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn block(&mut self, url: &str) -> Result<bool> {
        let url = canonical_url(url)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO blocked(url) VALUES(?)", [&url])?;
        tx.execute("DELETE FROM skim_queue WHERE url=?", [&url])?;
        let removed = purge(&tx, &url)?;
        crate::vector::maintain(&tx)?;
        if crate::draft19::dynamic(&tx)? {
            crate::draft19::commit_room(&tx,&self.dir,crate::draft19::reserved(&tx)?)?;
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn check(&self) -> Result<()> {
        self.check_with_report().map(|_|())
    }

    pub fn check_with_report(&self) -> Result<Value> {
        let msg: String = self
            .db
            .query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        ensure!(msg == "ok", "{msg}");
        self.db
            .execute("INSERT INTO fts(fts) VALUES('integrity-check')", [])?;
        for sql in [
            "SELECT 1 FROM pragma_foreign_key_check LIMIT 1",
            "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM live_counts WHERE id=1
                AND n_full=(SELECT count(*) FROM docs WHERE tier='full')
                AND n_passage=(SELECT count(*) FROM docs WHERE tier='passage')
                AND n_compact=(SELECT count(*) FROM docs WHERE tier='compact')
                AND n_blocked=(SELECT count(*) FROM blocked)
                AND n_queue=(SELECT count(*) FROM skim_queue))",
            "SELECT 1 WHERE (SELECT count(*) FROM vector_codes) <> COALESCE((SELECT population FROM vector_meta),0)",
            crate::vector::CHECK_SQL,

        ] {
            ensure!(!self.db.prepare(sql)?.exists([])?,"integrity failure: {sql}");
        }
        let tx=self.db.unchecked_transaction()?;
        urls::check(&tx)?;
        crate::atlas_feed::check(&tx)?;
        let report=if crate::draft19::enabled(&tx)? {
            crate::draft19::check(&tx,&self.dir)?
        } else {
            crate::live::check(&tx,&self.dir)?;
            json!({"integrity":"ok"})
        };
        density::check(&tx)?;
        crate::vector::check(&tx)?;
        crate::ranking::check(&tx)?;
        ensure!(!tx.prepare(&urls::expand(&tx,
            "SELECT 1 FROM docs d JOIN blocked b ON d.url=b.url LIMIT 1")?)?.exists([])?,
            "blocked document indexed");
        crate::packed::check(&tx)?;
        {
            let mut display = crate::columns::Reader::default();
            let mut stmt=tx.prepare(&urls::expand(&tx,
                "SELECT body,title,d.url,id FROM docs d WHERE length(body)>0")?)?;
            let mut rows=stmt.query([])?;
            while let Some(row)=rows.next()? {
                display.decode(&tx, row.get(3)?, row.get_ref(0)?.as_blob()?,row.get_ref(1)?.as_str()?,
                    row.get_ref(2)?.as_str()?).context("invalid document display text")?;
            }
            display.verify(&tx)?;
        }
        tx.commit()?;
        Ok(report)
    }

    pub fn pack(&self) -> Result<Value> {
        ensure!(!self.pressured()?, "checkpoint or free space before packing");
        let result = crate::packed::pack_checked(&self.db,|| self.pressured())?;
        crate::vector::seal(&self.db)?;
        Ok(result)
    }

    pub fn frequent_terms(&self) -> Result<Vec<String>> {
        let mut terms=crate::packed::vocabulary(&self.db,"",10000)?;
        terms.retain(|(t,_)|t.chars().count()>2);
        terms.sort_unstable_by(|a,b|b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        Ok(terms.into_iter().take(16).map(|v|v.0).collect())
    }

    pub fn maintain(&self) -> Result<()> {
        if !self.pressured()? { crate::packed::maintain(&self.db)?; }
        // Auto-merge handles the writable tail. Reuse free pages while
        // crawling instead of moving them to truncate and regrowing tomorrow.
        // Explicit pack and pressure recovery still reclaim disk space.
        if self.pressured()? {
            self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        } else {
            self.db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
        }
        Ok(())
    }
}

pub(crate) fn archive_excluded(db:&Connection,url:&str)->Result<bool> {
    Ok(blocked(db,url)? || withdrawal(db,url,Marker::Check)?)
}

fn blocked(db: &Connection, url: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM blocked WHERE url=?")?
        .exists([url])?)
}

enum Marker {
    Check,
    Record,
    Clear,
}

// Both mutations run inside the same writer transaction as the associated
// document change. Store no URL, timestamp, or publisher content here. The
// marker overrides even an undated archive capture assigned today's date.
fn withdrawal(db: &Connection, url: &str, action: Marker) -> Result<bool> {
    let hash = blake3::hash(url.as_bytes());
    let index = i64::from_le_bytes(hash.as_bytes()[..8].try_into()?) & i64::MAX;
    let key = &hash.as_bytes()[8..24];
    let (slot, keys): (i64, Option<Vec<u8>>) = db.prepare_cached(
        "SELECT ?1 % slots, digests FROM removal_layout
         LEFT JOIN live_removals ON slot=(?1 % slots) WHERE id=1"
    )?.query_row([index], |r| Ok((r.get(0)?, r.get(1)?)))?;
    // An empty *stored* bucket is saturated. Never evict a publisher's
    // withdrawal to admit another. These URLs require live verification.
    if keys.as_ref().is_some_and(Vec::is_empty) {
        return Ok(true);
    }
    let mut keys = keys.unwrap_or_default();
    let found = keys.chunks_exact(16).position(|k| k == key);
    match (action, found) {
        (Marker::Record, None) => {
            if keys.len() == 256 { keys.clear(); } else { keys.extend_from_slice(key); }
        }
        (Marker::Clear, Some(i)) => {
            keys.drain(i * 16..(i + 1) * 16);
            if keys.is_empty() {
                db.prepare_cached("DELETE FROM live_removals WHERE slot=?")?.execute([slot])?;
                return Ok(true);
            }
        }
        _ => return Ok(found.is_some()),
    }
    db.prepare_cached(
        "INSERT INTO live_removals VALUES(?,?)
         ON CONFLICT(slot) DO UPDATE SET digests=excluded.digests"
    )?.execute(params![slot, keys])?;
    Ok(found.is_some())
}

fn purge(db: &Connection, url: &str) -> Result<bool> {
    let retired=crate::draft19::enabled(db)? && crate::draft_keys::retire(db,url)?;
    let key = urls::key(db, url, false)?;
    let url = key.as_ref();
    crate::columns::forget(db, url)?;
    db.prepare_cached(concat!("DELETE FROM fts WHERE rowid=(SELECT id FROM docs WHERE ",
        urls::predicate!("?1"), ")"))?
        .execute([url])?;
    Ok(db.prepare_cached(concat!("DELETE FROM docs WHERE ", urls::predicate!("?1")))?
        .execute([url])? != 0 || retired)
}

// A capture time alone must not invalidate every term position or graph edge.
// Length-prefixed fields allow arbitrary user text, including embedded NULs.
fn signature(d: &Document, policy: Option<density::Policy>) -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    h.update(&d.quality.to_bits().to_le_bytes());
    if matches!(d.tier.as_str(), "" | "auto") {
        if let Some(p) = policy {
            if p.impact {
                density::impact_signature(&mut h);
            } else if p.balanced {
                h.update(b"balanced-v1");
            } else {
                h.update(b"discovery-v1");
            }
            h.update(&p.target.to_le_bytes());
            h.update(&[p.premium_percent]);
        }
        if let Some(bytes) = crate::memory::display_budget() {
            h.update(b"display-v2");
            h.update(&bytes.to_le_bytes());
        }
    }
    let fields = [&d.title, &d.lang, &d.tier, &d.description, &d.text];
    for s in fields.into_iter().chain(d.links.iter()) {
        h.update(&(s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    }
    h.update(&(d.links.len() as u64).to_le_bytes());
    if let Some(v) = &d.embedding {
        h.update(&(v.len() as u64).to_le_bytes());
        for value in v {
            h.update(&value.to_bits().to_le_bytes());
        }
        h.update(std::env::var("SIFT_EMBED_MODEL").unwrap_or_default().as_bytes());
        crate::vector::signature(&mut h);
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

// Plan the whole replacement before deleting anything. Estimates account for
// the candidate's size and credit a prior version of its own document. A
// larger page must beat the aggregate value of all other pages displaced.
fn make_room(
    db: &Connection,
    previous: Option<(i64, i64, i64)>,
    size: u64,
    quality: f64,
    pool: u64,
) -> Result<bool> {
    let target = pool * 94 / 100;
    let (own_id, credit) = previous.map_or((0, 0), |(id, _, bytes)| (id, bytes.max(0) as u64));
    let growth = size.saturating_sub(credit);
    if growth == 0 {
        return Ok(true);
    }
    let mut needed = growth.saturating_sub(target.saturating_sub(used(db)?));
    if needed == 0 {
        return Ok(true);
    }
    if size > target {
        return Ok(false);
    }
    let value = quality + 0.05;
    let utility = value / (size as f64).sqrt();
    let mut victims = Vec::new();
    let mut cost = 0.0;
    {
        let mut query = db.prepare_cached(
            // Re-rank only the bottom of the existing eviction index. A
            // high-authority page or one with strong SEO earns protection
            // even if these scores changed since the page was admitted.
            "SELECT v.url,
                v.utility*(1.0+0.35*coalesce(r.pagerank,0)+0.10*coalesce(r.seo,0)) AS adjusted,
                v.size,v.quality
             FROM (SELECT id,url,size,quality,utility,timestamp FROM docs
                   WHERE id<>?1 ORDER BY utility,timestamp LIMIT ?2*4) v
             LEFT JOIN ranks r ON r.id=v.id
             ORDER BY adjusted,v.timestamp,v.id LIMIT ?2",
        )?;
        let mut rows = query.query(params![own_id, MAX_VICTIMS as i64])?;
        while needed > 0 {
            let Some(row) = rows.next()? else { return Ok(false) };
            let score: f64 = row.get(1)?;
            cost += row.get::<_, f64>(3)? + 0.05;
            if score * 1.05 >= utility || (!victims.is_empty() && cost * 1.05 >= value) {
                return Ok(false);
            }
            needed = needed.saturating_sub(row.get::<_, i64>(2)?.max(0) as u64);
            victims.push(row.get::<_, String>(0)?);
        }
    }
    for url in &victims {
        ensure!(purge(db, url)?, "replacement victim disappeared");
    }
    db.execute(
        "UPDATE counters SET evicted=evicted+? WHERE id=1",
        [victims.len() as i64],
    )?;
    Ok(true)
}

#[cfg(test)]
fn write_doc(db:&Connection,d:Document,pool:u64)->Result<Outcome> {
    let mut batch=crate::columns::Batch::default();
    let result=write_weighted(db,d,pool,1.0,&mut batch,None,crate::atlas_feed::enabled(db)?,crate::atlas_feed::unified(db)?)?;
    batch.finish(db)?;
    Ok(result)
}

// A direct title can be longer than a derived title, so measure both
// columns. Use the same encoded bytes for admission and writing. Shared
// frames can reduce the eventual cost further, after the batch closes.
type Display<'a> = (&'a str, &'a str, &'a str, Vec<u8>);

// A short passage is evidence only if its last word is complete. Do not
// claim a body prefix for a single token longer than the available space.
fn whole_words(text: &str, limit: usize) -> Option<&str> {
    let span = prefix(text, limit);
    if text[span.len()..].chars().next().is_none_or(char::is_whitespace) {
        return Some(span);
    }
    span.rsplit_once(char::is_whitespace).map(|(complete, _)| complete)
        .filter(|s| !s.is_empty())
}

fn choose_display(d: &Document, novelty: f64, target: Option<u32>) -> Result<Display<'_>> {
    let encode = |tier: &'static str| -> Result<Display<'_>> {
        let kept = match tier {
            "full" => d.text.as_str(),
            "passage" => prefix(&d.text, 1536),
            _ if d.description.is_empty() => prefix(&d.text, 240),
            _ => prefix(&d.description, 240),
        };
        let (title, frame) = crate::columns::encode(kept, &d.title, &d.url)?;
        Ok((tier, kept, title, frame))
    };
    match d.tier.as_str() {
        "full" => return encode("full"),
        "passage" => return encode("passage"),
        "compact" => return encode("compact"),
        _ => {}
    }
    let Some(bytes) = target else {
        return encode(if d.text.len() <= 1024 || d.quality >= 0.8 { "full" }
            else if d.quality >= 0.45 { "passage" } else { "compact" });
    };
    let allowance = (f64::from(bytes) * (0.5 + d.quality) * novelty) as usize;
    let cost = |x: &Display<'_>| x.2.len() + x.3.len();
    let mut best = encode("full")?;
    if cost(&best) <= allowance { return Ok(best); }
    let mut sample_cost = cost(&best);
    if d.text.len() > 1536 {
        let passage = encode("passage")?;
        sample_cost = cost(&passage);
        if sample_cost <= allowance { return Ok(passage); }
        if sample_cost < cost(&best) { best = passage; }
    }

    // Estimate one shorter window from the measured byte price. The
    // second probe covers fixed title and codec costs on very tight budgets.
    let span = d.text.len().min(1536);
    let estimate = ((span as f64 * 0.80 * allowance as f64 / sample_cost.max(1) as f64)
        as usize).clamp(240, 1280);
    for limit in [estimate, 240].into_iter().take(if estimate == 240 { 1 } else { 2 }) {
        if limit >= span { continue; }
        let Some(text) = whole_words(&d.text, limit) else { continue };
        if text.len() < 96 || text == best.1 { continue; }
        let (title, frame) = crate::columns::encode(text, &d.title, &d.url)?;
        let candidate = ("passage", text, title, frame);
        if cost(&candidate) <= allowance { return Ok(candidate); }
        if cost(&candidate) < cost(&best) { best = candidate; }
    }
    // A body prefix with known boundaries can support verbatim evidence.
    // An unmarked compact row could be a publisher summary. Keep the
    // original tier on a short body instead of losing that distinction.
    if d.description.is_empty() && best.1.len() <= 240 { return Ok(best); }
    let compact = encode("compact")?;
    Ok(if cost(&compact) < cost(&best) { compact } else { best })
}

#[test]
fn measured_display_prices_repetition_and_respects_explicit_tiers() -> Result<()> {
    let mut d = Document { text: "solar ".repeat(800), ..Default::default() };
    assert_eq!(choose_display(&d, 1.0, None)?.0, "passage");
    assert_eq!(choose_display(&d, 1.0, Some(256))?.0, "full");
    d.text = (0..2000).map(|i| format!("record{i} ")).collect::<String>();
    let small = choose_display(&d, 1.0, Some(64))?;
    assert_eq!(small.0, "passage");
    assert!(d.text[small.1.len()..].starts_with(' '));
    assert_eq!(whole_words("بغداد الطاقة", 13), Some("بغداد"));
    assert_eq!(whole_words("بغداد الطاقة", 10), Some("بغداد"));
    assert_eq!(whole_words("الطاقة", 6), None);
    let medium = choose_display(&d, 1.0, Some(256))?;
    assert_eq!(medium.0, "passage");
    assert!(medium.1.len() >= small.1.len());
    assert!(medium.1.len() <= 1536);
    assert!(small.1.len() <= 240);
    assert_eq!(choose_display(&d, 1.0, Some(30_000))?.0, "full");
    d.tier = "passage".into();
    assert_eq!(choose_display(&d, 1.0, Some(64))?.1.len(), 1536);
    Ok(())
}

fn write_weighted(db: &Connection, d: Document, pool: u64, novelty:f64,
                  display: &mut crate::columns::Batch, policy: Option<density::Policy>,
                  feed: bool, unified:bool) -> Result<Outcome> {
    if blocked(db, &d.url)? {
        return Ok(Outcome::Blocked);
    }
    let old: Option<(i64, i64, i64)> = db
        .prepare_cached(concat!("SELECT id,timestamp,size FROM docs WHERE ", urls::predicate!("?1")))?
        .query_row([urls::key(db, &d.url, false)?], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let draft=unified && crate::draft19::enabled(db)?;
    let archived=if draft {crate::draft_keys::url(db,&d.url)?} else {None};
    ensure!(old.is_none() || archived.is_none(), "multiple live records for the same URL");
    if old.is_some_and(|(_, t, _)| t > d.timestamp) ||
       archived.is_some_and(|(_,t)|t>d.timestamp) {
        return Ok(Outcome::Duplicate);
    }
    let policy = policy.filter(|_| matches!(d.tier.as_str(), "" | "auto"));
    let stamp = signature(&d, policy);
    if let Some((id, ts, _)) = old {
        if db.prepare_cached("SELECT 1 FROM docs WHERE id=? AND signature=?")?
            .exists(params![id, &stamp[..]])? {
            if ts != d.timestamp {
                db.prepare_cached("UPDATE docs SET timestamp=? WHERE id=?")?
                    .execute(params![d.timestamp,id])?;
                // A sealed record's timestamp is a score signal only. Its
                // original term vector must never be rebuilt from a prefix.
                if feed && !db.prepare_cached("SELECT 1 FROM docs WHERE id=? AND body=x'ee'")?.exists([id])? {
                    crate::atlas_feed::save(db, id, &crate::atlas_source::retime(db,id,&d)?)?;
                }
            }
            return Ok(Outcome::Updated);
        }
    }
    let mut hash = blake3::Hasher::new();
    for w in d.text.split_whitespace() {
        hash.update(w.as_bytes());
        hash.update(&[0]);
    }
    let digest = hash.finalize();
    let other: Option<i64> = db
        .prepare_cached("SELECT id FROM docs WHERE substr(digest,1,8)=substr(?1,1,8) AND digest=?1")?
        .query_row([digest.as_bytes().as_slice()], |r| r.get(0))
        .optional()?;
    let active_digest=if draft {crate::draft_keys::digest(db,digest.as_bytes())?} else {None};
    if let Some(id) = other.or(active_digest) {
        if old.map(|r|r.0).or(archived.map(|r|r.0)) != Some(id) {
            if old.is_some() || archived.is_some() {
                purge(db, &d.url)?;
            }
            return Ok(Outcome::Duplicate);
        }
    }
    let parsed = Url::parse(&d.url)?;
    let host = parsed.host_str().context("invalid host")?;
    let prior = match old {
        Some((id, ..)) => db.prepare_cached("SELECT discovery FROM docs WHERE id=?")?
            .query_row([id], |r| r.get::<_, u8>(0))?,
        None => 0,
    };
    let fixed = d.url.len() + d.title.len() + 256
        + d.links.len().min(16) * 17
        + match &d.embedding {
            Some(v) => crate::vector::payload_bytes(v.len(), d.quality)? + 120,
            None => 0,
        };
    let (class, selected, sparse) = if unified {
        (0,("full",d.text.as_str(),"",Vec::new()),None)
    } else if let Some(p) = policy {
        density::select(db, &d, p, fixed, prior, old.map_or(0, |o| o.2 as u64))?
    } else {
        (0, choose_display(&d, novelty, crate::memory::display_budget())?, None)
    };
    let (tier, kept, stored_title, packed) = selected;
    let (body_terms, url_terms) = match sparse.as_deref() {
        Some(terms) if policy.is_some_and(|p| p.balanced || p.impact) => (terms, d.url.as_str()),
        Some(terms) => (terms, host),
        None => (d.text.as_str(), d.url.as_str()),
    };
    // Store only the part of the full capture missing from this display.
    let payload = feed.then(|| crate::atlas_source::encode(&d,kept)).transpose()?;
    let size = fixed + packed.len() + body_terms.len() / 3
        + payload.as_ref().map_or(0, Vec::len);
    let admission_quality=((d.quality+0.05)*novelty-0.05).max(0.0);
    if !make_room(db, old, size as u64, admission_quality, pool)? {
        return Ok(Outcome::Full);
    }
    let utility = (admission_quality + 0.05) / (size as f64).sqrt();
    // An unchanged canonical URL and whitespace-normalized body digest
    // cover two lexical fields. Check the original title too, including
    // derived and grouped display columns. A title change needs postings.
    if let (Some((id, old_time, old_size)), Some(same_body)) = (old, other) {
        ensure!(id == same_body, "mismatched replacement document");
        // An earlier occurrence of this URL in the same incoming batch may
        // still have a temporary display pointer. Resolve it before reading.
        display.finish(db)?;
        let (title, text, old_tier, old_quality, ranked) = {
            let mut stmt = db.prepare_cached(
                "SELECT title,body,tier,quality,EXISTS(SELECT 1 FROM ranks WHERE id=?1)
                 FROM docs WHERE id=?1")?;
            let mut rows = stmt.query([id])?;
            let row = rows.next()?.context("missing prior capture")?;
            let (title, text) = crate::columns::Reader::default().decode(
                db, id, row.get_ref(1)?.as_blob()?, row.get_ref(0)?.as_str()?, &d.url)?;
            (title, text, row.get::<_, String>(2)?, row.get::<_, f64>(3)?, row.get::<_, bool>(4)?)
        };
        if title == d.title && prior == 0 && class == 0 && (!unified || (text==kept &&
            !db.prepare_cached("SELECT 1 FROM docs WHERE id=? AND body=x'ee'")?.exists([id])?)) {
            // Preserve the original ID, its posting membership and any
            // unchanged display group. Do not touch indexed columns just
            // because a link target or vector changed.
            if text != kept {
                crate::columns::forget(db, &urls::key(db, &d.url, false)?)?;
                db.prepare_cached("UPDATE docs SET title=?,body=? WHERE id=?")?
                    .execute(params![stored_title, &packed, id])?;
            }
            if old_tier != tier {
                db.prepare_cached("UPDATE docs SET tier=? WHERE id=?")?.execute(params![tier,id])?;
            }
            if old_time != d.timestamp {
                db.prepare_cached("UPDATE docs SET timestamp=? WHERE id=?")?
                    .execute(params![d.timestamp,id])?;
            }
            if old_quality != d.quality || old_size != size as i64 {
                db.prepare_cached("UPDATE docs SET quality=?,size=?,utility=? WHERE id=?")?
                    .execute(params![d.quality,size as i64,utility,id])?;
            }
            db.prepare_cached("UPDATE docs SET lang=?,signature=? WHERE id=?")?
                .execute(params![d.lang, &stamp[..], id])?;
            if let Some(data) = &payload { crate::atlas_feed::save(db, id, data)?; }
            crate::ranking::record(db, id, &d)?;
            if !ranked {
                // A legacy row acquired its first SEO score. Ordinary rank
                // updates are already covered by the epoch trigger.
                db.execute("UPDATE sift_epoch SET score=random() WHERE id=1", [])?;
            }
            if let Some(v) = d.embedding.as_deref() {
                crate::vector::index_with_quality(db, id, v, d.quality)?;
            } else {
                crate::vector::remove(db, id)?;
            }
            return Ok(Outcome::Updated);
        }
    }
    // Queue the old ID's withdrawal only after the new capture has won
    // admission. The transaction rolls both changes back on a failed write.
    if old.is_some() || archived.is_some() {
        purge(db, &d.url)?;
    }
    // Canonical HTTP URLs already contain the complete ASCII authority.
    // Store a compact slice length when it is shorter than the host itself.
    let reference;
    let host=if host.is_ascii() && host.len()>4 &&
            d.url.get(parsed.scheme().len()+3..).is_some_and(|s|s.starts_with(host)) {
        reference=format!("@{}",host.len());
        reference.as_str()
    } else {host};
    let book;
    let (row_title, row_body) = if unified {
        book=display.books.stage(db,&d)?;
        ("",&book[..])
    } else {display.stage(&d.title, stored_title, kept, &packed)};
    db.prepare_cached(
        "INSERT INTO docs(url,host,title,lang,tier,timestamp,quality,body,digest,description,size,utility,signature,discovery)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
    )?.execute(params![urls::key(db, &d.url, true)?,host,row_title,d.lang,tier,d.timestamp,d.quality,row_body,
        digest.as_bytes().as_slice(),"",size as i64,utility,&stamp[..],class])?;
    let id = db.last_insert_rowid();
    if let Some(data) = &payload { crate::atlas_feed::save(db, id, data)?; }
    if unified {
        display.books.add(id,&d);
    } else {
        display.add(db, id, (&d.title, stored_title), kept, packed, parsed.host_str().unwrap_or_default())?;
        db.prepare_cached("INSERT INTO fts(rowid,title,body,url) VALUES(?,?,?,?)")?
            .execute(params![id, d.title, body_terms, url_terms])?;
    }
    crate::ranking::record(db, id, &d)?;
    if let Some(v) = d.embedding {
        crate::vector::index_with_quality(db, id, &v, d.quality)?;
    }
    Ok(if old.is_some() || archived.is_some() {
        Outcome::Updated
    } else {
        Outcome::Indexed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_terabyte_limits_are_persisted_without_preallocation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let budget = crate::runtime::storage_bytes("3TB").unwrap();
        let store = Store::open(dir.path(), Some(budget))?;
        let page_size = pragma(&store.db, "page_size")?;
        assert_eq!(store.budget, 3_000_000_000_000);
        assert_eq!(pragma(&store.db, "max_page_count")?, budget * 70 / 100 / page_size);
        assert_eq!(store.atlas_available(0)?, budget / 5);
        assert_eq!(store.atlas_available(u64::MAX)?, 0);
        assert!(file_bytes(dir.path())? < MIN_BUDGET);
        drop(store);
        assert_eq!(Store::open(dir.path(), None)?.budget, budget);
        assert!(Store::open(dir.path(), Some(u64::MAX)).is_err());
        // Existing databases must never be silently resized past SQLite's
        // real page capacity or rewritten to change page size.
        let larger = 40_000_000_000_000;
        if page_size <= 4096 {
            assert!(Store::open(dir.path(), Some(larger)).is_err());
            assert_eq!(Store::reader(dir.path())?.budget, budget);
        }
        let fresh = tempfile::tempdir()?;
        let store = Store::open(fresh.path(), Some(larger))?;
        let page_size = pragma(&store.db, "page_size")?;
        assert!(page_size >= 8192);
        assert_eq!(pragma(&store.db, "max_page_count")?, larger * 70 / 100 / page_size);
        Ok(())
    }

    fn page(label: &str, quality: f64) -> Document {
        Document {
            url: format!("https://sample.example/{label}"),
            title: "Storage fixture".into(),
            text: format!("Term {label}"),
            timestamp: 42,
            quality,
            ..Document::default()
        }
    }

    #[test]
    fn compact_urls_round_trip_on_both_index_paths() -> Result<()> {
        use crate::query::{search, Search};
        let dir = tempfile::tempdir()?;
        let mut a = page("Books/One.pdf?value=/x", 0.7);
        let mut b = page("Books/two", 0.8);
        b.links = vec![a.url.clone()];
        let mut s = Store::open_compact(dir.path(), None)?;
        assert_eq!(s.put_direct_batch(vec![a.clone()])?, vec![Outcome::Indexed]);
        s.put(b.clone())?;
        assert_eq!(s.stats()?["compact_urls"], true);
        assert!(s.db.prepare("SELECT 1 FROM docs WHERE url='@1/One.pdf?value=/x'")?.exists([])?);
        assert_eq!(crate::ranking::inspect(&s.db, &b.url)?["resolved"][0]["url"], a.url);
        s.check()?;
        drop(s);
        let r = Store::reader(dir.path())?;
        let q = Search { q: "term site:sample.example filetype:pdf".into(),
            lexical: true, ..Search::default() };
        assert_eq!(search(&r.db, &q)?["results"][0]["url"], a.url);
        drop(r);
        let mut s = Store::open(dir.path(), None)?;
        a.lang = "en".into();
        assert_eq!(s.put(a.clone())?, Outcome::Updated);
        a.text = "Revised storage notes".into();
        assert_eq!(s.put(a.clone())?, Outcome::Updated);
        assert_eq!(s.stats()?["documents"], 2);
        assert!(s.remove(&a.url)?);
        assert_eq!(s.put(a)?, Outcome::Blocked);
        assert!(s.db.prepare("SELECT 1 FROM url_prefixes")?.exists([])?);
        assert!(s.remove(&b.url)?);
        assert!(!s.db.prepare("SELECT 1 FROM url_prefixes")?.exists([])?);
        s.check()?;
        let plain = tempfile::tempdir()?;
        Store::open(plain.path(), None)?.put(b)?;
        assert!(Store::open_compact(plain.path(), None).is_err());
        assert_eq!(Store::reader(plain.path())?.stats()?["compact_urls"], false);
        Ok(())
    }

    #[test]
    fn metadata_changes_keep_postings_and_stable_ids() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut d = page("coast", 0.7);
        d.embedding = Some(vec![1.0; 256]);
        d.links = vec!["https://example.org/old".into()];
        s.put(d.clone())?;
        s.pack()?;
        let id = s.db.query_row("SELECT id FROM docs", [], |r| r.get::<_, i64>(0))?;
        let link = |db: &Connection| db.query_row("SELECT links FROM ranks", [], |r| r.get::<_, Vec<u8>>(0));
        let code = |db: &Connection| db.query_row("SELECT code FROM vector_codes", [], |r| r.get::<_, Vec<u8>>(0));
        let (old_link, old_code) = (link(&s.db)?, code(&s.db)?);
        s.db.execute_batch(
            "UPDATE ranks SET pagerank=0.75;
             CREATE TRIGGER guard_docs BEFORE DELETE ON docs BEGIN SELECT raise(ABORT,'unexpected replacement'); END;
             CREATE TRIGGER guard_vectors BEFORE UPDATE ON vector_codes BEGIN SELECT raise(ABORT,'unchanged vector'); END;"
        )?;
        d.links[0] = "https://example.org/new".into();
        assert_eq!(s.put(d.clone())?, Outcome::Updated);
        assert_ne!(old_link, link(&s.db)?);
        assert_eq!(old_code, code(&s.db)?);
        s.db.execute_batch("DROP TRIGGER guard_vectors")?;
        d.embedding = Some(vec![-1.0; 256]);
        s.put(d.clone())?;
        assert_ne!(old_code, code(&s.db)?);
        assert_eq!(s.stats()?["vectors"], 1);
        let mut invalid = d.clone();
        invalid.embedding = Some(vec![1.0; 17]);
        invalid.lang = "ar".into();
        invalid.links.clear();
        assert!(s.put(invalid).is_err());
        assert!(s.db.prepare("SELECT 1 FROM docs JOIN ranks USING(id) WHERE id=? AND lang='' AND links IS NOT NULL AND pagerank=0.75")?.exists([id])?);
        d.embedding = None;
        d.tier = "compact".into();
        d.lang = "en".into();
        d.description = "A new excerpt for a previously indexed page".into();
        d.timestamp += 1;
        d.quality = 0.9;
        s.put(d.clone())?;
        let stats = s.stats()?;
        assert_eq!(stats["index"]["packed_documents"], 1);
        assert_eq!(stats["index"]["stale_documents"], 0);
        assert_eq!(stats["index"]["pending_documents"], 0);
        assert_eq!(stats["vectors"], 0);
        assert_eq!(stats["tiers"]["compact"], 1);
        assert!(s.db.prepare("SELECT 1 FROM docs WHERE id=? AND lang='en' AND quality=0.9")?.exists([id])?);
        s.db.execute_batch("DELETE FROM ranks; UPDATE docs SET signature=NULL")?;
        let epoch = |db: &Connection| db.query_row("SELECT score FROM sift_epoch", [], |r| r.get::<_, i64>(0));
        let before = epoch(&s.db)?;
        s.put(d.clone())?;
        assert_ne!(epoch(&s.db)?, before);
        s.db.execute_batch("DROP TRIGGER guard_docs")?;
        d.title = "Revised coastal report".into();
        s.put(d)?;
        assert!(!s.db.prepare("SELECT 1 FROM docs WHERE id=?")?.exists([id])?);
        s.check()
    }

    #[test]
    fn direct_commit_rolls_back_both_streams_and_respects_withdrawals() -> Result<()> {
        use crate::query::{search, Search};
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let old = page("existing", 0.5);
        s.put(old.clone())?;
        let denied = page("withdrawn", 0.7);
        s.remove(&denied.url)?;
        let mut fresh = page("new", 0.8);
        fresh.text = "solar storage system".into();
        s.db.execute_batch(
            "CREATE TRIGGER fail_direct BEFORE INSERT ON packed_segments WHEN new.lo>1
             BEGIN SELECT raise(ABORT,'direct rollback'); END;"
        )?;
        let batch = vec![old, denied, fresh];
        assert!(s.put_direct_batch(batch.clone()).is_err());
        assert_eq!(s.stats()?["documents"], 1);
        assert_eq!(s.stats()?["index"]["pending_documents"], 1);
        assert_eq!(s.stats()?["index"]["segments"], 0);
        assert!(!s.db.prepare("SELECT 1 FROM sqlite_temp_schema WHERE name='fts'")?.exists([])?);
        s.db.execute_batch("DROP TRIGGER fail_direct")?;
        assert_eq!(s.admit_direct_batch(batch.clone())?,
            vec![Outcome::Updated, Outcome::Blocked, Outcome::Indexed]);
        assert_eq!(s.stats()?["index"]["packed_documents"], 2);
        assert_eq!(s.stats()?["index"]["pending_documents"], 0);
        assert!(!s.db.prepare("SELECT 1 FROM main.fts_docsize")?.exists([])?);
        // Replaying a completed input has no effect on the posting layout.
        let segs = s.stats()?["index"]["segments"].clone();
        s.put_direct_batch(batch)?;
        assert_eq!(s.stats()?["index"]["segments"], segs);
        s.put(page("later", 0.6))?;
        assert_eq!(s.stats()?["index"]["pending_documents"], 1);
        s.check()?;
        let r = Store::reader(dir.path())?;
        let q = Search { q: "\"solar storage\"".into(), lexical: true, ..Search::default() };
        assert_eq!(search(&r.db, &q)?["results"][0]["url"], "https://sample.example/new");
        Ok(())
    }

    #[test]
    fn reused_codecs_read_old_frames_and_write_standalone_frames() -> Result<()> {
        let exact_limit = "x".repeat(MAX_TEXT);
        for input in ["短句", "عن الطاقة الشمسية", &exact_limit, "short again"] {
            let old = zstd::bulk::compress(input.as_bytes(), 3)?;
            let new = pack(input)?;
            assert_eq!(unpack(&old)?, input);
            assert_eq!(unpack(&new)?, input);
            assert_eq!(zstd::bulk::decompress(&new, MAX_TEXT)?, input.as_bytes());
        }
        let compact = unpack(&pack("small")?)?;
        assert!(compact.capacity() < 1024);
        assert_eq!(unpack(&[])?, "");
        let mut combined = pack("one ")?;
        combined.extend(pack("two")?);
        assert_eq!(unpack(&combined)?, "one two");
        assert_eq!(unpack(&zstd::stream::encode_all(&b"unknown size"[..], 3)?)?, "unknown size");
        Ok(())
    }

    #[test]
    fn unpack_rejects_corruption_and_expansion_then_recovers() -> Result<()> {
        let good = pack("intact")?;
        let oversized = vec![b'x'; MAX_TEXT + 1];
        for bad in [
            b"invalid".to_vec(),
            good[..good.len() - 1].to_vec(),
            zstd::bulk::compress(&[0xff], 3)?,
            zstd::bulk::compress(&oversized, 3)?,
            zstd::stream::encode_all(&oversized[..], 3)?,
        ] {
            assert!(unpack(&bad).is_err());
            assert_eq!(unpack(&good)?, "intact");
        }
        Ok(())
    }

    #[test]
    fn prepared_usage_query_tracks_transaction_growth_and_rollback() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.execute("CREATE TABLE sizes(body BLOB)", [])?;
        let before = used(&db)?;
        let tx = db.transaction()?;
        tx.execute("INSERT INTO sizes VALUES(zeroblob(131072))", [])?;
        assert!(used(&tx)? > before);
        tx.rollback()?;
        assert_eq!(used(&db)?, before);
        Ok(())
    }

    #[test]
    #[ignore = "diagnostic release benchmark, no timing threshold"]
    fn benchmark_storage_hot_path() -> Result<()> {
        use std::{hint::black_box, time::Instant};
        let samples: Vec<_> = (0..128).map(|i| {
            let mut s = String::new();
            let len = [240, 1024, 1536, 4096][i % 4];
            for j in 0.. {
                s.push_str(&format!("solar-{} energy {} ", (i + j * 13) % 617, j));
                if s.len() >= len { break; }
            }
            s.truncate(len);
            s
        }).collect();
        let frames = samples.iter().map(|s| pack(s)).collect::<Result<Vec<_>>>()?;
        let db = Connection::open_in_memory()?;
        db.execute("CREATE TABLE sizes(body BLOB)", [])?;
        let mut times = [[Duration::ZERO; 3]; 2];
        const N: usize = 2048;
        const ROUNDS: usize = 4;
        for round in 0..ROUNDS {
            for idx in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                for text in samples.iter().cycle().take(N) {
                    black_box(if idx == 0 {
                        zstd::bulk::compress(black_box(text.as_bytes()), 3)?
                    } else {
                        pack(black_box(text))?
                    });
                }
                times[idx][0] += start.elapsed();
                let start = Instant::now();
                for frame in frames.iter().cycle().take(N) {
                    black_box(if idx == 0 {
                        String::from_utf8(zstd::bulk::decompress(black_box(frame), MAX_TEXT)?)?
                    } else {
                        unpack(black_box(frame))?
                    });
                }
                times[idx][1] += start.elapsed();
                let start = Instant::now();
                for _ in 0..N {
                    black_box(if idx == 0 {
                        u64::try_from(db.query_row(
                            "SELECT (page_count - freelist_count) * page_size
                             FROM pragma_page_count(),pragma_freelist_count(),pragma_page_size()",
                            [], |r| r.get::<_, i64>(0),
                        )?)?
                    } else {
                        used(&db)?
                    });
                }
                times[idx][2] += start.elapsed();
            }
        }
        for (label, times) in ["one-shot", "reused"].iter().zip(times) {
            let [pack, unpack, usage] = times.map(|t| (N * ROUNDS) as f64 / t.as_secs_f64());
            println!("STORAGE {label} pack/s={pack:.0} unpack/s={unpack:.0} size-checks/s={usage:.0}");
        }
        Ok(())
    }

    #[test]
    fn live_withdrawals_override_archive_replay_across_writers_and_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut archive = Store::open(dir.path(), Some(MIN_BUDGET))?;
        let old = page("withdrawn", 0.4);
        let unseen = page("not-yet-imported", 0.5);
        assert_eq!(archive.put(old.clone())?, Outcome::Indexed);
        {
            let mut live = Store::open(dir.path(), None)?;
            assert!(live.remove(&format!("{}#fragment", old.url))?);
            assert!(!live.remove(&unseen.url)?);
            assert!(!live.remove(&old.url)?);
        }
        let mut undated = unseen.clone();
        undated.timestamp = 0;
        assert_eq!(
            archive.admit_batch(vec![old.clone(), undated, page("other", 0.5)])?,
            vec![Outcome::Blocked, Outcome::Blocked, Outcome::Indexed],
        );
        assert_eq!(archive.put(old.clone())?, Outcome::Blocked);
        drop(archive);
        let mut live = Store::open(dir.path(), None)?;
        assert_eq!(live.stats()?["documents"], 1);
        let mut allowed = old.clone();
        allowed.timestamp += 10;
        allowed.text = "Freshly permitted content".into();
        assert_eq!(live.put_live(allowed, true)?, Outcome::Indexed);
        assert!(!withdrawal(&live.db, &old.url, Marker::Check)?);
        assert_eq!(live.admit_batch(vec![old])?, vec![Outcome::Duplicate]);
        assert!(withdrawal(&live.db, &unseen.url, Marker::Check)?);
        assert_eq!(live.put_live(unseen, false)?, Outcome::Indexed);
        assert!(!live.db.prepare("SELECT 1 FROM live_removals")?.exists([])?);
        live.check()
    }

    #[test]
    fn bounded_withdrawals_never_reveal_older_records_on_overflow() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        // Force all hashes into one bucket and exercise both deletion and
        // saturation without manufacturing actual hash collisions.
        s.db.execute("UPDATE removal_layout SET slots=1", [])?;
        for i in 0..16 {
            s.remove(&page(&i.to_string(), 0.5).url)?;
        }
        let first = page("0", 0.5);
        let last = page("15", 0.5);
        assert_eq!(s.put_live(first.clone(), true)?, Outcome::Indexed);
        assert!(!withdrawal(&s.db, &first.url, Marker::Check)?);
        assert!(withdrawal(&s.db, &last.url, Marker::Check)?);
        s.remove(&first.url)?;
        s.remove(&page("overflow", 0.5).url)?;
        assert_eq!(s.admit_batch(vec![first.clone(), last])?, vec![Outcome::Blocked; 2]);
        assert_eq!(s.put_live(first, true)?, Outcome::Indexed);
        let size: i64 = s.db.query_row(
            "SELECT sum(length(digests)) FROM live_removals", [], |r| r.get(0))?;
        assert_eq!(size, 0);
        s.check()
    }

    #[test]
    fn refusal_does_not_stop_a_better_candidate_or_remove_a_partial_set() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), Some(MIN_BUDGET))?;
        s.put(page("old", 0.1))?;
        assert!(!s.pressured()?);
        assert_eq!(s.relieve_pressure()?, 0);
        let tx = s.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Put the policy threshold exactly at current occupancy without
        // filling the disk. A lower-value record must be a no-op.
        let pool = used(&tx)? * 100 / 94;
        assert_eq!(write_doc(&tx, page("bad", 0.0), pool)?, Outcome::Full);
        assert!(!make_room(&tx, None, 1024, 1.0, pool)?);
        assert!(tx.prepare("SELECT 1 FROM docs WHERE url=?")?
            .exists(["https://sample.example/old"])?);
        assert_eq!(write_doc(&tx, page("new", 1.0), pool)?, Outcome::Indexed);
        tx.commit()?;
        assert_eq!(s.stats()?["evictions"], 1);
        assert_eq!(s.stats()?["documents"], 1);
        s.check()
    }

    #[test]
    fn failed_replacement_rolls_back_deletions_and_counters() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), Some(MIN_BUDGET))?;
        s.put(page("low", 0.0))?;
        s.put(page("old", 0.0))?;
        let tx = s.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pool = used(&tx)? * 100 / 94;
        // Vector dimensions now fail before any eviction. Inject a real
        // post-eviction failure at the next document insert instead.
        tx.execute_batch("CREATE TEMP TRIGGER fail_replacement BEFORE INSERT ON docs
                          BEGIN SELECT RAISE(ABORT,'simulated write failure'); END;")?;
        let error = write_doc(&tx, page("new", 1.0), pool).unwrap_err();
        assert!(error.to_string().contains("simulated write failure"));
        assert!(tx.query_row("SELECT evicted FROM counters WHERE id=1", [], |r| r.get::<_, i64>(0))? > 0);
        tx.rollback()?;
        assert_eq!(s.stats()?["evictions"], 0);
        assert_eq!(s.stats()?["documents"], 2);
        s.check()
    }

    #[test]
    fn continuous_writes_surface_real_storage_failures_for_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), Some(MIN_BUDGET))?;
        let pages = pragma(&s.db, "page_count")?;
        s.db.execute_batch(&format!("PRAGMA max_page_count={pages};"))?;
        let mut large = page("large", 1.0);
        large.text = "large ".repeat(50_000);
        assert!(s.admit_batch(vec![large.clone()]).is_err());
        assert_eq!(s.put(large)?, Outcome::Full);
        assert_eq!(s.stats()?["documents"], 0);
        Ok(())
    }
}
