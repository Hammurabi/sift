//! arXiv, PubMed, Stack Exchange and Project Gutenberg, loaded from the bulk
//! downloads each offers for this purpose, so their sites are never crawled.

use crate::{embed::Embedder, html::{fragment, passages, Kind, Passage}, import::{http, web, Loader, Sink, BATCH}, sources::{Sources, RESEARCH}, store::Ready};
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{collections::VecDeque, io::{self, BufRead, BufReader, Read, Seek, SeekFrom}, sync::{atomic::{AtomicBool, Ordering::Relaxed}, Arc}, time::{Duration, Instant}};

/// A record as pages, before the model sees it, so parsing can be tested alone.
#[derive(Debug, Default)]
pub struct Item { pub url: String, pub title: String, pub site: String, pub lang: String, pub date: String, pub trust: u64, pub parts: Vec<Passage> }

fn ready(model: &Embedder, it: Item) -> Ready { Ready::new(model, it.url, it.title, it.site, it.lang, it.date, it.trust, it.parts) }

fn trust(sources: &Sources, host: &str, or: u64) -> u64 { sources.sites.iter().find(|s| s.host == host).map_or(or, |s| s.trust) }

fn pause(stop: &AtomicBool, d: Duration) {
    let end = Instant::now() + d;
    while !stop.load(Relaxed) && Instant::now() < end { std::thread::sleep(Duration::from_millis(100).min(end - Instant::now())); }
}

/// arXiv asks harvesters to leave a few seconds between requests.
const ARXIV_PAUSE: Duration = Duration::from_secs(3);
/// Books fetched from the Gutenberg mirror at once, and the gap between their starts.
const BOOKS: usize = 4;
const BOOK_PAUSE: Duration = Duration::from_millis(500);
/// A book is split into pages of about this much text, at a chapter where possible.
const PART: usize = 150_000;

