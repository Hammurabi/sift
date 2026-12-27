//! Page table, page text, and the single writer that keeps them in step with the index.

use crate::{embed::{code, Embedder}, html::{Kind, Passage}, index::{self, Index, IndexWriter, Mode, Scope}, query::{self, Ask, Sort}, queue, rans, segment::Doc, sources::Sources, squeeze::{self, Parts}, words::words};
use anyhow::{ensure, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::{collections::{HashMap, HashSet}, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};

pub fn now() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) }

fn connect(dir: &Path) -> Result<Connection> {
    let db = Connection::open(dir.join("pages.db"))?;
    db.busy_timeout(Duration::from_secs(30))?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536; PRAGMA temp_store=MEMORY;")?;
    Ok(db)
}

/// One compressed record per page. Large database pages waste little space on
/// records of a few kilobytes, and rows arrive in order.
fn connect_text(dir: &Path) -> Result<Connection> {
    let db = Connection::open(dir.join("text.db"))?;
    db.busy_timeout(Duration::from_secs(30))?;
    db.execute_batch("PRAGMA page_size=65536; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-16384;")?;
    let made = format!("2-{}-{}", squeeze::fingerprint(), rans::fingerprint());
    if db.query_row("SELECT count(*) FROM sqlite_schema WHERE name='model'", [], |r| r.get::<_, i64>(0))? == 0 {
        db.execute_batch("CREATE TABLE IF NOT EXISTS text(id INTEGER PRIMARY KEY, body BLOB NOT NULL); CREATE TABLE IF NOT EXISTS model(name TEXT PRIMARY KEY);")?;
        db.execute("INSERT INTO model SELECT ? WHERE NOT EXISTS (SELECT 1 FROM model)", [&made])?;
    }
    let name: String = db.query_row("SELECT name FROM model", [], |r| r.get(0))?;
    ensure!(name == made, "{} was written by another SIFT version. Run `export` with that version, then `import` the file into a new folder", dir.display());
    Ok(db)
}

/// Addresses and titles are in the page record. `url` is a short hash of the
/// address, so a match is always checked against the record itself.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pages(id INTEGER PRIMARY KEY, url INTEGER NOT NULL, hash INTEGER NOT NULL, site INTEGER NOT NULL,
  lang TEXT NOT NULL, fetched INTEGER NOT NULL, refs INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS pages_url ON pages(url);
CREATE INDEX IF NOT EXISTS pages_hash ON pages(hash & 4294967295);
CREATE TABLE IF NOT EXISTS imports(name TEXT PRIMARY KEY, lines INTEGER NOT NULL, done INTEGER NOT NULL);";

fn prepare(db: &Connection) -> Result<()> { Ok(db.execute_batch(&[SCHEMA, index::SCHEMA, queue::SCHEMA].concat())?) }
fn short(url: &str) -> i64 { queue::key(url) & 0xffff_ffff }

/// What a page record holds. The first passage carries the address and date.
/// The title is kept apart only when the page text does not begin with it.
pub struct Stored { pub url: String, pub title: String, pub published: String, pub parts: Parts }

const WITH_TITLE: u64 = 5;
const PLAIN: u64 = 6;

