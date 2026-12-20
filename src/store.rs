//! Page table, page text, crawl queue and the single writer that keeps them in step.

use crate::{embed::{code, Embedder}, html::Passage, index::{group, Mode, Passages}, squeeze::{self, Parts}};
use anyhow::{ensure, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::{collections::HashMap, path::{Path, PathBuf}, sync::Arc, time::{SystemTime, UNIX_EPOCH}};
use tantivy::IndexWriter;

pub fn now() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) }

fn connect(dir: &Path) -> Result<Connection> {
    let db = Connection::open(dir.join("pages.db"))?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536; PRAGMA temp_store=MEMORY;")?;
    Ok(db)
}

/// One compressed record per page. Large database pages waste little space on
/// records of a few kilobytes, and rows arrive in order.
fn connect_text(dir: &Path) -> Result<Connection> {
    let db = Connection::open(dir.join("text.db"))?;
    db.busy_timeout(std::time::Duration::from_secs(30))?;
    db.execute_batch("PRAGMA page_size=32768; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-16384;")?;
    if db.query_row("SELECT count(*) FROM sqlite_schema WHERE name='model'", [], |r| r.get::<_, i64>(0))? == 0 {
        db.execute_batch("CREATE TABLE IF NOT EXISTS text(id INTEGER PRIMARY KEY, body BLOB NOT NULL); CREATE TABLE IF NOT EXISTS model(name TEXT PRIMARY KEY);")?;
        db.execute("INSERT INTO model SELECT ? WHERE NOT EXISTS (SELECT 1 FROM model)", [squeeze::fingerprint()])?;
    }
    let name: String = db.query_row("SELECT name FROM model", [], |r| r.get(0))?;
    ensure!(name == squeeze::fingerprint(), "the text in {} was written by another SIFT version, use that version to read it", dir.display());
    Ok(db)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pages(id INTEGER PRIMARY KEY, url TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
  site TEXT NOT NULL, lang TEXT NOT NULL, published TEXT NOT NULL, fetched INTEGER NOT NULL, hash INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS pages_hash ON pages(hash);
CREATE TABLE IF NOT EXISTS queue(id INTEGER PRIMARY KEY, url TEXT NOT NULL UNIQUE, site TEXT NOT NULL, kind INTEGER NOT NULL,
  depth INTEGER NOT NULL, due INTEGER NOT NULL, fails INTEGER NOT NULL DEFAULT 0, same INTEGER NOT NULL DEFAULT 0,
  hash INTEGER NOT NULL DEFAULT 0, etag TEXT, modified TEXT, page INTEGER);
CREATE INDEX IF NOT EXISTS queue_next ON queue(site, kind, due);
CREATE TABLE IF NOT EXISTS imports(name TEXT PRIMARY KEY, lines INTEGER NOT NULL, done INTEGER NOT NULL);";

/// One page ready to store. Passages are embedded by the caller's threads.
pub struct Ready {
    pub url: String, pub title: String, pub site: String, pub lang: String, pub published: String,
    pub trust: u64, pub hash: i64, pub passages: Vec<(Passage, crate::embed::Code)>, pub body: Vec<u8>,
}

impl Ready {
    #[allow(clippy::too_many_arguments)]
    pub fn new(model: &Embedder, url: String, title: String, site: String, lang: String, published: String, trust: u64, passages: Vec<Passage>) -> Self {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for p in &passages { h.update(p.heading.as_bytes()); h.update([0]); h.update(p.text.as_bytes()); h.update([1]); }
        let hash = i64::from_le_bytes(h.finalize()[..8].try_into().unwrap());
        let parts: Parts = passages.iter().map(|p| (p.kind as u64, p.heading.clone(), p.text.clone())).collect();
        let body = squeeze::model().pack(&parts, &lang);
        let passages = passages.into_iter().map(|p| {
            // Each passage carries its page title and heading, so "soak overnight" keeps its subject.
            let context = if p.text == title { title.clone() } else { format!("{title}. {}. {}", p.heading, p.text) };
            let c = code(&model.embed(&context));
            (p, c)
        }).collect();
        Self { url, title, site, lang, published, trust, hash, passages, body }
    }
}

pub struct Writer { pub db: Connection, text: Connection, index: Arc<Passages>, writer: IndexWriter, pub pending: usize }

impl Writer {
    pub fn open(dir: &Path, index: Arc<Passages>, ram_mb: usize) -> Result<Self> {
        let writer = index.writer(ram_mb)?;
        let db = connect(dir)?;
        db.execute_batch(SCHEMA)?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        let text = connect_text(dir)?;
        text.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self { db, text, index, writer, pending: 0 })
    }

    /// Returns the page id, or None if another page already has the same content.
    pub fn put(&mut self, p: &Ready) -> Result<Option<u64>> {
        let twin: Option<String> = self.db.prepare_cached("SELECT url FROM pages WHERE hash=? AND url<>? LIMIT 1")?
            .query_row(params![p.hash, p.url], |r| r.get(0)).optional()?;
        if twin.is_some() { return Ok(None); }
        let id: i64 = self.db.prepare_cached("INSERT INTO pages(url,title,site,lang,published,fetched,hash) VALUES(?1,?2,?3,?4,?5,?6,?7)
            ON CONFLICT(url) DO UPDATE SET title=?2,site=?3,lang=?4,published=?5,fetched=?6,hash=?7 RETURNING id")?
            .query_row(params![p.url, p.title, p.site, p.lang, p.published, now(), p.hash], |r| r.get(0))?;
        self.text.prepare_cached("INSERT OR REPLACE INTO text(id,body) VALUES(?,?)")?.execute(params![id, p.body])?;
        self.index.put(&self.writer, id as u64, &p.title, p.trust, &p.passages)?;
        self.pending += 1;
        Ok(Some(id as u64))
    }

    pub fn remove(&mut self, page: i64) -> Result<()> {
        self.db.execute("DELETE FROM pages WHERE id=?", [page])?;
        self.text.execute("DELETE FROM text WHERE id=?", [page])?;
        self.index.remove(&self.writer, page as u64);
        self.pending += 1;
        Ok(())
    }

    /// Passages first, then text, then the page table. A crash in between leaves
    /// data without a page, which search ignores and the next write replaces.
    pub fn commit(&mut self) -> Result<()> {
        if self.pending > 0 { self.writer.commit()?; }
        self.text.execute_batch("COMMIT; BEGIN IMMEDIATE")?;
        self.db.execute_batch("COMMIT; BEGIN IMMEDIATE")?;
        self.pending = 0;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.commit()?;
        self.writer.wait_merging_threads()?;
        self.text.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE)")?;
        self.db.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }
}

#[derive(Serialize)]
pub struct Found { pub kind: &'static str, pub text: String }

#[derive(Serialize)]
pub struct Result_ {
    pub url: String, pub title: String, pub site: String, pub lang: String, pub published: String,
    pub score: f32, pub trust: u64, pub passages: Vec<Found>,
}

#[derive(Serialize)]
pub struct Answer { pub query: String, pub elapsed_ms: f64, pub more: bool, pub results: Vec<Result_> }

pub struct Reader { dir: PathBuf, pub index: Arc<Passages>, pub model: Arc<Embedder>, idle: std::sync::Mutex<Vec<(Connection, Connection)>> }

impl Reader {
    pub fn new(dir: &Path, index: Arc<Passages>, model: Arc<Embedder>) -> Result<Self> {
        let db = connect(dir)?;
        // Skip the write when a crawler already holds the database.
        if db.query_row("SELECT count(*) FROM sqlite_schema WHERE name='imports'", [], |r| r.get::<_, i64>(0))? == 0 { db.execute_batch(SCHEMA)?; }
        let text = connect_text(dir)?;
        Ok(Self { dir: dir.to_owned(), index, model, idle: vec![(db, text)].into() })
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection, &Connection) -> Result<T>) -> Result<T> {
        let idle = self.idle.lock().unwrap().pop();
        let db = match idle { Some(db) => db, None => (connect(&self.dir)?, connect_text(&self.dir)?) };
        let out = f(&db.0, &db.1);
        let mut idle = self.idle.lock().unwrap();
        if idle.len() < 16 { idle.push(db); }
        out
    }

    pub fn search(&self, query: &str, limit: usize, offset: usize, lang: &str, mode: Mode, trusted: bool) -> Result<Answer> {
        let start = std::time::Instant::now();
        let s = self.index.searcher();
        let groups = group(self.index.search(&s, &self.model, query, mode)?, trusted);
        let mut results = Vec::new();
        let mut late = Vec::new();
        let mut per_site: HashMap<String, usize> = HashMap::new();
        let want = offset + limit + 1;
        self.with(|db, _| {
            let mut get = db.prepare_cached("SELECT url,title,site,lang,published FROM pages WHERE id=?")?;
            for g in groups.into_iter().take(2_000) {
                if results.len() >= want { break; }
                let row = get.query_row([g.page as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get(4)?))).optional()?;
                let Some((url, title, site, l, published)) = row else { continue };
                if !lang.is_empty() && l != lang { continue; }
                let n = per_site.entry(site.clone()).or_default();
                *n += 1;
                let hit = (Result_ { url, title, site, lang: l, published, score: g.score, trust: g.hits[0].trust, passages: vec![] }, g.hits);
                // One large site cannot fill the page while others have answers.
                if trusted && *n > 3 { late.push(hit) } else { results.push(hit) }
            }
            Ok(())
        })?;
        results.extend(late);
        let more = results.len() > offset + limit;
        let chosen: Vec<_> = results.into_iter().skip(offset).take(limit).map(|(r, hits)| {
            let show: Vec<usize> = hits.iter().filter(|h| h.kind != 0).take(2).map(|h| h.part as usize).collect();
            (r, hits[0].page, show)
        }).collect();
        let bodies = self.with(|_, text| {
            let mut get = text.prepare_cached("SELECT body FROM text WHERE id=?")?;
            chosen.iter().map(|c| if c.2.is_empty() { Ok(None) } else { Ok(get.query_row([c.1 as i64], |r| r.get::<_, Vec<u8>>(0)).optional()?) }).collect::<Result<Vec<_>>>()
        })?;
        let results = chosen.into_par_iter().zip(bodies).map(|((mut r, _, show), body)| {
            let Some(body) = body else { return Ok(r) };
            // Pages are read from the start, so stop at the last passage needed.
            let parts = squeeze::model().unpack(&body, show.iter().max().map_or(0, |m| m + 1))?;
            r.passages = show.iter().filter_map(|&i| parts.get(i)).map(|p| Found { kind: crate::html::Kind::name(p.0), text: p.2.clone() }).collect();
            Ok(r)
        }).collect::<Result<Vec<_>>>()?;
        Ok(Answer { query: query.to_owned(), elapsed_ms: start.elapsed().as_secs_f64() * 1e3, more, results })
    }

    /// Write every stored page as one line of JSON, exactly as it was saved.
    pub fn export(&self, mut out: impl std::io::Write) -> Result<usize> {
        self.with(|db, text| {
            let mut pages = db.prepare("SELECT id,url,title,site,lang,published FROM pages ORDER BY id")?;
            let mut get = text.prepare("SELECT body FROM text WHERE id=?")?;
            let mut rows = pages.query([])?;
            let mut n = 0;
            loop {
                let mut batch = Vec::new();
                while batch.len() < 2_000 {
                    let Some(r) = rows.next()? else { break };
                    // A page removed just before a crash can be missing its text.
                    let Some(body) = get.query_row([r.get::<_, i64>(0)?], |t| t.get::<_, Vec<u8>>(0)).optional()? else { continue };
                    batch.push((serde_json::json!({"url": r.get::<_, String>(1)?, "title": r.get::<_, String>(2)?, "site": r.get::<_, String>(3)?, "lang": r.get::<_, String>(4)?, "published": r.get::<_, String>(5)?}), body));
                }
                if batch.is_empty() { return Ok(n); }
                n += batch.len();
                let lines = batch.into_par_iter().map(|(mut v, body)| {
                    v["passages"] = serde_json::to_value(squeeze::model().unpack(&body, usize::MAX)?)?;
                    Ok(v.to_string())
                }).collect::<Result<Vec<_>>>()?;
                for l in lines { writeln!(out, "{l}")?; }
            }
        })
    }

    pub fn counts(&self) -> Result<(i64, i64)> {
        self.with(|db, _| db.query_row("SELECT (SELECT count(*) FROM pages),(SELECT count(*) FROM queue)", [], |r| Ok((r.get(0)?, r.get(1)?))).context("count pages"))
    }
}