impl<S: Sink> Loader<'_, S> {
    /// Every arXiv abstract, a month of changes at a time, through arXiv's OAI-PMH
    /// interface. Past months are done once; the current month is read again later.
    pub fn arxiv(&mut self) -> Result<()> {
        let client = http()?;
        let base = "https://oaipmh.arxiv.org/oai";
        let (model, trust) = (self.model, trust(self.sources, "arxiv.org", RESEARCH));
        let stop = self.stop.clone();
        let mut last = Instant::now() - ARXIV_PAUSE;
        let (ty, tm, _) = today();
        // Ask where arXiv's record of changes begins: September 2005 when written.
        let first = oai(&client, &format!("{base}?verb=Identify"), &stop, &mut last)?;
        let first = element(&first, "earliestDatestamp").map(text).unwrap_or_default();
        let num = |r: std::ops::Range<usize>| first.get(r).and_then(|x| x.parse::<u32>().ok());
        let (fy, fm, fd) = (num(0..4).unwrap_or(2005) as i32, num(5..7).unwrap_or(9), num(8..10).unwrap_or(16));
        let (mut y, mut m) = (fy, fm);
        while (y, m) <= (ty, tm) {
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            let name = format!("arxiv/{y:04}-{m:02}");
            if self.full() { return Ok(()); }
            if !self.sink.finished(&name)? {
                self.about = format!("arXiv, changes of {y}-{m:02}");
                let mut url = Some(format!("{base}?verb=ListRecords&metadataPrefix=arXiv&from={y:04}-{m:02}-{:02}&until={y:04}-{m:02}-{:02}", if (y, m) == (fy, fm) { fd } else { 1 }, days(y, m)));
                let mut queue: VecDeque<String> = VecDeque::new();
                self.feed(&name, BATCH, (ny, nm) <= (ty, tm), &mut |_| loop {
                    if let Some(r) = queue.pop_front() { return Ok(Some(r)); }
                    let Some(u) = url.take() else { return Ok(None) };
                    let body = oai(&client, &u, &stop, &mut last)?;
                    queue.extend(elements(&body, "record").into_iter().map(|r| r.1.to_owned()));
                    url = element(&body, "resumptionToken").map(str::trim).filter(|t| !t.is_empty())
                        .map(|t| format!("{base}?verb=ListRecords&resumptionToken={t}"));
                }, &|r| arxiv_record(r, trust).map(|it| ready(model, it)).into_iter().collect())?;
            }
            (y, m) = (ny, nm);
        }
        Ok(())
    }

    /// Every PubMed citation with an abstract: the yearly baseline, then the daily
    /// update files in order, so later versions of a citation replace earlier ones.
    pub fn pubmed(&mut self) -> Result<()> {
        let client = http()?;
        let base = "https://ftp.ncbi.nlm.nih.gov/pubmed/";
        let mut files = Vec::new();
        for dir in ["baseline/", "updatefiles/"] {
            let list = fetch(&client, &format!("{base}{dir}"))?;
            let mut names: Vec<String> = list.split("href=\"").skip(1).filter_map(|x| x.split('"').next())
                .filter(|f| f.starts_with("pubmed") && f.ends_with(".xml.gz")).map(|f| format!("{dir}{f}")).collect();
            names.sort();
            names.dedup();
            files.extend(names);
        }
        if files.is_empty() { bail!("PubMed lists no files"); }
        let (model, trust) = (self.model, trust(self.sources, "pubmed.ncbi.nlm.nih.gov", RESEARCH));
        let count = files.len();
        for (i, f) in files.iter().enumerate() {
            if self.full() { break; }
            let name = format!("pubmed/{}", f.rsplit('/').next().unwrap_or(f));
            if self.sink.finished(&name)? { continue; }
            self.about = format!("PubMed, file {} of {count}", i + 1);
            let remote = Remote::open(&client, &format!("{base}{f}"), self.stop.clone())?;
            let mut input = BufReader::with_capacity(1 << 20, flate2::read::MultiGzDecoder::new(BufReader::with_capacity(1 << 20, remote)));
            let mut raw = Vec::new();
            self.feed(&name, BATCH, true, &mut |_| {
                let mut rec = String::new();
                loop {
                    raw.clear();
                    if input.read_until(b'\n', &mut raw)? == 0 { return Ok(None); }
                    let line = String::from_utf8_lossy(&raw);
                    let t = line.trim_start();
                    if rec.is_empty() && !t.starts_with("<PubmedArticle>") { continue; }
                    rec.push_str(&line);
                    if t.starts_with("</PubmedArticle>") { return Ok(Some(rec)); }
                }
            }, &|r| pubmed_record(r, trust).map(|it| ready(model, it)).into_iter().collect())?;
        }
        Ok(())
    }

    /// The Stack Exchange sites in the source list, from the newest quarterly data
    /// dump on archive.org. Stack Exchange stopped posting the dump there itself in
    /// 2024; the community has posted each one there since, unchanged.
    pub fn stackexchange(&mut self, min_score: i64) -> Result<()> {
        let client = http()?;
        let found: Value = serde_json::from_str(&fetch(&client, "https://archive.org/advancedsearch.php?q=identifier%3Astackexchange_2*&fl%5B%5D=identifier&sort%5B%5D=identifier+desc&rows=20&output=json")?)?;
        let mut dumps: Vec<String> = found["response"]["docs"].as_array().into_iter().flatten().filter_map(|d| d["identifier"].as_str())
            .filter(|i| i.len() == 22 && i[14..].bytes().all(|b| b.is_ascii_digit())).map(str::to_owned).collect();
        dumps.sort_unstable_by(|a, b| b.cmp(a));
        let (dump, files) = dumps.iter().find_map(|d| {
            let meta: Value = serde_json::from_str(&fetch(&client, &format!("https://archive.org/metadata/{d}")).ok()?).ok()?;
            let files: Vec<(String, u64)> = meta["files"].as_array()?.iter().filter_map(|f| {
                let path = f["name"].as_str()?;
                path.ends_with(".7z").then(|| (path.to_owned(), f["size"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0)))
            }).collect();
            (files.len() > 100).then(|| (d.clone(), files))
        }).context("no Stack Exchange data dump found on archive.org")?;
        let mut sites: Vec<(String, String, String, u64, String, u64)> = self.sources.sites.iter().filter(|s| crate::sources::stack_exchange(&s.host))
            .filter_map(|s| {
                let (path, size) = files.iter().find(|f| f.0.rsplit('/').next() == Some(&format!("{}.7z", s.host)))?;
                Some((s.host.clone(), s.name.clone(), s.lang.clone(), s.trust, path.clone(), *size))
            }).collect();
        // Small sites first, so most of them are in long before Stack Overflow is.
        sites.sort_by_key(|s| s.5);
        let count = sites.len();
        for (i, (host, site, lang, trust, path, _)) in sites.into_iter().enumerate() {
            if self.full() { break; }
            let name = format!("stackexchange/{dump}/{host}");
            if self.sink.finished(&name)? { continue; }
            self.about = format!("Stack Exchange, {host}, site {} of {count}", i + 1);
            self.stack_site(&client, &format!("https://archive.org/download/{dump}/{path}"), &name, &host, &site, &lang, trust, min_score)?;
        }
        Ok(())
    }

    /// Answers come before their questions in the dump, so the posts are first put in
    /// a scratch database, then read back one question with its answers at a time.
    /// The scratch file is removed once the site is loaded.
    #[allow(clippy::too_many_arguments)]
    fn stack_site(&mut self, client: &reqwest::blocking::Client, url: &str, name: &str, host: &str, site: &str, lang: &str, trust: u64, min_score: i64) -> Result<()> {
        // Sorting a large site takes gigabytes, so wait for room before starting.
        while self.no_room() && !self.stop.load(Relaxed) { pause(&self.stop, Duration::from_secs(60)); }
        if self.stop.load(Relaxed) { return Ok(()); }
        std::fs::create_dir_all(&self.scratch)?;
        let path = self.scratch.join(format!("stackexchange-{host}.db"));
        let db = Connection::open(&path)?;
        db.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            CREATE TABLE IF NOT EXISTS posts(id INTEGER PRIMARY KEY, parent INTEGER, score INTEGER, accepted INTEGER, title TEXT, tags TEXT, date TEXT, body BLOB);
            CREATE TABLE IF NOT EXISTS state(k TEXT PRIMARY KEY, v TEXT);")?;
        let sorted = db.query_row("SELECT v FROM state WHERE k='source'", [], |r| r.get::<_, String>(0)).optional()?.is_some_and(|v| v == url);
        if !sorted {
            db.execute_batch("DELETE FROM posts; DELETE FROM state; DROP INDEX IF EXISTS answers;")?;
            let n = match self.sort_posts(&db, client, url, min_score) {
                Ok(n) => n,
                // A half-sorted file is no use later, and its space is what ran out.
                Err(e) => { drop(db); std::fs::remove_file(&path).ok(); return Err(e); }
            };
            if self.stop.load(Relaxed) { return Ok(()); }
            db.execute_batch("CREATE INDEX answers ON posts(parent, score)")?;
            db.execute("INSERT INTO state VALUES('source',?)", [url])?;
            if self.pool.is_none() { eprintln!("{host}: {n} posts sorted"); }
        }
        let loaded = {
            let mut list = db.prepare("SELECT id FROM posts WHERE parent IS NULL AND id>? ORDER BY id LIMIT 10000")?;
            let mut question = db.prepare("SELECT title,score,accepted,tags,date,body FROM posts WHERE id=?")?;
            let mut answers = db.prepare("SELECT score,id,body FROM posts WHERE parent=?1 ORDER BY id=?2 DESC, score DESC LIMIT 5")?;
            let (mut ids, mut after) = (VecDeque::<i64>::new(), 0);
            let model = self.model;
            self.feed(name, 500, true, &mut |skipping| {
                if ids.is_empty() {
                    ids.extend(list.query_map([after], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?);
                    if let Some(&l) = ids.back() { after = l; }
                }
                let Some(id) = ids.pop_front() else { return Ok(None) };
                if skipping { return Ok(Some(String::new())); }
                let (title, score, accepted, tags, date, body): (String, i64, Option<i64>, String, String, Vec<u8>) =
                    question.query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
                let mut shown = Vec::new();
                for a in answers.query_map(params![id, accepted.unwrap_or(-1)], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?)))? {
                    let (s, aid, b) = a?;
                    shown.push(json!([s, Some(aid) == accepted, inflate(&b)?]));
                }
                Ok(Some(json!({"id": id, "title": title, "score": score, "tags": tags, "date": date, "body": inflate(&body)?, "answers": shown}).to_string()))
            }, &|r| stack_record(r, host, site, lang, trust).map(|it| ready(model, it)).into_iter().collect())?;
            !self.full()
        };
        drop(db);
        if loaded { std::fs::remove_file(&path).ok(); }
        Ok(())
    }

    /// Read Posts.xml out of a site's archive, over ranged requests, into the scratch database.
    fn sort_posts(&mut self, db: &Connection, client: &reqwest::blocking::Client, url: &str, min_score: i64) -> Result<usize> {
        use sevenz_rust2::{ArchiveReader, EntryDecision, Password};
        let remote = Remote::open(client, url, self.stop.clone())?;
        let mut archive = ArchiveReader::new(BufReader::with_capacity(4 << 20, remote), Password::empty()).map_err(|e| anyhow!("{url}: {e}"))?;
        let a = archive.archive();
        let block = |name: &str| a.files.iter().position(|f| f.name().eq_ignore_ascii_case(name)).and_then(|i| a.stream_map.file_block_index[i]);
        let posts = block("Posts.xml").context("the archive has no Posts.xml")?;
        let blocks: Vec<Option<usize>> = a.files.iter().enumerate().map(|(i, _)| a.stream_map.file_block_index[i]).collect();
        let names: Vec<String> = a.files.iter().map(|f| f.name().to_owned()).collect();
        let stop = self.stop.clone();
        let no_room = || self.no_room();
        let mut add = db.prepare("INSERT OR REPLACE INTO posts VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?;
        db.execute_batch("BEGIN")?;
        let (mut n, mut failure) = (0, None);
        archive.for_each_entries_with_decision(|entry, reader| {
            if stop.load(Relaxed) { return Ok(EntryDecision::Stop); }
            if !entry.name().eq_ignore_ascii_case("Posts.xml") {
                // Other tables in the same solid block must be decoded to reach the posts; others are skipped unread.
                let here = names.iter().position(|x| x == entry.name()).and_then(|i| blocks[i]);
                return Ok(if here == Some(posts) { EntryDecision::Continue } else { EntryDecision::SkipBlock });
            }
            let mut input = BufReader::with_capacity(1 << 20, reader);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                if input.read_until(b'\n', &mut raw)? == 0 { break; }
                if stop.load(Relaxed) { break; }
                let Some(p) = post(&String::from_utf8_lossy(&raw), min_score) else { continue };
                let body = match deflate(&p.body) { Ok(b) => b, Err(e) => { failure = Some(e); break } };
                if let Err(e) = add.execute(params![p.id, p.parent, p.score, p.accepted, p.title, p.tags, p.date, body]) { failure = Some(e.into()); break; }
                n += 1;
                if n % 20_000 == 0 && no_room() { failure = Some(anyhow!("the storage limit or minimum free space was reached while sorting")); break; }
            }
            Ok(EntryDecision::Stop)
        }).map_err(|e| anyhow!("{url}: {e}"))?;
        db.execute_batch("COMMIT")?;
        if let Some(e) = failure { return Err(e); }
        Ok(n)
    }

    /// Every text in the Project Gutenberg catalog, from Gutenberg's own mirror.
    /// Gutenberg bans automated use of its main site, which is therefore never crawled.
    pub fn gutenberg(&mut self) -> Result<()> {
        let client = http()?;
        let csv = fetch(&client, "https://www.gutenberg.org/cache/epub/feeds/pg_catalog.csv")?;
        let mut books = catalog(&csv)?;
        books.sort_by_key(|b| b.0);
        let (model, trust) = (self.model, trust(self.sources, "gutenberg.org", 70));
        self.about = format!("Project Gutenberg, {} books", books.len());
        let stop = self.stop.clone();
        let mut books = books.into_iter();
        let mut fetched: VecDeque<String> = VecDeque::new();
        // New books get higher numbers, so a later pass continues with just those.
        self.feed("gutenberg/books", 16, false, &mut |skipping| {
            if skipping { return Ok(books.next().map(|_| String::new())); }
            if fetched.is_empty() {
                // The mirror sends each book slowly, so a few come at once, started apart.
                let group: Vec<(u64, Value)> = books.by_ref().take(BOOKS).collect();
                let texts: Vec<Result<String>> = std::thread::scope(|s| {
                    let (client, stop) = (&client, &stop);
                    let running: Vec<_> = group.iter().enumerate().map(|(i, b)| { let id = b.0; s.spawn(move || {
                        pause(stop, BOOK_PAUSE * i as u32);
                        book(client, id, stop)
                    }) }).collect();
                    running.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow!("a download stopped")))).collect()
                });
                for ((_, mut meta), text) in group.into_iter().zip(texts) {
                    meta["text"] = text?.into();
                    fetched.push_back(meta.to_string());
                }
            }
            Ok(fetched.pop_front())
        }, &|r| book_pages(r, trust).into_iter().map(|it| ready(model, it)).collect())
    }
}

