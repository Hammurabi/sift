//! Bulk loaders: OpenAlex, Wikipedia search dumps and plain JSON Lines.

use crate::{embed::Embedder, html::{passages, Kind, Passage}, sources::{Sources, RESEARCH}, store::{Ready, Writer}};
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::{io::{BufRead, BufReader, Read}, path::Path, sync::{atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}, mpsc::{sync_channel, Receiver, SyncSender}, Arc}, time::{Duration, Instant}};
use url::Url;

/// Where loaded pages go: straight into a writer, or to the crawler, which stores
/// them between its own pages.
pub trait Sink {
    /// Lines of this input already stored, or for whole loads the time they finished.
    fn lines(&mut self, name: &str) -> Result<usize>;
    fn finished(&mut self, name: &str) -> Result<bool>;
    /// Store pages and how far the input has been read, in the same commit. Returns how many were kept.
    fn store(&mut self, pages: Vec<Ready>, name: &str, lines: usize, done: bool, about: &str) -> Result<usize>;
    /// Read this input from the start next time.
    fn forget(&mut self, name: &str) -> Result<()>;
}

fn progress(db: &Connection, name: &str) -> Result<Option<(usize, bool)>> {
    Ok(db.query_row("SELECT lines,done FROM imports WHERE name=?", [name], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

pub fn mark(db: &Connection, name: &str, lines: usize, done: bool) -> Result<()> {
    db.execute("INSERT INTO imports(name,lines,done) VALUES(?1,?2,?3) ON CONFLICT(name) DO UPDATE SET lines=max(lines,?2),done=?3", params![name, lines, done])?;
    Ok(())
}

impl Sink for Writer {
    fn lines(&mut self, name: &str) -> Result<usize> { Ok(progress(&self.db, name)?.map_or(0, |p| p.0)) }
    fn finished(&mut self, name: &str) -> Result<bool> { Ok(progress(&self.db, name)?.is_some_and(|p| p.1)) }
    fn store(&mut self, pages: Vec<Ready>, name: &str, lines: usize, done: bool, _: &str) -> Result<usize> {
        let mut kept = 0;
        for r in pages { if self.put(r)?.is_some() { kept += 1; } }
        mark(&self.db, name, lines, done)?;
        if self.pending >= 50_000 { self.commit()?; }
        Ok(kept)
    }
    fn forget(&mut self, name: &str) -> Result<()> { self.db.execute("DELETE FROM imports WHERE name=?", [name])?; Ok(()) }
}

/// Pages on their way to the crawler, with how far their input has been read.
pub struct Batch { pub pages: Vec<Ready>, pub name: String, pub lines: usize, pub done: bool, pub about: String }

/// Sends loaded pages to the crawler. Progress is read from the data folder,
/// where the crawler writes it once the pages before it are stored.
pub struct Feed { db: Connection, tx: SyncSender<Batch> }

impl Sink for Feed {
    fn lines(&mut self, name: &str) -> Result<usize> { Ok(progress(&self.db, name)?.map_or(0, |p| p.0)) }
    fn finished(&mut self, name: &str) -> Result<bool> { Ok(progress(&self.db, name)?.is_some_and(|p| p.1)) }
    fn store(&mut self, pages: Vec<Ready>, name: &str, lines: usize, done: bool, about: &str) -> Result<usize> {
        let n = pages.len();
        self.tx.send(Batch { pages, name: name.to_owned(), lines, done, about: about.to_owned() }).map_err(|_| anyhow::anyhow!("the crawler stopped"))?;
        Ok(n)
    }
    fn forget(&mut self, _: &str) -> Result<()> { bail!("files are only imported with the import command") }
}

/// What the crawler loads besides crawling.
pub struct Plan { pub wikipedia: Vec<String>, pub openalex: Option<u64> }

/// A Wikipedia language is loaded again once its last full load is this old.
const REFRESH: i64 = 30 * 86_400;

/// Load Wikipedia and OpenAlex while the crawler runs, one file at a time, straight
/// from the download. Nothing is written to disk but the pages themselves, and an
/// interrupted file continues where it stopped.
pub fn background(dir: &Path, model: Arc<Embedder>, sources: Arc<Sources>, stop: Arc<AtomicBool>, plan: Plan) -> Result<Receiver<Batch>> {
    let db = Connection::open_with_flags(dir.join("pages.db"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(30))?;
    let (tx, rx) = sync_channel(1);
    // Half the threads, at low priority, so loading uses only what crawling leaves.
    let threads = (rayon::current_num_threads() / 2).max(1);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|i| format!("loader-{i}")).start_handler(|_| {
        #[cfg(target_os = "linux")]
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10); }
    }).build()?;
    std::thread::spawn(move || pool.install(|| {
        let mut l = Loader::new(Feed { db, tx }, &model, &sources, stop.clone(), usize::MAX);
        while !stop.load(Relaxed) {
            let mut failed = false;
            for lang in &plan.wikipedia {
                if stop.load(Relaxed) { return; }
                let last = l.sink.lines(&format!("wikipedia/{lang}")).unwrap_or(0) as i64;
                if crate::store::now() - last < REFRESH { continue; }
                if let Err(e) = l.wikipedia(lang) {
                    if stop.load(Relaxed) { return; }
                    eprintln!("Loading Wikipedia {lang}: {e:#}. Trying again later");
                    failed = true;
                }
            }
            if let Some(c) = plan.openalex {
                if stop.load(Relaxed) { return; }
                // New and updated works arrive as new files, so this only reads what changed.
                if let Err(e) = l.openalex(c) {
                    if stop.load(Relaxed) { return; }
                    eprintln!("Loading OpenAlex: {e:#}. Trying again later");
                    failed = true;
                }
            }
            l.about = "waiting for new dumps".into();
            if l.sink.store(vec![], "", 0, false, &l.about).is_err() { return; }
            // Look again in an hour after a failure, otherwise once a day.
            let wait = Instant::now() + Duration::from_secs(if failed { 3_600 } else { 86_400 });
            while Instant::now() < wait && !stop.load(Relaxed) { std::thread::sleep(Duration::from_secs(1)); }
        }
    }));
    Ok(rx)
}

pub struct Loader<'a, S: Sink> {
    pub sink: S, pub kept: usize, pub about: String,
    model: &'a Embedder, sources: &'a Sources, stop: Arc<AtomicBool>, limit: usize, seen: usize, began: Instant, told: Instant,
}

