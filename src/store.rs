//! One SQLite transaction owns each document's fields, postings, vector and identity.
//! FTS keeps positions even when the original body is no longer stored.
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

const DB: &str = "sift.sqlite3";
const DEFAULT_BUDGET: u64 = 1_000_000_000_000;
const MIN_BUDGET: u64 = 16 * 1024 * 1024;
const MAX_BUDGET: u64 = 2_000_000_000_000;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const SCHEMA: &str = include_str!("schema.sql");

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

fn clean(text: &str, limit: usize) -> String {
    let text = prefix(text, limit);
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('\0', " ")
}

pub fn unpack(bytes: &[u8]) -> Result<String> {
    if bytes.is_empty() {
        return Ok(String::new());
    }
    Ok(String::from_utf8(zstd::bulk::decompress(bytes, MAX_TEXT)?)?)
}

pub struct Store {
    pub db: Connection,
    pub dir: PathBuf,
    pub budget: u64,
}

fn pragma(db: &Connection, name: &str) -> Result<u64> {
    Ok(db.pragma_query_value(None, name, |r| r.get::<_, i64>(0))?.try_into()?)
}

fn used(db: &Connection) -> Result<u64> {
    Ok(db.query_row(
        "SELECT (page_count - freelist_count) * page_size
        FROM pragma_page_count(),pragma_freelist_count(),pragma_page_size()",
        [],
        |row| row.get::<_, i64>(0),
    )?.try_into()?)
}

fn file_bytes(dir: &Path) -> Result<u64> {
    let mut bytes = 0;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        match dir.join(format!("{DB}{suffix}")).metadata() {
            Ok(m) => bytes += m.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bytes)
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
    db.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;
        PRAGMA cache_size=-32768; PRAGMA mmap_size=268435456;",
    )?;
    Ok(())
}