/// A listing or catalog, tried a few times, since a connection now and then fails.
fn fetch(client: &reqwest::blocking::Client, url: &str) -> Result<String> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match client.get(url).timeout(Duration::from_secs(300)).send().and_then(|r| r.error_for_status()).and_then(|r| r.text()) {
            Ok(t) => return Ok(t),
            Err(e) if attempt >= 4 => return Err(e).with_context(|| url.to_owned()),
            Err(_) => std::thread::sleep(Duration::from_secs(5 * attempt)),
        }
    }
}

fn oai(client: &reqwest::blocking::Client, url: &str, stop: &AtomicBool, last: &mut Instant) -> Result<String> {
    for attempt in 1..=8u64 {
        pause(stop, ARXIV_PAUSE.saturating_sub(last.elapsed()));
        if stop.load(Relaxed) { bail!("stopped"); }
        *last = Instant::now();
        match client.get(url).timeout(Duration::from_secs(300)).send() {
            Ok(r) if matches!(r.status().as_u16(), 429 | 503) => {
                let wait = r.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(30u64);
                pause(stop, Duration::from_secs(wait.clamp(5, 600)));
            }
            Ok(r) if r.status().is_success() => match r.text() {
                Ok(t) => {
                    if let Some((attrs, msg)) = elements(&t, "error").first() {
                        if attr(attrs, "code").as_deref() != Some("noRecordsMatch") { bail!("arXiv: {}", text(msg)); }
                    }
                    return Ok(t);
                }
                Err(_) if attempt < 8 => pause(stop, Duration::from_secs(10 * attempt)),
                Err(e) => return Err(e.into()),
            },
            Ok(r) => bail!("arXiv answered {}", r.status()),
            Err(_) if attempt < 8 => pause(stop, Duration::from_secs(10 * attempt)),
            Err(e) => return Err(e.into()),
        }
    }
    bail!("arXiv did not answer")
}

