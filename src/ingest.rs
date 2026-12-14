//! Stream public WET records into the index. Target URLs are data, never requests.
//! Limits apply before allocating record bodies. Import stops are incremental,
//! so a malformed file can leave earlier, valid records already committed.

use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use clap::Args;
use flate2::read::MultiGzDecoder;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::{canonical_url, now, Document, Outcome, Store};

const CRAWL: &str = "crawl-data/CC-MAIN-2026-47/";
const MANIFEST: &str = "crawl-data/CC-MAIN-2026-47/wet.paths.gz";
const MIB: usize = 1024 * 1024;
const MAX_HEADER: usize = 64 * 1024;
const MAX_BODY: usize = 512 * 1024;
const MAX_EXPANDED: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Args, Debug)]
pub struct Import {
    /// Local JSON Lines or WET archive, optionally gzip-compressed.
    pub path: PathBuf,
    #[arg(long, default_value = "auto", value_parser = ["auto", "wet", "jsonl"])]
    pub format: String,
    /// Override individual JSON row tiers.
    #[arg(long, value_parser = ["auto", "full", "passage", "compact"])]
    pub tier: Option<String>,
    /// Maximum eligible documents submitted to the index, including duplicates.
    #[arg(long, default_value_t = 1_000_000)]
    pub limit: u64,
}

#[derive(Args, Debug)]
pub struct Seed {
    /// Number of WET objects to sample from CC-MAIN-2026-47.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=32))]
    pub files: u32,
    /// File selection seed. All documents are read in their original file order.
    #[arg(long, default_value = "sift-v1")]
    pub seed: String,
    /// Total compressed object budget including the path list.
    #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u64).range(1..=4096))]
    pub input_mib: u64,
    #[arg(long, default_value = "auto", value_parser = ["auto", "full", "passage", "compact"])]
    pub tier: String,
    /// Maximum eligible documents submitted to the index, including duplicates.
    #[arg(long, default_value_t = 10_000)]
    pub limit: u64,
}

#[derive(Default, Serialize)]
struct Stats {
    records: u64,
    submitted: u64,
    indexed: u64,
    updated: u64,
    duplicate: u64,
    blocked: u64,
    rejected: u64,
    oversized: u64,
    full: u64,
    stop: &'static str,
    sources: Vec<String>,
    archive_bytes_reserved: u64,
}

struct Sink<'a> {
    store: &'a mut Store,
    tier: Option<&'a str>,
    limit: u64,
    pending: Vec<Document>,
    bytes: usize,
    stats: Stats,
}

impl<'a> Sink<'a> {
    fn new(store: &'a mut Store, tier: Option<&'a str>, limit: u64) -> Result<Self> {
        ensure!(limit > 0, "--limit must be positive");
        Ok(Self {
            store,
            tier,
            limit,
            pending: Vec::new(),
            bytes: 0,
            stats: Stats::default(),
        })
    }

    fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        self.bytes = 0;
        for outcome in self.store.put_batch(batch)? {
            match outcome {
                Outcome::Indexed => self.stats.indexed += 1,
                Outcome::Updated => self.stats.updated += 1,
                Outcome::Duplicate => self.stats.duplicate += 1,
                Outcome::Blocked => self.stats.blocked += 1,
                Outcome::Full => {
                    self.stats.full += 1;
                    self.stats.stop = "store full";
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, mut doc: Document) -> Result<()> {
        if doc.text.len() > MAX_BODY {
            self.stats.oversized += 1;
            return Ok(());
        }
        if let Some(tier) = self.tier {
            doc.tier = tier.to_owned();
        }
        let Ok(url) = canonical_url(&doc.url) else {
            self.stats.rejected += 1;
            return Ok(());
        };
        if doc.text.trim().is_empty()
            || !matches!(
                doc.tier.as_str(),
                "" | "auto" | "full" | "passage" | "compact"
            )
            || url.len() > 8192
            || doc.lang.len() > 256
            || doc.title.len() + doc.description.len() > MAX_HEADER
            || !(0.0..=1.0).contains(&doc.quality)
            || doc.embedding.as_ref().is_some_and(|e| {
                !matches!(e.len(), 256 | 512)
                    || !e.iter().all(|x| x.is_finite())
                    || !e.iter().any(|&x| x != 0.0)
            })
        {
            self.stats.rejected += 1;
            return Ok(());
        }
        doc.url = url;
        if doc.timestamp <= 0 {
            doc.timestamp = now();
        }
        if doc.title.trim().is_empty() {
            doc.title = doc
                .text
                .trim_start()
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect();
        }
        self.bytes += doc.text.len() + doc.title.len() + doc.description.len() + doc.url.len();
        self.pending.push(doc);
        self.stats.submitted += 1;
        if self.stats.submitted >= self.limit {
            self.stats.stop = "limit";
        }
        if self.pending.len() >= 128 || self.bytes >= 2 * MIB || !self.stats.stop.is_empty() {
            self.flush()?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Value> {
        self.flush()?;
        if self.stats.stop.is_empty() {
            self.stats.stop = "complete";
        }
        Ok(serde_json::to_value(self.stats)?)
    }
}

// read_line and lines() alone would allocate until the next newline.
fn line<R: BufRead>(reader: &mut R, scratch: &mut Vec<u8>, limit: usize) -> Result<usize> {
    scratch.clear();
    let n = reader
        .by_ref()
        .take(limit as u64 + 1)
        .read_until(b'\n', scratch)?;
    ensure!(n <= limit, "input line exceeds {limit} bytes");
    if scratch.last() == Some(&b'\n') {
        scratch.pop();
        if scratch.last() == Some(&b'\r') {
            scratch.pop();
        }
    }
    Ok(n)
}

#[derive(Default)]
struct WetHeader {
    conversion: bool,
    url: String,
    language: String,
    time: String,
    size: usize,
}

fn header<R: BufRead>(r: &mut R, buf: &mut Vec<u8>) -> Result<Option<WetHeader>> {
    if line(r, buf, 32)? == 0 {
        return Ok(None);
    }
    ensure!(
        buf.as_slice() == b"WARC/1.0" || buf.as_slice() == b"WARC/1.1",
        "invalid WARC record boundary"
    );
    let mut h = WetHeader::default();
    let mut length = None;
    let mut total = 0;
    loop {
        let n = line(r, buf, 16 * 1024)?;
        total += n;
        ensure!(n != 0 && total <= MAX_HEADER, "invalid WARC header length");
        if buf.is_empty() {
            break;
        }
        let row = String::from_utf8_lossy(buf);
        let (key, val) = row.split_once(':').context("malformed WARC header")?;
        let val = val.trim();
        match key.to_ascii_lowercase().as_str() {
            "content-length" => {
                ensure!(
                    length.is_none() && val.len() <= 9 && val.bytes().all(|b| b.is_ascii_digit()),
                    "invalid or repeated Content-Length"
                );
                length = Some(val.parse::<usize>().context("invalid Content-Length")?);
            }
            "warc-type" => h.conversion = val.eq_ignore_ascii_case("conversion"),
            "warc-target-uri" => h.url = val.to_owned(),
            "warc-date" => h.time = val.to_owned(),
            "warc-identified-content-language" => h.language = val.to_owned(),
            _ => {}
        }
    }
    h.size = length.context("WARC record has no Content-Length")?;
    Ok(Some(h))
}

// Keep the stream aligned across oversized records without allocating h.size.
fn body<R: BufRead>(r: &mut R, h: &WetHeader) -> Result<Option<Vec<u8>>> {
    let body = if h.conversion && h.size <= MAX_BODY {
        let mut b = vec![0; h.size];
        r.read_exact(&mut b)?;
        Some(b)
    } else {
        let read = io::copy(&mut r.by_ref().take(h.size as u64), &mut io::sink())?;
        ensure!(read == h.size as u64, "truncated WARC record");
        None
    };
    let mut end = [0; 4];
    r.read_exact(&mut end)?;
    ensure!(&end == b"\r\n\r\n", "missing WARC record terminator");
    Ok(body)
}

fn epoch(date: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(date)
        .map(|d| d.timestamp())
        .unwrap_or(0)
}

fn wet_stream<R: BufRead>(mut r: R, out: &mut Sink<'_>) -> Result<()> {
    let mut buf = Vec::new();
    while out.stats.stop.is_empty() {
        let Some(h) = header(&mut r, &mut buf)? else {
            break;
        };
        out.stats.records += 1;
        let Some(bytes) = body(&mut r, &h)? else {
            if h.conversion {
                out.stats.oversized += 1;
            }
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            out.stats.rejected += 1;
            continue;
        };
        out.push(Document {
            text,
            url: h.url,
            lang: h.language,
            timestamp: epoch(&h.time),
            ..Default::default()
        })?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct Row {
    #[serde(flatten)]
    doc: Document,
    // Also accept the RFC 3339 time field in exported WET JSONL.
    #[serde(default)]
    time: Option<String>,
}

fn json_stream<R: BufRead>(mut r: R, out: &mut Sink<'_>) -> Result<()> {
    const MAX_ROW: u64 = 4 * MIB as u64;
    let mut buf = Vec::new();
    while out.stats.stop.is_empty() {
        buf.clear();
        let n = r.by_ref().take(MAX_ROW + 1).read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if n as u64 > MAX_ROW {
            out.stats.records += 1;
            out.stats.oversized += 1;
            // Discard the rest of this single row in bounded chunks.
            while buf.last() != Some(&b'\n') {
                buf.clear();
                if r.by_ref().take(MAX_ROW).read_until(b'\n', &mut buf)? == 0 {
                    break;
                }
            }
            continue;
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        out.stats.records += 1;
        let Ok(mut row) = serde_json::from_slice::<Row>(&buf) else {
            out.stats.rejected += 1;
            continue;
        };
        if let Some(time) = row.time {
            row.doc.timestamp = epoch(&time);
        }
        out.push(row.doc)?;
    }
    Ok(())
}

fn process<R: Read>(raw: R, gzip: bool, wet: bool, out: &mut Sink<'_>) -> Result<()> {
    let source: Box<dyn Read + '_> = if gzip {
        Box::new(MultiGzDecoder::new(raw))
    } else {
        Box::new(raw)
    };
    // The additional byte distinguishes EOF from reaching a record boundary
    // exactly at the expansion limit.
    let mut input = BufReader::with_capacity(64 * 1024, source.take(MAX_EXPANDED + 1));
    if wet {
        wet_stream(&mut input, out)?;
    } else {
        json_stream(&mut input, out)?;
    }
    ensure!(
        input.get_ref().limit() > 0,
        "source exceeds 4 GiB expanded limit"
    );
    out.flush()
}

pub fn import(store: &mut Store, opts: &Import) -> Result<Value> {
    let mut out = Sink::new(store, opts.tier.as_deref(), opts.limit)?;
    let file = File::open(&opts.path).with_context(|| format!("open {}", opts.path.display()))?;
    let name = opts.path.to_string_lossy().to_ascii_lowercase();
    let suffix = name.strip_suffix(".gz").unwrap_or(&name);
    let wet = match opts.format.as_str() {
        "wet" => true,
        "jsonl" => false,
        "auto" => suffix.ends_with(".wet") || suffix.ends_with(".warc"),
        _ => anyhow::bail!("expected format auto, wet or jsonl"),
    };
    out.stats.sources.push(opts.path.display().to_string());
    process(file, name.ends_with(".gz"), wet, &mut out)
        .with_context(|| format!("import {}", opts.path.display()))?;
    out.finish()
}

// Only accept segment objects under the pinned archive. There is no arbitrary
// URL, path join, URL decoding or redirect in this import path.
fn valid_path(path: &str) -> bool {
    let Some(rest) = path
        .strip_prefix(CRAWL)
        .and_then(|s| s.strip_prefix("segments/"))
    else {
        return false;
    };
    let Some((segment, file)) = rest.split_once("/wet/") else {
        return false;
    };
    let Some((timestamp, part)) = segment.split_once('.') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    digits(timestamp)
        && digits(part)
        && file.starts_with("CC-MAIN-")
        && file.ends_with(".warc.wet.gz")
        && !file.contains("..")
        && file
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

// Bottom-k hashing gives reproducible file sampling without keeping a path
// table. Prefix limits inside the selected files can still bias page coverage.
fn sample<R: BufRead>(mut manifest: R, count: usize, seed: &str) -> Result<Vec<String>> {
    ensure!((1..=32).contains(&count), "--files must be in 1..=32");
    let mut heap: BinaryHeap<([u8; 32], String)> = BinaryHeap::with_capacity(count + 1);
    let mut base = blake3::Hasher::new();
    base.update(seed.as_bytes()).update(&[0]);
    let mut buf = Vec::new();
    let mut rows = 0usize;
    while line(&mut manifest, &mut buf, 1024)? != 0 {
        rows += 1;
        let path = std::str::from_utf8(&buf)?;
        ensure!(
            rows <= 200_000 && valid_path(path),
            "unexpected WET manifest entry"
        );
        let hash = *base.clone().update(path.as_bytes()).finalize().as_bytes();
        if heap.len() < count || heap.peek().is_some_and(|(h, _)| hash < *h) {
            heap.push((hash, path.to_owned()));
            if heap.len() > count {
                heap.pop();
            }
        }
    }
    let mut paths: Vec<_> = heap.into_sorted_vec().into_iter().map(|(_, p)| p).collect();
    paths.dedup();
    ensure!(paths.len() == count, "not enough distinct archive paths");
    Ok(paths)
}

fn fetch(client: &Client, path: &str, remaining: u64) -> Result<Option<(impl Read, u64)>> {
    ensure!(
        path == MANIFEST || valid_path(path),
        "path outside pinned archive"
    );
    let response = client
        .get(format!("https://data.commoncrawl.org/{path}"))
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        "archive HTTP {}",
        response.status()
    );
    let len = response
        .content_length()
        .context("archive object has no Content-Length")?;
    ensure!(len > 0, "empty archive response");
    if len > remaining {
        return Ok(None);
    }
    Ok(Some((response.take(len), len)))
}

pub fn seed(store: &mut Store, opts: &Seed) -> Result<Value> {
    ensure!(
        (1..=4096).contains(&opts.input_mib),
        "input budget must be 1..=4096 MiB"
    );
    ensure!((1..=32).contains(&opts.files), "expected 1..=32 files");
    let budget = opts.input_mib * MIB as u64;
    let mut out = Sink::new(store, Some(&opts.tier), opts.limit)?;
    let client = Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .user_agent("Sift-WET/1.0")
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(600))
        .build()?;
    let (raw, len) = fetch(&client, MANIFEST, budget)?.context("manifest exceeds input budget")?;
    out.stats.archive_bytes_reserved += len;
    let paths = sample(
        BufReader::new(MultiGzDecoder::new(raw)),
        opts.files as usize,
        &opts.seed,
    )?;
    for path in paths {
        if !out.stats.stop.is_empty() {
            break;
        }
        let remaining = budget - out.stats.archive_bytes_reserved;
        if remaining == 0 {
            out.stats.stop = "input budget";
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
        let Some((raw, length)) = fetch(&client, &path, remaining)? else {
            out.stats.stop = "input budget";
            break;
        };
        out.stats.archive_bytes_reserved += length;
        out.stats.sources.push(path.clone());
        process(raw, true, true, &mut out).with_context(|| format!("decode {path}"))?;
    }
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    fn member(kind: &str, page: &str, data: &[u8]) -> Result<Vec<u8>> {
        let mut out = GzEncoder::new(Vec::new(), Compression::fast());
        write!(
            out,
            "WARC/1.1\r\nWARC-Type: {kind}\r\nWARC-Target-URI: https://example.org/{page}\r\n\
             WARC-Date: 2026-11-14T00:00:00Z\r\nWARC-Identified-Content-Language: eng\r\n\
             Content-Length: {}\r\n\r\n",
            data.len()
        )?;
        out.write_all(data)?;
        out.write_all(b"\r\n\r\n")?;
        Ok(out.finish()?)
    }

    fn opts(path: PathBuf) -> Import {
        Import {
            path,
            format: "auto".into(),
            tier: None,
            limit: 100,
        }
    }

    #[test]
    fn import_multimember_gzip_wet() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(tmp.path(), None)?;
        let mut bytes = member("warcinfo", "info", b"metadata")?;
        bytes.extend(member("conversion", "long", &vec![0; MAX_BODY + 1])?);
        bytes.extend(member("conversion", "invalid", &[0xff])?);
        bytes.extend(member(
            "conversion",
            "valid",
            "Café in Baghdad\r\n\r\nWARC/1.1\r\nThis is ordinary body text with an embedded boundary.".as_bytes(),
        )?);
        let file = tmp.path().join("fixture.warc.wet.gz");
        std::fs::write(&file, bytes)?;
        let result = import(&mut store, &opts(file))?;
        assert_eq!(result["records"], 4);
        assert_eq!(result["indexed"], 1);
        assert_eq!(result["oversized"], 1);
        assert_eq!(result["rejected"], 1);
        assert_eq!(result["stop"], "complete");
        let (title, lang, ts): (String, String, i64) = store.db.query_row(
            "SELECT title,lang,timestamp FROM docs WHERE url='https://example.org/valid'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(title, "Café in Baghdad");
        assert_eq!(lang, "eng");
        assert_eq!(ts, epoch("2026-11-14T00:00:00Z"));
        Ok(())
    }

    #[test]
    fn json_lines_validate_and_honor_limit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(tmp.path(), None)?;
        let path = tmp.path().join("fixture.jsonl");
        std::fs::write(
            &path,
            concat!(
                "\n{bad}\n",
                "{\"url\":\"file:///local\",\"text\":\"reject this\"}\n",
                "{\"url\":\"https://example.org/a\",\"language\":\"eng\",",
                "\"time\":\"2026-11-10T15:00:00Z\",",
                "\"text\":\"Solar flares accelerate charged particles through the solar atmosphere.\"}\n",
                "{\"url\":\"https://example.org/b\",\"text\":\"This row should be skipped.\"}\n"
            ),
        )?;
        let mut args = opts(path);
        args.limit = 1;
        let result = import(&mut store, &args)?;
        assert_eq!(result["rejected"], 2);
        assert_eq!(result["indexed"], 1);
        assert_eq!(result["records"], 3);
        assert_eq!(result["stop"], "limit");
        Ok(())
    }

    #[test]
    fn malformed_or_truncated_warc_is_an_error() -> Result<()> {
        let mut scratch = Vec::new();
        let mut bad = &b"WARC/1.0\r\nContent-Length: 1\r\ncontent-length: 3\r\n\r\n"[..];
        assert!(header(&mut bad, &mut scratch).is_err());
        let mut bad = &b"WARC/1.0\r\nContent-Length: 50\r\n\r\nshort"[..];
        let h = header(&mut bad, &mut scratch)?.unwrap();
        assert!(body(&mut bad, &h).is_err());
        Ok(())
    }

    #[test]
    fn stable_file_sampling_rejects_foreign_paths() -> Result<()> {
        let path = |i: i32| format!("{CRAWL}segments/123.4/wet/CC-MAIN-20261114-{i}.warc.wet.gz");
        let a = format!("{}\n{}\n{}\n", path(1), path(2), path(3));
        let b = format!("{}\n{}\n{}\n", path(3), path(1), path(2));
        assert_eq!(
            sample(a.as_bytes(), 2, "seed")?,
            sample(b.as_bytes(), 2, "seed")?
        );
        for invalid in [
            "https://example.org/foreign".to_string(),
            path(1).replace("/wet/", "/../"),
            path(2).replace(".warc", "?x.warc"),
        ] {
            assert!(sample(invalid.as_bytes(), 1, "seed").is_err());
        }
        Ok(())
    }
}