type Make<'m> = &'m (dyn Fn(&str) -> Option<Ready> + Sync);
const BATCH: usize = 2_000;

impl<'a, S: Sink> Loader<'a, S> {
    pub fn new(sink: S, model: &'a Embedder, sources: &'a Sources, stop: Arc<AtomicBool>, limit: usize) -> Self {
        Self { sink, model, sources, stop, limit, kept: 0, seen: 0, about: String::new(), began: Instant::now(), told: Instant::now() }
    }

    fn full(&self) -> bool { self.kept >= self.limit || self.stop.load(Relaxed) }

    /// Stream one named input. Progress is saved with the data, so reruns continue.
    fn stream(&mut self, name: &str, input: impl Read, make: Make) -> Result<()> {
        let skip = self.sink.lines(name)?;
        let mut input = BufReader::with_capacity(1 << 20, input);
        let mut at = 0;
        let mut raw = Vec::new();
        loop {
            let mut batch = Vec::with_capacity(BATCH);
            let mut ended = false;
            while batch.len() < BATCH {
                raw.clear();
                if input.read_until(b'\n', &mut raw)? == 0 { ended = true; break; }
                at += 1;
                if at > skip { batch.push(String::from_utf8_lossy(&raw).into_owned()); }
            }
            let ready: Vec<Option<Ready>> = batch.par_iter().map(|l| make(l)).collect();
            let first = at - batch.len();
            let room = self.limit.saturating_sub(self.kept);
            let mut used = batch.len();
            let mut pages = Vec::new();
            for (i, r) in ready.into_iter().enumerate() {
                let Some(r) = r else { continue };
                if pages.len() >= room || self.stop.load(Relaxed) { used = i; break; }
                pages.push(r);
            }
            self.seen += used;
            let done = ended && used == batch.len();
            self.kept += self.sink.store(pages, name, first + used, done, &self.about)?;
            if self.told.elapsed() > Duration::from_secs(10) && self.about.is_empty() {
                eprintln!("{} read, {} added, {:.0} added/s", self.seen, self.kept, self.kept as f64 / self.began.elapsed().as_secs_f64());
                self.told = Instant::now();
            }
            if done || self.full() { return Ok(()); }
        }
    }