fn book(client: &reqwest::blocking::Client, id: u64, stop: &AtomicBool) -> Result<String> {
    let url = format!("https://gutenberg.pglaf.org/cache/epub/{id}/pg{id}.txt");
    for attempt in 1..=4u64 {
        match client.get(&url).timeout(Duration::from_secs(120)).send() {
            // Some numbers are audio books or were withdrawn.
            Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => return Ok(String::new()),
            Ok(r) if r.status().is_success() => if let Ok(b) = r.bytes() { return Ok(String::from_utf8_lossy(&b).into_owned()) },
            _ => {}
        }
        if stop.load(Relaxed) || attempt == 4 { break; }
        pause(stop, Duration::from_secs(5 * attempt));
    }
    bail!("Gutenberg mirror did not send book {id}")
}

/// A file read over ranged requests: seekable, so a 7z archive can be opened where
/// its index is, and resumable, so a cut connection continues at the same byte.
pub struct Remote { client: reqwest::blocking::Client, url: String, len: u64, pos: u64, body: Option<reqwest::blocking::Response>, stop: Arc<AtomicBool> }

impl Remote {
    pub fn open(client: &reqwest::blocking::Client, url: &str, stop: Arc<AtomicBool>) -> Result<Self> {
        let r = client.get(url).header(reqwest::header::RANGE, "bytes=0-0").send()?.error_for_status()?;
        let len = r.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok()?.rsplit('/').next()?.parse().ok());
        let len = len.with_context(|| format!("{url} cannot be read in parts"))?;
        Ok(Self { client: client.clone(), url: url.to_owned(), len, pos: 0, body: None, stop })
    }

    fn once(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.body.is_none() {
            let r = self.client.get(&self.url).header(reqwest::header::RANGE, format!("bytes={}-", self.pos)).send().map_err(io::Error::other)?;
            if r.status() != reqwest::StatusCode::PARTIAL_CONTENT { return Err(io::Error::other(format!("answered {}", r.status()))); }
            self.body = Some(r);
        }
        let n = self.body.as_mut().map_or(Ok(0), |b| b.read(buf))?;
        if n == 0 { return Err(io::Error::other("the download was cut off")); }
        Ok(n)
    }
}

impl Read for Remote {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() { return Ok(0); }
        let mut tries = 0;
        loop {
            match self.once(buf) {
                Ok(n) => { self.pos += n as u64; return Ok(n); }
                Err(e) => {
                    self.body = None;
                    tries += 1;
                    if tries >= 8 || self.stop.load(Relaxed) { return Err(e); }
                    pause(&self.stop, Duration::from_secs((1u64 << tries).min(120)));
                }
            }
        }
    }
}

impl Seek for Remote {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to { SeekFrom::Start(p) => p as i128, SeekFrom::End(d) => self.len as i128 + d as i128, SeekFrom::Current(d) => self.pos as i128 + d as i128 };
        let p = u64::try_from(p).map_err(|_| io::Error::other("seek before the start"))?;
        if p != self.pos { self.body = None; self.pos = p; }
        Ok(p)
    }
}

fn deflate(b: &str) -> Result<Vec<u8>> {
    use std::io::Write;
    let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(b.as_bytes())?;
    Ok(z.finish()?)
}

fn inflate(b: &[u8]) -> rusqlite::Result<String> {
    let mut s = String::new();
    flate2::read::DeflateDecoder::new(b).read_to_string(&mut s).map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
    Ok(s)
}

fn today() -> (i32, u32, u32) {
    let days = crate::store::now() / 86_400;
    // Civil date from days since 1970, after Howard Hinnant.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((yoe + era * 400) as i32 + i32::from(m <= 2), m, d)
}

fn days(y: i32, m: u32) -> u32 {
    match m { 2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29, 2 => 28, 4 | 6 | 9 | 11 => 30, _ => 31 }
}

// Small, forgiving XML reading. These files are regular and large, so a full
// parser would only add cost.