impl Store {
    pub fn open(dir: &Path, budget: Option<u64>) -> Result<Self> {
        ensure!(!dir.as_os_str().is_empty(), "directory cannot be empty");
        if let Some(n) = budget {
            ensure!(
                (MIN_BUDGET..=MAX_BUDGET).contains(&n),
                "budget must be between {MIN_BUDGET} and {MAX_BUDGET} bytes"
            );
        }
        std::fs::create_dir_all(dir)?;
        let dir = dir.canonicalize()?;
        let db = Connection::open(db_path(&dir)?)?;
        configure(&db)?;
        let version = pragma(&db, "user_version")?;
        ensure!(version <= 2, "newer SIFT schema, upgrade the binary");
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
            db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        }
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
        let tx = db.unchecked_transaction()?;
        tx.execute_batch(SCHEMA)?;
        let has_signature: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('docs') WHERE name='signature')",
            [], |r| r.get(0))?;
        if !has_signature {
            tx.execute_batch("ALTER TABLE docs ADD COLUMN signature BLOB;")?;
        }
        crate::ranking::init(&tx)?;
        crate::vector::init(&tx)?;
        crate::crawl::init(&tx)?;
        tx.execute_batch(include_str!("counts.sql"))?;
        let saved: Option<u64> = tx
            .query_row("SELECT bytes FROM limits WHERE id=1", [], |r| r.get::<_, i64>(0))
            .optional()?.map(u64::try_from).transpose()?;
        let size = budget.or(saved).unwrap_or(DEFAULT_BUDGET);
        ensure!(
            (MIN_BUDGET..=MAX_BUDGET).contains(&size),
            "invalid stored budget"
        );
        let pages = size * 70 / 100 / pragma(&tx, "page_size")?;
        ensure!(
            pragma(&tx, "page_count")? <= pages,
            "existing database exceeds requested live pool"
        );
        if saved != Some(size) {
            tx.execute(
                "INSERT OR REPLACE INTO limits(id,bytes) VALUES (1,?)",
                [i64::try_from(size)?],
            )?;
        }
        tx.commit()?;
        let journal = (size / 50).min(64 * 1024 * 1024);
        let checkpoint = (journal / pragma(&db, "page_size")?).max(16);
        db.execute_batch(&format!(
            "PRAGMA max_page_count={pages}; PRAGMA journal_size_limit={journal};
            PRAGMA wal_autocheckpoint={checkpoint};"
        ))?;
        Ok(Self {
            db,
            dir,
            budget: size,
        })
    }

    pub fn reader(dir: &Path) -> Result<Self> {
        let dir = dir.canonicalize()?;
        let db = Connection::open_with_flags(db_path(&dir)?, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure(&db)?;
        ensure!(
            pragma(&db, "application_id")? == 0x53494654
                && matches!(pragma(&db, "user_version")?, 1 | 2),
            "expected a SIFT data directory"
        );
        db.execute_batch("PRAGMA query_only=ON")?;
        let budget = db.query_row("SELECT bytes FROM limits WHERE id=1", [], |r| r.get::<_, i64>(0))?.try_into()?;
        Ok(Self { db, dir, budget })
    }

    pub fn stats(&self) -> Result<Value> {
        // The UI requests this on every load. Read one consistent row even for
        // large stores, without traversing the document or frontier indexes.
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
        Ok(json!({
            "documents":full + passage + compact, "bytes":file_bytes(&self.dir)?,
            "tiers":{"full":full, "passage":passage, "compact":compact},
            "vectors":vectors, "budget_bytes":self.budget,
            "database_limit_bytes":self.budget*70/100,
            "database_used_bytes":used(&self.db)?, "blocked":blocked,
            "queue":queue, "evictions":evictions
        }))
    }

    pub fn put(&mut self, d: Document) -> Result<Outcome> {
        Ok(self.put_batch(vec![d])?[0])
    }

    pub fn put_batch(&mut self, mut docs: Vec<Document>) -> Result<Vec<Outcome>> {
        let n = docs.len();
        if n == 0 {
            return Ok(vec![]);
        }
        if file_bytes(&self.dir)? > self.budget * 9 / 10 {
            self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
            if file_bytes(&self.dir)? > self.budget * 9 / 10 {
                return Ok(vec![Outcome::Full; n]);
            }
        }
        // Keep all network requests outside the SQLite write transaction.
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
            if d.title.is_empty() {
                d.title = clean(&d.text, 120);
            }
            d.lang = clean(&d.lang, 24).to_lowercase();
            d.description = clean(&d.description, 1024);
            if d.timestamp <= 0 {
                d.timestamp = now();
            }
            if d.embedding.is_none()
                && std::env::var_os("SIFT_EMBED_URL").is_some()
                && !blocked(&self.db, &d.url)?
                && !self
                    .db
                    .prepare_cached("SELECT 1 FROM docs WHERE url=? AND timestamp>?")?
                    .exists(params![d.url, d.timestamp])?
            {
                d.embedding =
                    crate::vector::embed(&format!("{}\n{}", d.title, prefix(&d.text, 8192)))?;
            }
        }
        let pool = self.budget * 70 / 100;
        let result = (|| -> Result<Vec<Outcome>> {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut output = Vec::with_capacity(n);
            for d in docs {
                output.push(write_doc(&tx, d, pool)?);
            }
            tx.commit()?;
            Ok(output)
        })();
        // SQLITE_FULL rolls the batch back. A smaller import can resume at a record boundary.
        if let Err(e) = &result {
            if let Some(rusqlite::Error::SqliteFailure(code, _)) =
                e.downcast_ref::<rusqlite::Error>()
            {
                if code.code == rusqlite::ErrorCode::DiskFull {
                    return Ok(vec![Outcome::Full; n]);
                }
            }
        }
        result
    }

    pub fn remove(&mut self, url: &str) -> Result<bool> {
        let url = canonical_url(url)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = purge(&tx, &url)?;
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
        tx.commit()?;
        Ok(removed)
    }

    pub fn check(&self) -> Result<()> {
        let msg: String = self
            .db
            .query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        ensure!(msg == "ok", "{msg}");
        self.db
            .execute("INSERT INTO fts(fts) VALUES('integrity-check')", [])?;
        for sql in [
            "SELECT 1 FROM pragma_foreign_key_check LIMIT 1",
            "SELECT 1 FROM docs JOIN blocked USING(url) LIMIT 1",
            "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM live_counts WHERE id=1
                AND n_full=(SELECT count(*) FROM docs WHERE tier='full')
                AND n_passage=(SELECT count(*) FROM docs WHERE tier='passage')
                AND n_compact=(SELECT count(*) FROM docs WHERE tier='compact')
                AND n_blocked=(SELECT count(*) FROM blocked)
                AND n_queue=(SELECT count(*) FROM skim_queue))",
            "SELECT 1 WHERE (SELECT count(*) FROM vector_codes) <> COALESCE((SELECT population FROM vector_meta),0)",
            "SELECT 1 FROM vector_codes JOIN vector_meta ON singleton=1 WHERE 8*length(code)<>dim LIMIT 1",
            "SELECT id FROM docs EXCEPT SELECT rowid FROM fts LIMIT 1",
            "SELECT rowid FROM fts EXCEPT SELECT id FROM docs LIMIT 1",
        ] {
            ensure!(!self.db.prepare(sql)?.exists([])?,"integrity failure: {sql}");
        }
        Ok(())
    }

    pub fn maintain(&self) -> Result<()> {
        // Small FTS merge step, never a full rebuild of the drive.
        self.db.execute_batch(
            "INSERT INTO fts(fts,rank) VALUES ('merge',256);
            PRAGMA incremental_vacuum(256); PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);",
        )?;
        Ok(())
    }
}