    /// Retry whole files, because long downloads do get cut off.
    fn remote(&mut self, client: &reqwest::blocking::Client, name: &str, url: &str, bz: bool, make: Make) -> Result<()> {
        if self.sink.finished(name)? { return Ok(()); }
        let mut attempt = 0;
        loop {
            attempt += 1;
            let one = client.get(url).send().and_then(|r| r.error_for_status()).map_err(anyhow::Error::from).and_then(|r| {
                if bz { self.stream(name, bzip2::read::MultiBzDecoder::new(r), make) } else { self.stream(name, flate2::read::MultiGzDecoder::new(r), make) }
            });
            match one {
                Ok(()) => return Ok(()),
                Err(e) if attempt < 5 && !self.stop.load(Relaxed) => {
                    eprintln!("{name}: {e:#}, retrying");
                    std::thread::sleep(Duration::from_secs(5 * attempt));
                }
                Err(e) => return Err(e.context(name.to_owned())),
            }
        }
    }

    pub fn openalex(&mut self, citations: u64) -> Result<()> {
        let client = http()?;
        let base = "https://openalex.s3.amazonaws.com/";
        let raw = client.get(format!("{base}data/jsonl/works/manifest.json")).send()?.error_for_status()?.bytes()?;
        let manifest: Value = serde_json::from_slice(&raw)?;
        let mut files: Vec<String> = manifest["files"].as_array().context("OpenAlex changed its manifest")?.iter()
            .filter_map(|f| f["url"].as_str()?.strip_prefix("s3://openalex/").map(str::to_owned)).collect();
        // Most recently updated first.
        files.reverse();
        let model = self.model;
        let release = manifest["date"].as_str().unwrap_or("").to_owned();
        let count = files.len();
        for (i, f) in files.into_iter().enumerate() {
            if self.full() { break; }
            let name = format!("openalex/{release}/{citations}/{}", f.trim_start_matches("data/jsonl/works/"));
            if self.sink.finished(&name)? { continue; }
            self.about = format!("OpenAlex, file {} of {count}", i + 1);
            self.remote(&client, &name, &format!("{base}{f}"), false, &|l| work(model, l, citations))?;
        }
        Ok(())
    }

    pub fn wikipedia(&mut self, lang: &str) -> Result<()> {
        if lang.is_empty() || !lang.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') { bail!("use a Wikipedia language code such as en, ar or ckb"); }
        let client = http()?;
        let base = "https://dumps.wikimedia.org/other/cirrus_search_index/";
        let page = |u: &str| -> Result<String> { Ok(client.get(u).send()?.error_for_status()?.text()?) };
        let refs = |t: &str| -> Vec<String> { t.split("href=\"").skip(1).filter_map(|x| x.split('"').next()).map(str::to_owned).collect() };
        let mut dates: Vec<_> = refs(&page(base)?).into_iter().filter(|d| d.len() == 9 && d.as_bytes()[..8].iter().all(u8::is_ascii_digit)).collect();
        dates.sort();
        // The newest folder may still be uploading, so require its completion mark.
        for d in dates.iter().rev().take(4) {
            let dir = format!("{base}{d}index_name%3D{lang}wiki_content/");
            let Ok(list) = page(&dir) else { continue };
            let files = refs(&list);
            if !files.iter().any(|f| f == "_SUCCESS") { continue; }
            let model = self.model;
            let trust = self.sources.sites.iter().find(|s| s.name == "wikipedia.org").map_or(90, |s| s.trust);
            let parts: Vec<_> = files.iter().filter(|f| f.ends_with(".json.bz2")).collect();
            for (i, f) in parts.iter().enumerate() {
                if self.full() { return Ok(()); }
                self.about = format!("Wikipedia {lang}, file {} of {}", i + 1, parts.len());
                self.remote(&client, &format!("wikipedia/{f}"), &format!("{dir}{f}"), true, &|l| article(model, l, lang, trust))?;
            }
            // Remember when this language was last loaded in full.
            self.sink.store(vec![], &format!("wikipedia/{lang}"), crate::store::now() as usize, true, &self.about)?;
            return Ok(());
        }
        bail!("no complete Wikipedia dump found for language {lang}")
    }

    pub fn jsonl(&mut self, path: &Path) -> Result<()> {
        let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let input: Box<dyn Read> = if path.extension().is_some_and(|e| e == "gz") { Box::new(flate2::read::MultiGzDecoder::new(file)) } else { Box::new(file) };
        let (model, sources) = (self.model, self.sources);
        let bad = AtomicUsize::new(0);
        // Local files may change between runs, so always read them from the start.
        let name = format!("file/{}", path.display());
        self.sink.forget(&name)?;
        self.stream(&name, input, &|l| {
            let r = record(model, sources, l);
            if r.is_none() && !l.trim().is_empty() { bad.fetch_add(1, Relaxed); }
            r
        })?;
        let bad = bad.into_inner();
        if bad > 0 { eprintln!("Skipped {bad} records without a web address, title or text"); }
        Ok(())
    }
}