/// Each `<tag ...>...</tag>` in order, as its attributes and its contents.
fn elements<'a>(s: &'a str, tag: &str) -> Vec<(&'a str, &'a str)> {
    let (open, close) = (format!("<{tag}"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        if !matches!(after.as_bytes().first(), Some(b'>' | b' ' | b'\n' | b'\r' | b'\t' | b'/')) { rest = after; continue; }
        let Some(gt) = after.find('>') else { break };
        let attrs = &after[..gt];
        if attrs.ends_with('/') { out.push((attrs, "")); rest = &after[gt + 1..]; continue; }
        let body = &after[gt + 1..];
        let Some(end) = body.find(&close) else { break };
        out.push((attrs, &body[..end]));
        rest = &body[end + close.len()..];
    }
    out
}

fn element<'a>(s: &'a str, tag: &str) -> Option<&'a str> { elements(s, tag).first().map(|e| e.1) }

fn attr(attrs: &str, name: &str) -> Option<String> {
    let key = format!(" {name}=");
    let at = attrs.find(&key)? + key.len();
    let quote = *attrs.as_bytes().get(at)?;
    if !matches!(quote, b'"' | b'\'') { return None; }
    let v = &attrs[at + 1..];
    Some(unescape(&v[..v.find(quote as char)?]))
}

/// Text without tags, entities resolved and white space collapsed.
fn text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut inside = false;
    for c in s.chars() {
        match c { '<' => inside = true, '>' if inside => inside = false, _ if !inside => out.push(c), _ => {} }
    }
    unescape(&out).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unescape(s: &str) -> String {
    if !s.contains('&') { return s.to_owned(); }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest.bytes().take(12).position(|b| b == b';');
        let c = end.and_then(|e| match &rest[1..e] {
            "amp" => Some('&'), "lt" => Some('<'), "gt" => Some('>'), "quot" => Some('"'), "apos" => Some('\''), "nbsp" => Some('\u{a0}'),
            e => e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")).map(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| e.strip_prefix('#').map(|d| d.parse().ok())).flatten().and_then(char::from_u32),
        });
        match (c, end) {
            (Some(c), Some(e)) => { out.push(c); rest = &rest[e + 1..]; }
            _ => { out.push('&'); rest = &rest[1..]; }
        }
    }
    out.push_str(rest);
    out
}

pub fn arxiv_record(r: &str, trust: u64) -> Option<Item> {
    let header = element(r, "header").unwrap_or("");
    if header.contains("status=\"deleted\"") || r.contains("<header status=\"deleted\"") { return None; }
    let meta = element(r, "arXiv")?;
    let id = text(element(meta, "id")?);
    let title = text(element(meta, "title")?);
    let summary = text(element(meta, "abstract")?);
    if id.is_empty() || title.is_empty() || summary.len() < 100 { return None; }
    let authors: Vec<String> = elements(meta, "author").into_iter().map(|(_, a)| {
        [element(a, "forenames"), element(a, "keyname")].into_iter().flatten().map(text).collect::<Vec<_>>().join(" ")
    }).filter(|a| !a.is_empty()).collect();
    let mut about = authors.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
    if authors.len() > 8 { about.push_str(" and others"); }
    for extra in [element(meta, "journal-ref").map(text), element(meta, "categories").map(|c| format!("arXiv {}", text(c)))].into_iter().flatten() {
        if !about.is_empty() { about.push_str(". "); }
        about.push_str(&extra);
    }
    let url = web(&format!("https://arxiv.org/abs/{id}"))?.to_string();
    Some(Item { url, parts: passages(&title, &about, [(Kind::Text, summary)]), title, site: "arxiv.org".into(), lang: "en".into(),
        date: element(meta, "created").map(text).unwrap_or_default(), trust })
}

pub fn pubmed_record(r: &str, trust: u64) -> Option<Item> {
    if r.contains(">Retracted Publication</PublicationType>") { return None; }
    let pmid = text(element(r, "PMID")?);
    let article = element(r, "Article")?;
    let title = text(element(article, "ArticleTitle")?);
    let blocks: Vec<(Kind, String)> = elements(element(article, "Abstract")?, "AbstractText").into_iter().filter_map(|(attrs, t)| {
        let t = text(t);
        if t.is_empty() { return None; }
        Some((Kind::Text, match attr(attrs, "Label") { Some(l) if !l.is_empty() && l != "UNLABELLED" => format!("{}: {t}", capital(&l)), _ => t }))
    }).collect();
    if title.is_empty() || blocks.iter().map(|b| b.1.len()).sum::<usize>() < 100 { return None; }
    let authors: Vec<String> = elements(element(article, "AuthorList").unwrap_or(""), "Author").into_iter().filter_map(|(_, a)| {
        element(a, "CollectiveName").map(text).or_else(|| Some(format!("{} {}", element(a, "ForeName").map(text).unwrap_or_default(), text(element(a, "LastName")?)).trim().to_owned()))
    }).collect();
    let journal = element(article, "Title").map(text).unwrap_or_default();
    let date = element(article, "PubDate").map(|d| {
        let year = element(d, "Year").map(text).or_else(|| element(d, "MedlineDate").map(|m| text(m).chars().take(4).collect())).unwrap_or_default();
        let month = element(d, "Month").map(text).and_then(|m| m.parse::<u32>().ok().or_else(|| month(&m)));
        let day = element(d, "Day").map(text).and_then(|d| d.parse::<u32>().ok());
        match (month, day) { (Some(m), Some(d)) => format!("{year}-{m:02}-{d:02}"), (Some(m), None) => format!("{year}-{m:02}"), _ => year }
    }).unwrap_or_default();
    let topics: Vec<String> = elements(r, "DescriptorName").into_iter().filter(|(a, _)| a.contains("MajorTopicYN=\"Y\"")).map(|(_, t)| text(t)).take(8).collect();
    let mut about = authors.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
    if authors.len() > 6 { about.push_str(" and others"); }
    for extra in [journal, date.chars().take(4).collect(), if topics.is_empty() { String::new() } else { format!("Topics: {}", topics.join(", ")) }] {
        if extra.is_empty() { continue; }
        if !about.is_empty() { about.push_str(". "); }
        about.push_str(&extra);
    }
    // The paper's own identifiers come before those of the works it cites.
    let ids = element(r, "PubmedData").and_then(|d| element(d, "ArticleIdList")).unwrap_or("");
    let doi = elements(ids, "ArticleId").into_iter().find(|(a, _)| attr(a, "IdType").as_deref() == Some("doi")).map(|(_, d)| text(d))
        .or_else(|| elements(article, "ELocationID").into_iter().find(|(a, _)| attr(a, "EIdType").as_deref() == Some("doi")).map(|(_, d)| text(d)));
    // The same address OpenAlex uses, so a paper in both is stored once.
    let url = doi.and_then(|d| web(&format!("https://doi.org/{}", d.to_ascii_lowercase())))
        .or_else(|| web(&format!("https://pubmed.ncbi.nlm.nih.gov/{pmid}/")))?.to_string();
    let lang = element(article, "Language").map(text).map(|l| language(&l).to_owned()).unwrap_or_default();
    Some(Item { url, parts: passages(&title, &about, blocks), title, site: "pubmed.ncbi.nlm.nih.gov".into(), lang, date, trust })
}