fn blocked(db: &Connection, url: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM blocked WHERE url=?")?
        .exists([url])?)
}

fn purge(db: &Connection, url: &str) -> Result<bool> {
    db.execute(
        "DELETE FROM fts WHERE rowid=(SELECT id FROM docs WHERE url=?)",
        [url],
    )?;
    Ok(db.execute("DELETE FROM docs WHERE url=?", [url])? != 0)
}

// A capture time alone must not invalidate every term position or graph edge.
// Length-prefixed fields allow arbitrary user text, including embedded NULs.
fn signature(d: &Document) -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    h.update(&d.quality.to_bits().to_le_bytes());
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
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

fn write_doc(db: &Connection, d: Document, pool: u64) -> Result<Outcome> {
    if blocked(db, &d.url)? {
        return Ok(Outcome::Blocked);
    }
    let old: Option<(i64, i64)> = db
        .query_row("SELECT id,timestamp FROM docs WHERE url=?", [&d.url], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    if old.is_some_and(|(_, t)| t > d.timestamp) {
        return Ok(Outcome::Duplicate);
    }
    let stamp = signature(&d);
    if let Some((id, ts)) = old {
        if db.prepare_cached("SELECT 1 FROM docs WHERE id=? AND signature=?")?
            .exists(params![id, &stamp[..]])? {
            if ts != d.timestamp {
                db.execute("UPDATE docs SET timestamp=? WHERE id=?", params![d.timestamp,id])?;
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
        .query_row(
            "SELECT id FROM docs WHERE digest=?",
            [digest.as_bytes().as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = other {
        if old.map(|r| r.0) != Some(id) {
            if old.is_some() {
                purge(db, &d.url)?;
            }
            return Ok(Outcome::Duplicate);
        }
    }
    let tier = match d.tier.as_str() {
        "auto" | "" if d.text.len() <= 1024 || d.quality >= 0.8 => "full",
        "auto" | "" if d.quality >= 0.45 => "passage",
        "auto" | "" => "compact",
        other => other,
    };
    let kept = match tier {
        "full" => d.text.as_str(),
        "passage" => prefix(&d.text, 1536),
        _ => {
            if d.description.is_empty() {
                prefix(&d.text, 240)
            } else {
                prefix(&d.description, 240)
            }
        }
    };
    let packed = zstd::bulk::compress(kept.as_bytes(), 3)?;
    let host = Url::parse(&d.url)?
        .host_str()
        .context("invalid host")?
        .to_owned();
    let size = packed.len()
        + d.url.len()
        + d.title.len()
        + d.text.len() / 3
        + 256
        + d.links.len().min(16) * 17
        + d.embedding.as_ref().map_or(0, |v| v.len() / 8 + 120);
    let occupied = used(db)?;
    if old.is_none() && occupied + size as u64 > pool * 94 / 100 {
        // Evict only if the incoming score improves quality per estimated byte.
        let victim: Option<(String, f64)> = db
            .query_row(
                "SELECT url,utility FROM docs ORDER BY utility,timestamp LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((url, score)) = victim else {
            return Ok(Outcome::Full);
        };
        if score * 1.05 >= (d.quality + 0.05) / (size as f64).sqrt() {
            return Ok(Outcome::Full);
        }
        purge(db, &url)?;
        db.execute("UPDATE counters SET evicted=evicted+1 WHERE id=1", [])?;
    }
    if old.is_some() {
        purge(db, &d.url)?;
    }
    db.execute("INSERT INTO docs(url,host,title,lang,tier,timestamp,quality,body,digest,description,size,utility,signature)
       VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",params![d.url,host,d.title,d.lang,tier,d.timestamp,d.quality,packed,
         digest.as_bytes().as_slice(),"",size as i64,(d.quality+0.05)/(size as f64).sqrt(),&stamp[..]])?;
    let id = db.last_insert_rowid();
    db.execute(
        "INSERT INTO fts(rowid,title,body,url) VALUES(?,?,?,?)",
        params![id, d.title, d.text, d.url],
    )?;
    crate::ranking::record(db, id, &d)?;
    if let Some(v) = d.embedding {
        crate::vector::index(db, id, &v)?;
    }
    Ok(if old.is_some() {
        Outcome::Updated
    } else {
        Outcome::Indexed
    })
}