fn http() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder().user_agent("sift/0.27").no_gzip().no_brotli().connect_timeout(Duration::from_secs(20)).timeout(None).build()?)
}

fn web(u: &str) -> Option<Url> { Url::parse(u).ok().filter(|u| matches!(u.scheme(), "http" | "https")) }

fn record(model: &Embedder, sources: &Sources, line: &str) -> Option<Ready> {
    let v: Value = serde_json::from_str(line).ok()?;
    let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
    let url = web(&s("url"))?;
    // Files written by `sift export` already carry their passages.
    let ready: Option<Vec<Passage>> = v["passages"].as_array().map(|a| a.iter().filter_map(|p| Some(Passage {
        kind: Kind::from(p[0].as_u64()?), heading: p[1].as_str()?.to_owned(), text: p[2].as_str()?.to_owned() })).collect());
    let (title, text) = (s("title"), if v["text"].is_string() { s("text") } else { s("body") });
    if title.is_empty() && text.is_empty() && ready.as_ref().is_none_or(Vec::is_empty) { return None; }
    let site = sources.find(&url).map(|i| &sources.sites[i]);
    let blocks = text.split('\n').map(str::trim).filter(|t| !t.is_empty()).map(|t| (Kind::Text, t.to_owned())).collect::<Vec<_>>();
    let name = site.map_or_else(|| url.host_str().unwrap_or("").to_owned(), |s| s.name.clone());
    let parts = ready.unwrap_or_else(|| passages(&title, "", blocks));
    Some(Ready::new(model, url.into(), title, name, s("lang"), s("published"), site.map_or(50, |s| s.trust), parts))
}

fn work(model: &Embedder, line: &str, citations: u64) -> Option<Ready> {
    // Cheap rejection before parsing: many works have no abstract.
    if line.contains("\"abstract_inverted_index\":null") { return None; }
    let v: Value = serde_json::from_str(line).ok()?;
    if v["is_retracted"] == true || v["is_paratext"] == true || v["cited_by_count"].as_u64().unwrap_or(0) < citations { return None; }
    let title = v["title"].as_str()?.trim().to_owned();
    let mut words: Vec<(u64, &str)> = v["abstract_inverted_index"].as_object()?.iter()
        .flat_map(|(w, at)| at.as_array().into_iter().flatten().filter_map(move |p| Some((p.as_u64()?, w.as_str())))).collect();
    words.sort_unstable();
    let text = words.iter().map(|x| x.1).collect::<Vec<_>>().join(" ");
    if title.is_empty() || text.len() < 200 { return None; }
    let url = web(v["doi"].as_str().or_else(|| v["primary_location"]["landing_page_url"].as_str()).or_else(|| v["id"].as_str())?)?;
    let authors: Vec<_> = v["authorships"].as_array().into_iter().flatten().filter_map(|a| a["author"]["display_name"].as_str()).take(6).collect();
    let mut about = authors.join(", ");
    for extra in [v["primary_location"]["source"]["display_name"].as_str(), v["primary_topic"]["display_name"].as_str()].into_iter().flatten() {
        if !about.is_empty() { about.push_str(". "); }
        about.push_str(extra);
    }
    let parts = passages(&title, &about, [(Kind::Text, text)]);
    let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
    Some(Ready::new(model, url.into(), title, "openalex.org".into(), s("language"), s("publication_date"), RESEARCH, parts))
}

fn article(model: &Embedder, line: &str, lang: &str, trust: u64) -> Option<Ready> {
    if line.starts_with("{\"index\"") { return None; }
    let v: Value = serde_json::from_str(line).ok()?;
    if v["namespace"].as_i64() != Some(0) || v["page_type"].as_str() == Some("redirect") { return None; }
    let (title, text) = (v["title"].as_str()?.to_owned(), v["text"].as_str()?);
    if text.len() < 200 { return None; }
    let mut url = web(&format!("https://{}.wikipedia.org/wiki/", lang.replace('_', "-")))?;
    url.path_segments_mut().ok()?.pop_if_empty().push(&title.replace(' ', "_"));
    let date: String = v["timestamp"].as_str().unwrap_or("").chars().take(10).collect();
    let parts = passages(&title, "", [(Kind::Text, text.to_owned())]);
    Some(Ready::new(model, url.into(), title, "wikipedia.org".into(), lang.to_owned(), date, trust, parts))
}