fn capital(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut c = lower.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn month(m: &str) -> Option<u32> {
    ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"].iter().position(|x| m.to_ascii_lowercase().starts_with(x)).map(|i| i as u32 + 1)
}

fn language(l: &str) -> &'static str {
    match l {
        "eng" => "en", "ger" => "de", "fre" => "fr", "spa" => "es", "ita" => "it", "por" => "pt", "rus" => "ru", "jpn" => "ja", "chi" => "zh",
        "ara" => "ar", "tur" => "tr", "per" => "fa", "kur" => "ku", "pol" => "pl", "dut" => "nl", "kor" => "ko", _ => "",
    }
}

struct Post { id: i64, parent: Option<i64>, score: i64, accepted: Option<i64>, title: String, tags: String, date: String, body: String }

/// One row of Posts.xml, if it is a question or answer worth keeping.
fn post(row: &str, min_score: i64) -> Option<Post> {
    let num = |k: &str| attr(row, k).and_then(|v| v.parse::<i64>().ok());
    let kind = num("PostTypeId")?;
    let score = num("Score").unwrap_or(0);
    if !matches!(kind, 1 | 2) || score < min_score { return None; }
    let parent = if kind == 2 { Some(num("ParentId")?) } else { None };
    let tags = attr(row, "Tags").unwrap_or_default().split(['<', '>', '|']).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(", ");
    Some(Post { id: num("Id")?, parent, score, accepted: num("AcceptedAnswerId"), title: attr(row, "Title").unwrap_or_default(), tags,
        date: attr(row, "CreationDate").unwrap_or_default().chars().take(10).collect(), body: attr(row, "Body")? })
}

/// A question with its accepted and best answers, as one page.
pub fn stack_record(r: &str, host: &str, site: &str, lang: &str, trust: u64) -> Option<Item> {
    let v: Value = serde_json::from_str(r).ok()?;
    let title = v["title"].as_str()?.trim().to_owned();
    if title.is_empty() { return None; }
    let mut blocks = fragment(v["body"].as_str()?);
    let answers = v["answers"].as_array().cloned().unwrap_or_default();
    for a in &answers {
        let (score, accepted) = (a[0].as_i64().unwrap_or(0), a[1].as_bool().unwrap_or(false));
        blocks.push((Kind::Heading, format!("{}, score {score}", if accepted { "Accepted answer" } else { "Answer" })));
        blocks.extend(fragment(a[2].as_str().unwrap_or("")));
    }
    let tags = v["tags"].as_str().unwrap_or("");
    let about = format!("Question with score {}, {} answers shown{}", v["score"].as_i64().unwrap_or(0), answers.len(),
        if tags.is_empty() { String::new() } else { format!(". Tags: {tags}") });
    let url = web(&format!("https://{host}/questions/{}", v["id"].as_i64()?))?.to_string();
    Some(Item { url, parts: passages(&title, &about, blocks), title, site: site.to_owned(), lang: lang.to_owned(),
        date: v["date"].as_str().unwrap_or("").to_owned(), trust })
}

/// The books of the Gutenberg catalog: number and details, texts only.
fn catalog(csv: &str) -> Result<Vec<(u64, Value)>> {
    let mut rows = csv_rows(csv).into_iter();
    let head = rows.next().context("empty Gutenberg catalog")?;
    let col = |n: &str| head.iter().position(|h| h.trim_start_matches('\u{feff}') == n).with_context(|| format!("Gutenberg catalog has no {n} column"));
    let (id, kind, issued, title, lang, authors, subjects) = (col("Text#")?, col("Type")?, col("Issued")?, col("Title")?, col("Language")?, col("Authors")?, col("Subjects")?);
    Ok(rows.filter(|r| r.get(kind).map(String::as_str) == Some("Text")).filter_map(|r| {
        let n = r.get(id)?.parse().ok()?;
        let g = |i: usize| r.get(i).cloned().unwrap_or_default();
        Some((n, json!({"id": n, "title": g(title).replace('\n', " "), "lang": g(lang), "authors": g(authors), "subjects": g(subjects), "issued": g(issued)})))
    }).collect())
}

fn csv_rows(s: &str) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut field) = (Vec::new(), Vec::new(), String::new());
    let (mut quoted, mut chars) = (false, s.chars().peekable());
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '"') if chars.peek() == Some(&'"') => { field.push('"'); chars.next(); }
            (true, '"') => quoted = false,
            (true, c) => field.push(c),
            (false, '"') => quoted = true,
            (false, ',') => row.push(std::mem::take(&mut field)),
            (false, '\n') => { row.push(std::mem::take(&mut field)); rows.push(std::mem::take(&mut row)); }
            (false, '\r') => {}
            (false, c) => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() { row.push(field); rows.push(row); }
    rows
}

