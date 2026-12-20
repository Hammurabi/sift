//! Bulk loaders: OpenAlex, Wikipedia search dumps and plain JSON Lines.

use crate::{embed::Embedder, html::{passages, Kind, Passage}, sources::{Sources, RESEARCH}, store::{Ready, Writer}};
use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use std::{io::{BufRead, BufReader, Read}, path::Path, sync::{atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}, Arc}, time::{Duration, Instant}};
use url::Url;

pub struct Loader<'a> {
    pub w: Writer, pub kept: usize,
    model: &'a Embedder, sources: &'a Sources, stop: Arc<AtomicBool>, limit: usize, seen: usize, began: Instant, told: Instant,
}

type Make<'m> = &'m (dyn Fn(&str) -> Option<Ready> + Sync);
const BATCH: usize = 2_000;

impl<'a> Loader<'a> {
    pub fn new(w: Writer, model: &'a Embedder, sources: &'a Sources, stop: Arc<AtomicBool>, limit: usize) -> Self {
        Self { w, model, sources, stop, limit, kept: 0, seen: 0, began: Instant::now(), told: Instant::now() }
    }

    fn full(&self) -> bool { self.kept >= self.limit || self.stop.load(Relaxed) }

    /// Stream one named input. Progress is saved with the data, so reruns continue.
    fn stream(&mut self, name: &str, input: impl Read, make: Make) -> Result<()> {
        let skip = self.w.db.query_row("SELECT lines FROM imports WHERE name=?", [name], |r| r.get::<_, usize>(0)).optional()?.unwrap_or(0);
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
            let mut used = batch.len();
            for (i, r) in ready.into_iter().enumerate() {
                let Some(r) = r else { continue };
                if self.full() { used = i; break; }
                if self.w.put(r)?.is_some() { self.kept += 1; }
            }
            self.seen += used;
            let done = ended && used == batch.len();
            self.w.db.execute("INSERT INTO imports(name,lines,done) VALUES(?1,?2,?3) ON CONFLICT(name) DO UPDATE SET lines=max(lines,?2),done=?3", params![name, first + used, done])?;
            if self.w.pending >= 50_000 || self.full() { self.w.commit()?; }
            if self.told.elapsed() > Duration::from_secs(10) {
                eprintln!("{} read, {} added, {:.0} added/s", self.seen, self.kept, self.kept as f64 / self.began.elapsed().as_secs_f64());
                self.told = Instant::now();
            }
            if done || self.full() { return Ok(()); }
        }
    }

    /// Retry whole files, because long downloads do get cut off.
    fn remote(&mut self, client: &reqwest::blocking::Client, name: &str, url: &str, bz: bool, make: Make) -> Result<()> {
        let done = self.w.db.query_row("SELECT done FROM imports WHERE name=?", [name], |r| r.get::<_, bool>(0)).optional()?;
        if done == Some(true) { return Ok(()); }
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
        for f in files {
            if self.full() { break; }
            let name = format!("openalex/{release}/{citations}/{}", f.trim_start_matches("data/jsonl/works/"));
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
            for f in files.iter().filter(|f| f.ends_with(".json.bz2")) {
                if self.full() { break; }
                self.remote(&client, &format!("wikipedia/{f}"), &format!("{dir}{f}"), true, &|l| article(model, l, lang, trust))?;
            }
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
        self.w.db.execute("DELETE FROM imports WHERE name=?", [&name])?;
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