impl Stored {
    fn pack(url: &str, title: &str, published: &str, lang: &str, passages: &[Passage]) -> Vec<u8> {
        let inside = passages.first().is_some_and(|p| p.kind == Kind::Title && p.text == title);
        let mut parts: Parts = vec![(if inside { PLAIN } else { WITH_TITLE }, published.to_owned(), url.to_owned())];
        if !inside { parts.push((0, String::new(), title.to_owned())); }
        parts.extend(passages.iter().map(|p| (p.kind as u64, p.heading.clone(), p.text.clone())));
        squeeze::model().pack(&parts, lang)
    }
    fn new(mut parts: Parts) -> Result<Self> {
        ensure!(!parts.is_empty(), "empty page record");
        let (kind, published, url) = parts.remove(0);
        let title = parts.first().map_or(String::new(), |p| p.2.clone());
        if kind == WITH_TITLE && !parts.is_empty() { parts.remove(0); }
        Ok(Self { url, title, published, parts })
    }
    pub fn unpack(body: &[u8]) -> Result<Self> { Self::new(squeeze::model().unpack(body)?) }
    /// Read the address, the title and the given passages, in that order.
    pub fn pick(body: &[u8], passages: &[usize]) -> Result<Self> {
        // Nearly every title opens the text, so one reading usually does.
        for skip in [1, 2] {
            let mut want: Vec<usize> = passages.iter().map(|p| p + skip).chain([0, 1]).collect();
            want.sort_unstable();
            want.dedup();
            let found = squeeze::model().pick(body, &want)?;
            if skip == 1 && found.first().is_some_and(|p| p.0 == WITH_TITLE) { continue; }
            let parts = passages.iter().filter_map(|p| found.get(want.binary_search(&(p + skip)).ok()?).cloned()).collect();
            return Ok(Self { parts, ..Self::new(found)? });
        }
        unreachable!()
    }
    fn address(body: &[u8]) -> Result<String> { Ok(squeeze::model().pick(body, &[0])?.pop().context("empty page record")?.2) }
    /// The address and date alone, without the title.
    fn first(body: &[u8]) -> Result<Self> {
        let (_, published, url) = squeeze::model().pick(body, &[0])?.pop().context("empty page record")?;
        Ok(Self { url, title: String::new(), published, parts: vec![] })
    }
}

fn body(text: &Connection, id: i64) -> Result<Option<Vec<u8>>> {
    Ok(text.prepare_cached("SELECT body FROM text WHERE id=?")?.query_row([id], |r| r.get(0)).optional()?)
}

/// One page ready to store. Everything costly happens on the caller's threads.
pub struct Ready { pub url: String, site: String, lang: String, trust: u64, pub hash: i64, doc: Doc, body: Vec<u8>, pub rendered: bool }

impl Ready {
    #[allow(clippy::too_many_arguments)]
    pub fn new(model: &Embedder, url: String, title: String, site: String, lang: String, published: String, trust: u64, mut passages: Vec<Passage>) -> Self {
        use sha2::{Digest, Sha256};
        // Markup that a site or a dump left in its text is not stored or searched.
        let title = crate::html::finish(&title, Kind::Title);
        for p in &mut passages { p.text = crate::html::finish(&p.text, p.kind); p.heading = crate::html::finish(&p.heading, Kind::Heading); }
        passages.retain(|p| !p.text.trim().is_empty());
        let mut h = Sha256::new();
        for p in &passages { h.update(p.heading.as_bytes()); h.update([0]); h.update(p.text.as_bytes()); h.update([1]); }
        let hash = i64::from_le_bytes(h.finalize()[..8].try_into().unwrap());
        let body = Stored::pack(&url, &title, &published, &lang, &passages);
        let doc = Doc::new(&title, passages.iter().map(|p| {
            // Each passage carries its page title and heading, so "soak overnight" keeps its subject.
            let context = if p.text == title { title.clone() } else { format!("{title}. {}. {}", p.heading, p.text) };
            (p.kind as u8, p.heading.as_str(), p.text.as_str(), code(&model.embed(&context)))
        }));
        Self { url, site, lang, trust, hash, doc, body, rendered: false }
    }
}

pub struct Writer { pub db: Connection, text: Connection, index: IndexWriter, sites: HashMap<String, (i64, u64)>, pub pending: usize }