/// A book as pages of about PART bytes, each starting at a chapter where one is near.
pub fn book_pages(r: &str, trust: u64) -> Vec<Item> {
    let Ok(v) = serde_json::from_str::<Value>(r) else { return Vec::new() };
    let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
    let (id, title, raw) = (v["id"].as_u64().unwrap_or(0), s("title"), s("text"));
    if id == 0 || title.is_empty() || raw.is_empty() { return Vec::new(); }
    // Keep the book, not the license around it.
    let start = raw.find("*** START OF").and_then(|i| raw[i..].find('\n').map(|n| i + n + 1)).unwrap_or(0);
    let end = raw[start..].find("*** END OF").map_or(raw.len(), |i| start + i);
    let body = raw[start..end].replace("\r\n", "\n");
    let mut parts: Vec<Vec<(Kind, String)>> = vec![Vec::new()];
    let mut size = 0;
    for para in body.split("\n\n") {
        let t = para.split_whitespace().collect::<Vec<_>>().join(" ");
        if t.is_empty() { continue; }
        let heading = t.len() < 80 && t.chars().any(char::is_alphabetic) && (t.chars().filter(|c| c.is_alphabetic()).all(char::is_uppercase)
            || ["chapter", "book ", "part ", "act ", "scene ", "volume "].iter().any(|w| t.to_lowercase().starts_with(w)));
        if size > PART && (heading || size > PART * 4 / 3) { parts.push(Vec::new()); size = 0; }
        size += t.len();
        parts.last_mut().unwrap().push((if heading { Kind::Heading } else { Kind::Text }, t));
    }
    if body.len() < 2_000 { return Vec::new(); }
    let authors = s("authors");
    let mut about = if authors.is_empty() { String::new() } else { format!("By {authors}") };
    let subjects = s("subjects");
    if !subjects.is_empty() { about.push_str(&format!("{}{}", if about.is_empty() { "" } else { ". " }, subjects.replace(';', ","))); }
    let about: String = about.chars().take(400).collect();
    let n = parts.len();
    let lang = s("lang").split(';').next().unwrap_or("").trim().to_owned();
    parts.into_iter().enumerate().filter_map(|(i, blocks)| {
        let (name, url) = if n == 1 { (title.clone(), format!("https://www.gutenberg.org/ebooks/{id}")) }
            else { (format!("{title} (part {} of {n})", i + 1), format!("https://www.gutenberg.org/ebooks/{id}#part-{}", i + 1)) };
        Some(Item { parts: passages(&name, &about, blocks), url: web(&url)?.to_string(), title: name, site: "gutenberg.org".into(), lang: lang.clone(), date: s("issued"), trust })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_reading() {
        assert_eq!(unescape("a &amp; b &lt;i&gt; &#34;q&#34; &#xA;&#x2014; &bogus; &"), "a & b <i> \"q\" \n\u{2014} &bogus; &");
        assert_eq!(text("<i>Hello</i>   <sup>2</sup>&amp;\n world"), "Hello 2& world");
        let x = "<a><id>1</id><identifier>no</identifier><b k=\"v &amp; w\" j='x'>in</b><c/></a>";
        assert_eq!(element(x, "id"), Some("1"));
        assert_eq!(element(x, "identifier"), Some("no"));
        let b = elements(x, "b");
        assert_eq!((attr(b[0].0, "k").as_deref(), attr(b[0].0, "j").as_deref(), b[0].1), (Some("v & w"), Some("x"), "in"));
        assert_eq!(elements(x, "c").len(), 1);
    }

    #[test]
    fn dates() {
        assert_eq!(days(2024, 2), 29);
        assert_eq!(days(1900, 2), 28);
        let (y, m, d) = today();
        assert!(y >= 2025 && (1..=12).contains(&m) && (1..=31).contains(&d));
    }

    #[test]
    fn arxiv_records() {
        let r = r#"<header><identifier>oai:arXiv.org:0803.0966</identifier></header><metadata><arXiv xmlns="http://arxiv.org/OAI/arXiv/">
        <id>0803.0966</id><created>2008-03-06</created><authors><author><keyname>Hahsler</keyname><forenames>Michael</forenames></author></authors>
        <title>New probabilistic
          interest measures</title><categories>cs.DB stat.ML</categories><journal-ref>Intelligent Data Analysis, 2007</journal-ref>
        <abstract>  Mining association rules is an important technique for discovering meaningful patterns in transaction databases &amp; more.</abstract></arXiv></metadata>"#;
        let it = arxiv_record(r, 95).unwrap();
        assert_eq!((it.url.as_str(), it.title.as_str(), it.date.as_str()), ("https://arxiv.org/abs/0803.0966", "New probabilistic interest measures", "2008-03-06"));
        let all: String = it.parts.iter().map(|p| p.text.clone()).collect::<Vec<_>>().join("|");
        assert!(all.contains("Michael Hahsler. Intelligent Data Analysis, 2007. arXiv cs.DB stat.ML") && all.contains("databases & more."), "{all}");
        assert!(arxiv_record(r#"<header status="deleted"><identifier>x</identifier></header>"#, 95).is_none());
    }

    #[test]
    fn pubmed_records() {
        let r = r#"<PubmedArticle><MedlineCitation><PMID Version="1">21330927</PMID><Article PubModel="Print"><Journal><JournalIssue><PubDate><Year>2011</Year><Month>May</Month></PubDate></JournalIssue>
        <Title>Ear and hearing</Title></Journal><ArticleTitle>Weighting function-based mapping of <i>descriptors</i>.</ArticleTitle>
        <ELocationID EIdType="doi" ValidYN="Y">10.1097/AUD.0b013e318202b7ca</ELocationID><Abstract>
        <AbstractText Label="OBJECTIVES" NlmCategory="OBJECTIVE">The frequency-gain curve is among the most important parameters to consider when fitting hearing aids.</AbstractText>
        <AbstractText Label="DESIGN">Ten listeners rated curves.</AbstractText></Abstract>
        <AuthorList><Author><LastName>Sabin</LastName><ForeName>Andrew T</ForeName></Author></AuthorList><Language>eng</Language></Article>
        <MeshHeadingList><MeshHeading><DescriptorName UI="D006310" MajorTopicYN="Y">Hearing Aids</DescriptorName></MeshHeading></MeshHeadingList></MedlineCitation>
        <PubmedData><ArticleIdList><ArticleId IdType="pubmed">21330927</ArticleId></ArticleIdList><ReferenceList><Reference><ArticleIdList><ArticleId IdType="doi">10.1/other</ArticleId></ArticleIdList></Reference></ReferenceList></PubmedData></PubmedArticle>"#;
        let it = pubmed_record(r, 95).unwrap();
        assert_eq!((it.url.as_str(), it.lang.as_str(), it.date.as_str()), ("https://doi.org/10.1097/aud.0b013e318202b7ca", "en", "2011-05"));
        assert_eq!(it.title, "Weighting function-based mapping of descriptors.");
        let all: String = it.parts.iter().map(|p| p.text.clone()).collect::<Vec<_>>().join("|");
        assert!(all.contains("Objectives: The frequency-gain") && all.contains("Andrew T Sabin. Ear and hearing. 2011. Topics: Hearing Aids"), "{all}");
        let no_doi = r.replace("<ELocationID EIdType=\"doi\" ValidYN=\"Y\">10.1097/AUD.0b013e318202b7ca</ELocationID>", "");
        assert_eq!(pubmed_record(&no_doi, 95).unwrap().url, "https://pubmed.ncbi.nlm.nih.gov/21330927/");
        assert!(pubmed_record(&r.replace("<ArticleIdList>", "<PublicationType>Retracted Publication</PublicationType><ArticleIdList>"), 95).is_none());
    }

    #[test]
    fn stack_exchange_posts() {
        let q = r#"  <row Id="4794" PostTypeId="1" AcceptedAnswerId="4795" CreationDate="2017-10-25T09:45:31.790" Score="3" Body="&lt;p&gt;Why does Cura flatten the first layer of round objects touching the plate?&lt;/p&gt;&#xA;" Title="Why Cura flattens first layer?" Tags="&lt;ultimaker-cura&gt;&lt;g-code&gt;" AnswerCount="1" />"#;
        let p = post(q, 1).unwrap();
        assert_eq!((p.id, p.parent, p.accepted, p.tags.as_str(), p.date.as_str()), (4794, None, Some(4795), "ultimaker-cura, g-code", "2017-10-25"));
        assert!(p.body.starts_with("<p>Why"));
        assert!(post(&q.replace("Score=\"3\"", "Score=\"0\""), 1).is_none());
        let a = post(r#"  <row Id="4795" PostTypeId="2" ParentId="4794" Score="5" Body="&lt;p&gt;It is the elephant foot effect; lower the bed temperature.&lt;/p&gt;" />"#, 1).unwrap();
        assert_eq!(a.parent, Some(4794));
        let rec = json!({"id": 4794, "title": p.title, "score": 3, "tags": p.tags, "date": p.date, "body": p.body, "answers": [[5, true, a.body]]}).to_string();
        let it = stack_record(&rec, "3dprinting.stackexchange.com", "3dprinting.stackexchange.com", "", 40).unwrap();
        assert_eq!(it.url, "https://3dprinting.stackexchange.com/questions/4794");
        let ans = it.parts.iter().find(|x| x.text.contains("elephant")).unwrap();
        assert_eq!(ans.heading, "Accepted answer, score 5");
        assert!(it.parts.iter().any(|x| x.text.contains("Tags: ultimaker-cura, g-code")));
    }

    #[test]
    fn gutenberg_books() {
        let rows = csv_rows("Text#,Type,Issued,Title,Language,Authors,Subjects\n1,Text,1971-12-01,\"The \"\"Declaration\"\"\nof Independence\",en,\"Jefferson, Thomas\",History\n2,Sound,2000-01-01,Audio,en,,\n");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1][3], "The \"Declaration\"\nof Independence");
        let books = catalog("Text#,Type,Issued,Title,Language,Authors,Subjects\n1,Text,1971-12-01,\"The \"\"Declaration\"\"\nof Independence\",en,\"Jefferson, Thomas\",History\n2,Sound,2000-01-01,Audio,en,,\n").unwrap();
        assert_eq!(books.len(), 1);
        let chapter = "It was the best of times, it was the worst of times, it was the age of wisdom.\nAnd so on, for a good while longer.\n\n".repeat(1_500);
        let text = format!("Header and license\n*** START OF THE PROJECT GUTENBERG EBOOK X ***\nCHAPTER I\n\n{chapter}CHAPTER II\n\n{chapter}CHAPTER III\n\n{chapter}\n*** END OF THE PROJECT GUTENBERG EBOOK X ***\nLicense text");
        let mut meta = books[0].1.clone();
        meta["text"] = text.into();
        let pages = book_pages(&meta.to_string(), 70);
        assert!(pages.len() >= 2, "{}", pages.len());
        assert_eq!(pages[0].url, "https://www.gutenberg.org/ebooks/1#part-1");
        assert!(pages[0].title.starts_with("The \"Declaration\" of Independence (part 1 of"));
        assert!(pages[1].parts.iter().any(|p| p.heading.starts_with("CHAPTER")));
        assert!(pages.iter().all(|p| p.parts.iter().all(|x| !x.text.contains("License"))));
        assert!(pages[0].parts.iter().any(|p| p.text.contains("By Jefferson, Thomas. History")));
    }
}