impl Writer {
    pub fn open(dir: &Path, index: Arc<Index>, ram_mb: usize) -> Result<Self> {
        let db = connect(dir)?;
        prepare(&db)?;
        let text = connect_text(dir)?;
        let index = IndexWriter::open(index, &db, ram_mb)?;
        let sites = db.prepare("SELECT name,id,trust FROM sites")?.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?.collect::<rusqlite::Result<_>>()?;
        db.execute_batch("BEGIN IMMEDIATE")?;
        text.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self { db, text, index, sites, pending: 0 })
    }

    /// The number of a site, created on first use. Trust follows the site list.
    pub fn site(&mut self, name: &str, trust: u64) -> Result<i64> {
        if let Some(&(id, t)) = self.sites.get(name) { if t == trust { return Ok(id); } }
        let id = self.db.query_row("INSERT INTO sites(name,trust) VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET trust=?2 RETURNING id", params![name, trust], |r| r.get(0))?;
        self.sites.insert(name.to_owned(), (id, trust));
        Ok(id)
    }

    pub fn url(&self, page: i64) -> Result<Option<String>> { body(&self.text, page)?.map(|b| Stored::address(&b)).transpose() }
    pub fn hash(&self, page: i64) -> Result<Option<i64>> { Ok(self.db.prepare_cached("SELECT hash FROM pages WHERE id=?")?.query_row([page], |r| r.get(0)).optional()?) }

    /// Returns the page id, or None if another page already has the same content.
    pub fn put(&mut self, p: Ready) -> Result<Option<u64>> {
        let ids = |sql: &str, key: i64| -> Result<Vec<i64>> { Ok(self.db.prepare_cached(sql)?.query_map([key], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?) };
        let key = short(&p.url);
        let mut old = None;
        for id in ids("SELECT id FROM pages WHERE url=?", key)? { if self.url(id)?.as_deref() == Some(&p.url) { old = Some(id); } }
        for id in ids("SELECT id FROM pages WHERE hash & 4294967295 = ?", p.hash & 0xffff_ffff)? {
            if Some(id) != old && self.hash(id)? == Some(p.hash) { return Ok(None); }
        }
        let site = self.site(&p.site, p.trust)?;
        let id: i64 = self.db.prepare_cached("INSERT INTO pages(id,url,hash,site,lang,fetched) VALUES(?1,?2,?3,?4,?5,?6)
            ON CONFLICT(id) DO UPDATE SET hash=?3,site=?4,lang=?5,fetched=?6 RETURNING id")?
            .query_row(params![old, key, p.hash, site, p.lang, now()], |r| r.get(0))?;
        self.text.prepare_cached("INSERT OR REPLACE INTO text(id,body) VALUES(?,?)")?.execute(params![id, p.body])?;
        self.index.put(&self.db, u32::try_from(id).context("too many pages")?, site as u32, p.doc)?;
        self.pending += 1;
        Ok(Some(id as u64))
    }

    pub fn remove(&mut self, page: i64) -> Result<()> {
        self.db.execute("DELETE FROM pages WHERE id=?", [page])?;
        self.text.execute("DELETE FROM text WHERE id=?", [page])?;
        self.index.remove(page as u32);
        self.pending += 1;
        Ok(())
    }

    /// Move one address from page to page. A page that no address leads to is removed.
    pub fn refer(&mut self, from: Option<i64>, to: Option<i64>) -> Result<()> {
        if from == to { return Ok(()); }
        if let Some(p) = to { self.db.prepare_cached("UPDATE pages SET refs=refs+1 WHERE id=?")?.execute([p])?; }
        if let Some(p) = from {
            let left: Option<i64> = self.db.prepare_cached("UPDATE pages SET refs=refs-1 WHERE id=? RETURNING refs")?.query_row([p], |r| r.get(0)).optional()?;
            if left.is_some_and(|n| n <= 0) { self.remove(p)?; }
        }
        Ok(())
    }

    /// Index files first, then text, then the page table that names them. A crash
    /// in between leaves data without a page, which search ignores and the next
    /// write replaces.
    pub fn commit(&mut self) -> Result<()> {
        self.index.prepare(&self.db)?;
        self.save("COMMIT; BEGIN IMMEDIATE")
    }
    fn save(&mut self, how: &str) -> Result<()> {
        self.text.execute_batch(how)?;
        self.db.execute_batch(how)?;
        self.index.committed(&self.db)?;
        self.pending = 0;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.commit()?;
        // Merging can continue in steps, so finish every step that is due.
        while self.index.settle(&self.db)? { self.save("COMMIT; BEGIN IMMEDIATE")?; }
        self.text.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE)")?;
        self.db.execute_batch("COMMIT; PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }
}

#[derive(Serialize)]
pub struct Found { pub kind: &'static str, pub heading: String, pub text: String }

impl From<(u64, String, String)> for Found {
    /// A stored passage as it is shown. Pages stored before markup was cleaned on the way in are cleaned here.
    fn from((kind, heading, text): (u64, String, String)) -> Self {
        let k = Kind::from(kind);
        Found { kind: Kind::name(kind), heading: crate::html::plain(&heading, Kind::Heading), text: crate::html::plain(&text, k) }
    }
}

#[derive(Serialize)]
pub struct Result_ {
    pub rank: usize, pub url: String, pub title: String, pub site: String, pub lang: String, pub published: String,
    /// Day the page was last read, YYYY-MM-DD.
    pub fetched: String,
    /// The published date where there is one, else the fetched date. Date filters and sorting use this.
    pub date: String,
    pub score: f32, pub trust: u64, pub categories: Vec<String>, pub passages: Vec<Found>,
}

#[derive(Serialize)]
pub struct Answer {
    pub query: String, pub elapsed_ms: f64, pub more: bool,
    /// The words searched for, without the filters.
    pub searched: String,
    pub offset: usize, pub limit: usize, pub next_offset: Option<usize>, pub sort: &'static str,
    pub results: Vec<Result_>,
}

/// A whole stored page, as the cached copy shows it.
#[derive(Serialize)]
pub struct Page {
    pub url: String, pub title: String, pub site: String, pub lang: String, pub published: String, pub fetched: String,
    pub trust: u64, pub categories: Vec<String>, pub passages: Vec<Found>,
}

/// Candidate pages read for each search, at most.
const CANDIDATES: usize = 2_000;

pub struct Reader {
    dir: PathBuf, pub index: Arc<Index>, pub model: Arc<Embedder>, pub sources: Arc<Sources>,
    idle: Mutex<Vec<(Connection, Connection)>>, checked: Mutex<Instant>,
}

/// One page that passed every filter, with what sorting and showing it need.
struct Pick { site: u32, lang: String, fetched: i64, date: String, body: Option<Vec<u8>>, g: index::Group }

impl Reader {
    pub fn new(dir: &Path, index: Arc<Index>, model: Arc<Embedder>, sources: Arc<Sources>) -> Result<Self> {
        let db = connect(dir)?;
        // Skip the write when a crawler already holds the database.
        if db.query_row("SELECT count(*) FROM sqlite_schema WHERE name='visits_next'", [], |r| r.get::<_, i64>(0))? == 0 { prepare(&db)?; }
        let text = connect_text(dir)?;
        index.refresh(&db)?;
        Ok(Self { dir: dir.to_owned(), index, model, sources, idle: vec![(db, text)].into(), checked: Instant::now().into() })
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection, &Connection) -> Result<T>) -> Result<T> {
        let idle = self.idle.lock().unwrap().pop();
        let db = match idle { Some(db) => db, None => (connect(&self.dir)?, connect_text(&self.dir)?) };
        let out = f(&db.0, &db.1);
        let mut idle = self.idle.lock().unwrap();
        if idle.len() < 16 { idle.push(db); }
        out
    }

    /// Categories of a site in the page table, from the site list. Sites the list
    /// no longer names, and Wikipedia languages under one entry, are found by host.
    pub fn categories(&self, name: &str) -> Vec<String> {
        let src = &self.sources;
        let at = src.named(name).or_else(|| src.find(&url::Url::parse(&format!("https://{name}/")).ok()?));
        at.map_or_else(Vec::new, |i| src.sites[i].categories.clone())
    }

    /// Sites a search may return, or None for all of them, and whether some of
    /// them are only partly inside the site filters, so each address needs checking.
    fn allowed(&self, snap: &index::Snapshot, a: &Ask) -> (Option<HashSet<u32>>, bool) {
        if a.sites.is_empty() && a.not_sites.is_empty() && a.categories.is_empty() && a.min_trust == 0 { return (None, false); }
        let mut partly = false;
        let ok = snap.sites().filter(|(_, (name, trust))| {
            let keep = *trust >= a.min_trust
                && (a.sites.is_empty() || a.sites.iter().any(|f| query::covers(f, name)))
                && !a.not_sites.iter().any(|f| query::holds(f, name))
                && (a.categories.is_empty() || self.categories(name).iter().any(|c| a.categories.contains(c)));
            if keep && (a.sites.iter().any(|f| query::covers(f, name) && !query::holds(f, name)) || a.not_sites.iter().any(|f| query::covers(f, name))) { partly = true; }
            keep
        }).map(|(id, _)| id).collect();
        (Some(ok), partly)
    }

    pub fn search(&self, a: &Ask, limit: usize, offset: usize, mode: Mode, trusted: bool) -> Result<Answer> {
        let start = Instant::now();
        self.with(|db, text| {
            // A crawler in another process commits without telling this one.
            let check = { let mut c = self.checked.lock().unwrap(); let old = c.elapsed() > Duration::from_secs(5); if old { *c = Instant::now(); } old };
            if check { self.index.refresh(db)?; }
            let snap = self.index.snapshot();
            let (sites, partly) = self.allowed(&snap, a);
            let scope = Scope {
                sites,
                must: a.must.iter().map(|w| words(w)).filter(|w| !w.is_empty()).collect(),
                not: a.not.iter().map(|w| words(w)).filter(|w| !w.is_empty()).collect(),
            };
            // Filters on part of a site, the title, the address or the date need the page record.
            // All but the title are in its first part, which reads fastest.
            let dated = a.after.is_some() || a.before.is_some() || a.sort != Sort::Relevance;
            let record = partly || dated || !a.in_title.is_empty() || !a.in_url.is_empty();
            let title_words: Vec<Vec<String>> = a.in_title.iter().map(|t| words(t)).collect();
            // One large site cannot fill the page while others have answers, unless the search names its sites.
            let varied = trusted && a.sort == Sort::Relevance && a.sites.is_empty();
            let want = offset + limit + 1;
            let mut picks: Vec<Pick> = Vec::new();
            let mut late = Vec::new();
            let mut per_site: HashMap<u32, usize> = HashMap::new();
            let mut get = db.prepare_cached("SELECT site,lang,fetched FROM pages WHERE id=?")?;
            let groups = if a.searchable() { index::search(&snap, &self.model, &a.text, mode, trusted, &scope) } else { vec![] };
            // Whether a page passes the filters that need its record, and its date.
            let check = |mut p: Pick| -> Result<Option<Pick>> {
                let Some(b) = &p.body else { return Ok(Some(p)) };
                let s = if a.in_title.is_empty() { Stored::first(b)? } else { Stored::pick(b, &[])? };
                p.date = query::calendar(&s.published).unwrap_or_else(|| query::day(p.fetched / 86_400));
                if a.after.as_ref().is_some_and(|x| p.date < *x) || a.before.as_ref().is_some_and(|x| p.date >= *x) { return Ok(None); }
                let url = s.url.to_lowercase();
                if !a.in_url.iter().all(|x| url.contains(x.as_str())) { return Ok(None); }
                if !title_words.is_empty() {
                    let t: HashSet<String> = words(&s.title).into_iter().collect();
                    if !title_words.iter().all(|w| w.iter().all(|x| t.contains(x))) { return Ok(None); }
                }
                if partly && (!a.sites.is_empty() && !a.sites.iter().any(|f| query::has_url(f, &s.url)) || a.not_sites.iter().any(|f| query::has_url(f, &s.url))) { return Ok(None); }
                Ok(Some(p))
            };
            let mut groups = groups.into_iter().take(CANDIDATES).peekable();
            while groups.peek().is_some() {
                if a.sort == Sort::Relevance && picks.len() >= want { break; }
                // Records are read in batches and opened in parallel. Without them, one page at a time.
                let batch = if !record { 1 } else if a.sort == Sort::Relevance { ((want - picks.len()) * 2).clamp(16, 256) } else { 256 };
                let mut rows = Vec::new();
                for g in groups.by_ref() {
                    let Some((site, lang, fetched)) = get.query_row([g.page as i64], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))).optional()? else { continue };
                    if !a.langs.is_empty() && !a.langs.contains(&lang) { continue; }
                    let kept = if record { match body(text, g.page as i64)? { Some(b) => Some(b), None => continue } } else { None };
                    rows.push(Pick { site, lang, fetched, date: String::new(), body: kept, g });
                    if rows.len() >= batch { break; }
                }
                let passed: Vec<Option<Pick>> = if record { rows.into_par_iter().map(check).collect::<Result<_>>()? } else { rows.into_iter().map(Some).collect() };
                for p in passed.into_iter().flatten() {
                    let n = per_site.entry(p.site).or_default();
                    *n += 1;
                    if varied && *n > 3 { late.push(p) } else { picks.push(p) }
                }
            }
            picks.extend(late);
            match a.sort {
                Sort::Relevance => {}
                Sort::Newest => picks.sort_by(|x, y| y.date.cmp(&x.date)),
                Sort::Oldest => picks.sort_by(|x, y| x.date.cmp(&y.date)),
            }
            let more = picks.len() > offset + limit;
            let chosen = picks.into_iter().skip(offset).take(limit).map(|p| Ok(match p.body { Some(_) => p, None => Pick { body: body(text, p.g.page as i64)?, ..p } })).collect::<Result<Vec<_>>>()?;
            let results = chosen.into_par_iter().enumerate().filter_map(|(i, p)| {
                let show: Vec<usize> = p.g.hits.iter().filter(|h| h.kind != 0).take(2).map(|h| h.part as usize).collect();
                let s = match Stored::pick(&p.body?, &show) { Ok(s) => s, Err(e) => return Some(Err(e)) };
                let passages = s.parts.into_iter().map(|x| Found::from(x)).collect();
                let site = snap.site(p.site).map_or(String::new(), |s| s.0.clone());
                let fetched = query::day(p.fetched / 86_400);
                let date = query::calendar(&s.published).unwrap_or_else(|| fetched.clone());
                Some(Ok(Result_ {
                    rank: offset + i + 1, url: s.url, title: crate::html::plain(&s.title, Kind::Title), categories: self.categories(&site), site, lang: p.lang, published: s.published,
                    fetched, date, score: p.g.score, trust: p.g.hits[0].trust, passages,
                }))
            }).collect::<Result<Vec<_>>>()?;
            Ok(Answer {
                query: String::new(), searched: a.text.clone(), elapsed_ms: start.elapsed().as_secs_f64() * 1e3, more,
                offset, limit, next_offset: more.then_some(offset + results.len()), sort: a.sort.name(), results,
            })
        })
    }

    /// Ways of writing the same address: with or without `www.`, `https`, and a final slash.
    fn spellings(url: &str) -> Vec<String> {
        let mut out = vec![url.trim().to_owned()];
        let Ok(u) = url::Url::parse(url.trim()) else { return out };
        let Some(host) = u.host_str() else { return out };
        let bare = host.strip_prefix("www.").unwrap_or(host);
        let path = u.path();
        let paths = if path == "/" { vec![path.to_owned()] } else if let Some(p) = path.strip_suffix('/') { vec![path.to_owned(), p.to_owned()] } else { vec![path.to_owned(), format!("{path}/")] };
        let tail = u.query().map_or(String::new(), |q| format!("?{q}"));
        for scheme in ["https", "http"] {
            for h in [bare.to_owned(), format!("www.{bare}")] {
                for p in &paths { out.push(format!("{scheme}://{h}{p}{tail}")); }
            }
        }
        out.dedup();
        let mut seen = HashSet::new();
        out.retain(|x| seen.insert(x.clone()));
        out
    }

    /// The stored copy of one address, every passage of it.
    pub fn page(&self, url: &str) -> Result<Option<Page>> {
        let spellings = Self::spellings(url);
        self.with(|db, text| {
            let mut rows = db.prepare_cached("SELECT id,site,lang,fetched FROM pages WHERE url=?")?;
            let mut found: Vec<(i64, u32, String, i64)> = Vec::new();
            for s in &spellings { found.extend(rows.query_map([short(s)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?); }
            // The address as given wins over another way of writing it.
            let mut best: Option<(usize, Stored, u32, String, i64)> = None;
            for (id, site, lang, fetched) in found {
                let Some(b) = body(text, id)? else { continue };
                let s = Stored::unpack(&b)?;
                let Some(rank) = spellings.iter().position(|x| *x == s.url) else { continue };
                if best.as_ref().is_none_or(|b| rank < b.0) { best = Some((rank, s, site, lang, fetched)); }
            }
            if let Some((_, s, site, lang, fetched)) = best {
                let snap = self.index.snapshot();
                let (name, trust) = snap.site(site).cloned().unwrap_or_default();
                return Ok(Some(Page {
                    url: s.url, title: crate::html::plain(&s.title, Kind::Title), categories: self.categories(&name), site: name, lang, published: s.published,
                    fetched: query::day(fetched / 86_400), trust,
                    passages: s.parts.into_iter().map(|x| Found::from(x)).collect(),
                }));
            }
            Ok(None)
        })
    }

    /// Pages stored for each site.
    pub fn site_pages(&self) -> Result<HashMap<String, i64>> {
        self.with(|db, _| {
            let mut q = db.prepare("SELECT s.name,count(*) FROM pages p JOIN sites s ON s.id=p.site GROUP BY p.site")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
    }

    /// Write every stored page as one line of JSON, exactly as it was saved.
    pub fn export(&self, mut out: impl std::io::Write) -> Result<usize> {
        self.with(|db, text| {
            let mut pages = db.prepare("SELECT p.id,s.name,p.lang FROM pages p JOIN sites s ON s.id=p.site ORDER BY p.id")?;
            let mut rows = pages.query([])?;
            let mut n = 0;
            loop {
                let mut batch = Vec::new();
                while batch.len() < 2_000 {
                    let Some(r) = rows.next()? else { break };
                    // A page removed just before a crash can be missing its text.
                    let Some(body) = body(text, r.get(0)?)? else { continue };
                    batch.push((r.get::<_, String>(1)?, r.get::<_, String>(2)?, body));
                }
                if batch.is_empty() { return Ok(n); }
                n += batch.len();
                let lines = batch.into_par_iter().map(|(site, lang, body)| {
                    let s = Stored::unpack(&body)?;
                    Ok(serde_json::json!({"url": s.url, "title": s.title, "site": site, "lang": lang, "published": s.published, "passages": s.parts}).to_string())
                }).collect::<Result<Vec<_>>>()?;
                for l in lines { writeln!(out, "{l}")?; }
            }
        })
    }

    pub fn counts(&self) -> Result<(i64, i64)> {
        self.with(|db, _| db.query_row(&format!("SELECT (SELECT count(*) FROM pages),{}", queue::COUNT), [], |r| Ok((r.get(0)?, r.get(1)?))).context("count pages"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ways_of_writing_an_address() {
        let s = Reader::spellings("https://huggingface.co");
        assert_eq!(s[0], "https://huggingface.co");
        assert!(s.contains(&"https://huggingface.co/".to_owned()) && s.contains(&"https://www.huggingface.co/".to_owned()) && s.contains(&"http://huggingface.co/".to_owned()));
        let s = Reader::spellings("http://www.who.int/news/?a=1");
        assert!(s.contains(&"https://who.int/news?a=1".to_owned()) && s.contains(&"https://www.who.int/news/?a=1".to_owned()));
        assert_eq!(Reader::spellings("not an address"), ["not an address"]);
    }
    #[test]
    fn records_give_back_address_title_and_passages() {
        let p = |kind, heading: &str, text: &str| Passage { kind, heading: heading.into(), text: text.into() };
        let own = [p(Kind::Title, "", "Soaking beans"), p(Kind::Text, "Before", "Soak overnight."), p(Kind::List, "Before", "Salt")];
        for (title, passages) in [("Soaking beans", &own[..]), ("Another title", &own[..]), ("Alone", &[]), ("", &own[1..])] {
            let b = Stored::pack("https://a.org/beans?x=1", title, "2024-05-01", "en", passages);
            let part = |p: &Passage| (p.kind as u64, p.heading.clone(), p.text.clone());
            for (s, want) in [(Stored::unpack(&b), vec![0, 1, 2]), (Stored::pick(&b, &[]), vec![]), (Stored::pick(&b, &[2, 0]), vec![2, 0]), (Stored::pick(&b, &[1]), vec![1])] {
                let s = s.unwrap();
                assert_eq!((s.url.as_str(), s.title.as_str(), s.published.as_str()), ("https://a.org/beans?x=1", title, "2024-05-01"));
                assert_eq!(s.parts, want.iter().filter_map(|&i| passages.get(i)).map(part).collect::<Parts>());
            }
        }
    }
}
