//! Stream public WET records into the index. Target URLs are data, never requests.
//! Limits apply before allocating record bodies. Import stops are incremental,
//! so a malformed file can leave earlier, valid records already committed.

use std::collections::{BinaryHeap, HashSet};
use std::fs::{self, File};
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
const MAX_WET_WIRE: u64 = 512 * MIB as u64;
const MAX_MANIFEST_WIRE: u64 = 32 * MIB as u64;
const MAX_MANIFEST_TEXT: usize = 64 * MIB;
const MAX_PATHS: usize = 200_000;
const BATCH_DOCS: usize = 128;
const BATCH_BYTES: usize = 2 * MIB;

static STAGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn configure_staging(force_staged: bool) {
    STAGED.store(force_staged, std::sync::atomic::Ordering::Relaxed);
}

// The tape is shared by serialized writers. Producers also retain one partial
// batch each, so use the staged writer when memory per producer is too small.
fn worth_packing(bytes: u64, compressed: bool, limit: u64, workers: usize, tape: usize) -> bool {
    let threshold = if compressed { 4 } else { 16 };
    limit >= 4096 && bytes >= (threshold * MIB) as u64 && tape >= 16*MIB
        && tape / workers.max(1) >= 2*MIB
}

pub(crate) fn automatic(bytes: u64, compressed: bool, limit: u64, workers: usize) -> bool {
    !STAGED.load(std::sync::atomic::Ordering::Relaxed)
        && worth_packing(bytes, compressed, limit, workers, crate::memory::tape_bytes())
}

#[test]
fn bounded_bulk_policy() {
    let n = (4*MIB) as u64;
    assert!(worth_packing(n, true, 4096, 8, 16*MIB));
    assert!(!worth_packing(n, false, 4096, 1, 16*MIB));
    assert!(!worth_packing(n, true, 4095, 1, 16*MIB));
    assert!(!worth_packing(n, true, 4096, 1, 8*MIB));
    assert!(!worth_packing(n, true, 4096, 16, 16*MIB));
    assert!(worth_packing(4*n, false, 4096, 16, 32*MIB));
}

#[derive(Args, Debug)]
pub struct Import {
    /// Local JSON Lines or WET archive, optionally gzip-compressed. Use - for stdin.
    pub path: PathBuf,
    #[arg(long, default_value = "auto", value_parser = ["auto", "wet", "jsonl"])]
    pub format: String,
    /// Override individual JSON row tiers.
    #[arg(long, value_parser = ["auto", "full", "passage", "compact"])]
    pub tier: Option<String>,
    /// Maximum eligible documents submitted to the index, including duplicates.
    #[arg(long, default_value_t = 1_000_000)]
    pub limit: u64,
    /// Remove the local WET source only after a complete, error-free import.
    /// Limits, blocked or skipped conversions, and incomplete reads keep it.
    /// This is opt-in and never applies to stdin or JSON Lines.
    #[arg(long)]
    pub discard_wet: bool,
    /// Build segments from memory in each batch, bypassing disk FTS staging.
    #[arg(long)]
    pub direct_pack: bool,
    /// Stream WET into append-only snapshot windows of at most this many new pages.
    /// The first accepted URL and body win. Replay retained input after interruption.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=32768))]
    pub publish_pages: Option<u32>,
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
    /// Build segments from memory in each batch, bypassing disk FTS staging.
    #[arg(long)]
    pub direct_pack: bool,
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
    archive_retries: u32,
    discarded_wet: bool,
    non_wet_records: u64,
    direct_pack: bool,
}

enum Destination<'a> {
    Index(&'a mut Store),
    Producer(&'a mut dyn FnMut(Vec<Document>) -> Result<()>),
}

struct Sink<'a> {
    destination: Destination<'a>,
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
            destination: Destination::Index(store),
            tier,
            limit,
            pending: Vec::new(),
            bytes: 0,
            stats: Stats::default(),
        })
    }

    fn producer(emit: &'a mut dyn FnMut(Vec<Document>) -> Result<()>) -> Self {
        Self {
            destination: Destination::Producer(emit),
            tier: None,
            limit: u64::MAX,
            pending: Vec::new(),
            bytes: 0,
            stats: Stats::default(),
        }
    }

    fn flush(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        self.bytes = 0;
        let outcomes = match &mut self.destination {
            Destination::Index(store) if self.stats.direct_pack => store.put_direct_batch(batch)?,
            Destination::Index(store) => store.put_batch(batch)?,
            Destination::Producer(emit) => return emit(batch),
        };
        for outcome in outcomes {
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

    // The live crawler accepts a 2 MiB body. Replaying a captured feed via
    // compile must keep that whole body. Ordinary imports retain their limits.
    fn compiling(&self) -> bool {
        matches!(&self.destination, Destination::Index(store) if store.tape.is_some())
    }

    fn push(&mut self, mut doc: Document) -> Result<()> {
        let max_body = if self.compiling() { 2 * MIB } else { MAX_BODY };
        if doc.text.len() > max_body {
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
                !matches!(e.len(), 128 | 256 | 512)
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
        // JSONL may carry a link graph. Limit the retained allocation as well
        // as the item count, including when the input array is extremely long.
        doc.links.truncate(256);
        let mut link_bytes = 0;
        doc.links.retain(|link| {
            if link.is_empty() || link.len() > 8192 || link_bytes + link.len() > MAX_HEADER {
                return false;
            }
            link_bytes += link.len();
            true
        });
        doc.links.shrink_to_fit();
        let bytes = doc.text.len() + doc.title.len() + doc.description.len()
            + doc.lang.len() + doc.tier.len() + doc.url.len() + link_bytes
            + doc.links.len() * std::mem::size_of::<String>()
            + doc.embedding.as_ref().map_or(0, |v| v.len() * std::mem::size_of::<f32>());
        // Never queue an oversized batch, even when the next record is a
        // half-megabyte page. A blocked callback applies backpressure here.
        let max_bytes = if self.stats.direct_pack {
            // Leave room for the FTS working set, packing buffers and a
            // maximum-sized input row. Producer callbacks stay at 2 MiB.
            (crate::memory::tape_bytes()/4).clamp(MIB, 8*MIB)
        } else { BATCH_BYTES };
        if self.bytes + bytes > max_bytes {
            self.flush()?;
            if !self.stats.stop.is_empty() {
                return Ok(());
            }
        }
        self.bytes += bytes;
        self.pending.push(doc);
        self.stats.submitted += 1;
        if self.stats.submitted >= self.limit {
            self.stats.stop = "limit";
        }
        // Archive workers have their own bounded channels. Only the single
        // CLI writer increases its batch size to amortize WAL commits.
        let batch = match &self.destination {
            Destination::Index(_) if self.stats.direct_pack => 8 * crate::memory::batch_docs(),
            Destination::Index(_) => crate::memory::batch_docs(),
            Destination::Producer(_) => BATCH_DOCS,
        };
        if self.pending.len() >= batch || self.bytes >= max_bytes || !self.stats.stop.is_empty() {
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
    info: bool,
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
            "warc-type" => {
                h.conversion = val.eq_ignore_ascii_case("conversion");
                h.info = val.eq_ignore_ascii_case("warcinfo");
            }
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
            } else if !h.info {
                out.stats.non_wet_records += 1;
            }
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            out.stats.rejected += 1;
            continue;
        };
        let mut d = Document {
            text,
            url: h.url,
            lang: h.language,
            timestamp: epoch(&h.time),
            ..Default::default()
        };
        if let Some(tier) = out.tier { d.tier = tier.into(); }
        // A WET capture has no supplied quality. Give the continuous
        // compiler the same neutral prior as a positional or standalone
        // compile, rather than turning a retention heuristic into a boost.
        if !out.compiling() && !crate::store::density::balanced_writes() {
            crate::store::density::auto_quality(&mut d);
        }
        out.push(d)?;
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
    // JSON escaping can require six ASCII bytes per original byte.
    let max_row = if out.compiling() { 13 } else { 4 } * MIB as u64;
    let mut buf = Vec::new();
    while out.stats.stop.is_empty() {
        buf.clear();
        let n = r.by_ref().take(max_row + 1).read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if n as u64 > max_row {
            out.stats.records += 1;
            out.stats.oversized += 1;
            // Discard the rest of this single row in bounded chunks.
            while buf.last() != Some(&b'\n') {
                buf.clear();
                if r.by_ref().take(max_row).read_until(b'\n', &mut buf)? == 0 {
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

fn decode<R: Read>(raw: R, gzip: bool, wet: bool, out: &mut Sink<'_>) -> Result<()> {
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
    Ok(())
}

fn process<R: Read>(raw: R, gzip: bool, wet: bool, out: &mut Sink<'_>) -> Result<()> {
    decode(raw, gzip, wet, out)?;
    out.flush()
}

fn pipe<R: Read>(mut input: R, wet: bool, out: &mut Sink<'_>) -> Result<()> {
    // A pipe can deliver the two gzip magic bytes in separate reads.
    let mut prefix = Vec::with_capacity(2);
    input.by_ref().take(2).read_to_end(&mut prefix)?;
    let gzip = prefix.as_slice() == b"\x1f\x8b";
    process(io::Cursor::new(prefix).chain(input), gzip, wet, out)
}

fn same_source(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != after.dev() || before.ino() != after.ino() {
            return false;
        }
    }
    after.is_file()
        && before.len() == after.len()
        && before.modified().is_ok_and(|t| Some(t) == after.modified().ok())
        && before.created().ok() == after.created().ok()
}

/// Single-generation WET import. Nothing is reported as accepted until the
/// complete snapshot and its URL ledger have been published together.
pub fn ram_bootstrap(store: &mut Store, opts: &Import) -> Result<Value> {
    ensure!(opts.publish_pages.is_none(), "choose --publish-pages or --ram-bootstrap");
    ensure!(opts.format == "wet" && !opts.discard_wet && !opts.direct_pack,
            "RAM bootstrap requires --format wet and a retained source without --direct-pack");
    ensure!(std::env::var_os("SIFT_EMBED_URL").is_none(),
            "RAM bootstrap publishes lexical snapshots only");
    crate::draft19::ram_bootstrap::publish(store, |stage| import(stage, opts))
}

/// A bounded producer batch feeds a separate vocabulary window. An error
/// leaves earlier windows committed. Rereading the source is idempotent
/// because both URL and normalized digest are checked against the live ledger.
fn rolling_wet(store: &mut Store, opts: &Import, pages: u32) -> Result<Value> {
    ensure!(STAGED.load(std::sync::atomic::Ordering::Relaxed) && opts.format == "wet"
            && !opts.discard_wet && !opts.direct_pack && store.tape.is_none() && std::env::var_os("SIFT_EMBED_URL").is_none(),
        "--publish-pages requires lexical --staged import, --format wet and a retained source");
    ensure!(opts.limit > 0, "--limit must be positive");
    let mut windows = crate::draft19::ram_bootstrap::Windows::new(store, pages as usize)?;
    let mut emit = |batch| windows.push(batch);
    let mut out = Sink::producer(&mut emit);
    out.tier = opts.tier.as_deref();
    out.limit = opts.limit;
    out.stats.sources.push(opts.path.display().to_string());
    if opts.path == std::path::Path::new("-") {
        pipe(io::stdin().lock(), true, &mut out).context("import stdin")?;
    } else {
        let file = File::open(&opts.path).with_context(|| format!("open {}", opts.path.display()))?;
        let gzip = opts.path.to_string_lossy().to_ascii_lowercase().ends_with(".gz");
        process(file, gzip, true, &mut out)
            .with_context(|| format!("import {}", opts.path.display()))?;
    }
    let stats = out.finish()?;
    windows.finish(stats)
}

pub fn import(store: &mut Store, opts: &Import) -> Result<Value> {
    if let Some(pages) = opts.publish_pages {
        return rolling_wet(store, opts, pages);
    }
    let mut out = Sink::new(store, opts.tier.as_deref(), opts.limit)?;
    out.stats.direct_pack = opts.direct_pack;
    let name = opts.path.to_string_lossy().to_ascii_lowercase();
    let suffix = name.strip_suffix(".gz").unwrap_or(&name);
    let wet = match opts.format.as_str() {
        "wet" => true,
        "jsonl" => false,
        "auto" => suffix.ends_with(".wet") || suffix.ends_with(".warc"),
        _ => anyhow::bail!("expected format auto, wet or jsonl"),
    };
    out.stats.sources.push(opts.path.display().to_string());
    ensure!(!opts.discard_wet || (wet && name != "-"),
        "--discard-wet requires a local WET file");
    if name == "-" {
        pipe(io::stdin().lock(), wet, &mut out).context("import stdin")?;
        return out.finish();
    }
    if opts.discard_wet {
        ensure!(fs::symlink_metadata(&opts.path)?.is_file(),
            "--discard-wet requires a regular file, not a symlink");
    }
    let file = File::open(&opts.path).with_context(|| format!("open {}", opts.path.display()))?;
    let before = file.metadata()?;
    out.stats.direct_pack |= before.is_file()
        && automatic(before.len(), name.ends_with(".gz"), opts.limit, 1);
    process(&file, name.ends_with(".gz"), wet, &mut out)
        .with_context(|| format!("import {}", opts.path.display()))?;
    // process() has flushed the final batch. A limit hit exactly on the last
    // record still stops before verified EOF, so it must retain the file.
    let s = &out.stats;
    if opts.discard_wet && s.stop.is_empty() && s.submitted > 0 && s.rejected == 0
        && s.oversized == 0 && s.blocked == 0 && s.non_wet_records == 0 && s.full == 0
    {
        ensure!(same_source(&before, &fs::symlink_metadata(&opts.path)?),
            "WET input changed during import; source retained");
        drop(file);
        fs::remove_file(&opts.path).context("import committed but WET removal failed")?;
        out.stats.discarded_wet = true;
    }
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

fn paths<R: BufRead>(mut manifest: R, mut accept: impl FnMut(&str)) -> Result<()> {
    let mut buf = Vec::new();
    let mut rows = 0usize;
    let mut bytes = 0usize;
    loop {
        let n = line(&mut manifest, &mut buf, 1024)?;
        if n == 0 { break; }
        bytes += n;
        rows += 1;
        let path = std::str::from_utf8(&buf)?;
        ensure!(
            rows <= MAX_PATHS && bytes <= MAX_MANIFEST_TEXT && valid_path(path),
            "unexpected WET manifest entry"
        );
        accept(path);
    }
    ensure!(rows > 0, "empty WET manifest");
    Ok(())
}

// Bottom-k hashing gives reproducible file sampling without keeping a path
// table. Prefix limits inside the selected files can still bias page coverage.
fn sample<R: BufRead>(manifest: R, count: usize, seed: &str) -> Result<Vec<String>> {
    ensure!((1..=32).contains(&count), "--files must be in 1..=32");
    let mut heap: BinaryHeap<([u8; 32], String)> = BinaryHeap::with_capacity(count + 1);
    let mut base = blake3::Hasher::new();
    base.update(seed.as_bytes()).update(&[0]);
    paths(manifest, |path| {
        let hash = *base.clone().update(path.as_bytes()).finalize().as_bytes();
        if heap.len() < count || heap.peek().is_some_and(|(h, _)| hash < *h) {
            heap.push((hash, path.to_owned()));
            if heap.len() > count {
                heap.pop();
            }
        }
    })?;
    let mut paths: Vec<_> = heap.into_sorted_vec().into_iter().map(|(_, p)| p).collect();
    paths.dedup();
    ensure!(paths.len() == count, "not enough distinct archive paths");
    Ok(paths)
}

// Never shorten a server-requested delay. If it exceeds the wait budget,
// return the error and let a later invocation resume.
pub(crate) fn retry_delay(status: u16, attempt: u32, header: Option<&str>, clock: i64) -> Result<Duration> {
    ensure!(matches!(status, 429 | 503) && attempt < 3,
        "archive HTTP {status} after {} request(s)", attempt + 1);
    let wait = match header.map(str::trim) {
        Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u64>().context("Retry-After too large")?
        }
        Some(s) => chrono::DateTime::parse_from_rfc2822(s)
            .map(|date| date.timestamp().saturating_sub(clock).max(0) as u64)
            .unwrap_or_default(),
        None => 0,
    };
    ensure!(wait <= 120, "archive HTTP {status}: Retry-After {wait}s exceeds wait budget");
    Ok(Duration::from_secs(wait.max(2 << attempt)))
}

fn fetch(client: &Client, path: &str, budget: u64, stats: &mut Stats)
    -> Result<Option<io::Take<reqwest::blocking::Response>>>
{
    ensure!(
        path == MANIFEST || valid_path(path),
        "path outside pinned archive"
    );
    let mut attempt = 0;
    loop {
        let remaining = budget.saturating_sub(stats.archive_bytes_reserved);
        if remaining == 0 {
            return Ok(None);
        }
        let response = client
            .get(format!("https://data.commoncrawl.org/{path}"))
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .send()?;
        let status = response.status();
        if status == reqwest::StatusCode::OK {
            let len = response
                .content_length()
                .context("archive object has no Content-Length")?;
            ensure!(len > 0, "empty archive response");
            if len > remaining {
                return Ok(None);
            }
            stats.archive_bytes_reserved += len;
            return Ok(Some(response.take(len)));
        }
        let after = response.headers().get(reqwest::header::RETRY_AFTER)
            .and_then(|h| h.to_str().ok());
        let delay = retry_delay(status.as_u16(), attempt, after, now())?;
        // Never consume error payloads. Reserve declared bytes anyway and
        // budget one read buffer for an error without a declared length.
        let charge = response.content_length().unwrap_or(64 * 1024);
        drop(response);
        stats.archive_bytes_reserved += charge.min(remaining);
        if charge >= remaining {
            return Ok(None);
        }
        stats.archive_retries += 1;
        attempt += 1;
        std::thread::sleep(delay);
    }
}

/// Clone this client for archive workers to share the HTTP connection pool.
/// The parser owns gzip decoding, including concatenated WET members.
pub fn archive_client() -> Result<Client> {
    Ok(Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .user_agent("Sift-WET/1.0")
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(600))
        .build()?)
}

fn manifest_object<R: Read>(mut raw: io::Take<R>) -> Result<Vec<String>> {
    let mut list = Vec::new();
    paths(BufReader::new(MultiGzDecoder::new(&mut raw)), |path| {
        list.push(path.to_owned());
    })?;
    // A missing tail can coincide exactly with a valid gzip boundary.
    ensure!(raw.limit() == 0, "truncated WET manifest");
    let mut seen = HashSet::with_capacity(list.len());
    ensure!(
        list.iter().all(|path| seen.insert(path.as_str())),
        "duplicate WET manifest entry"
    );
    drop(seen);
    Ok(list)
}

/// Return the complete, validated list in manifest order. The scheduler
/// records object paths for checkpointing only after this call succeeds.
pub fn wet_manifest(client: &Client) -> Result<Vec<String>> {
    let raw = fetch(client, MANIFEST, MAX_MANIFEST_WIRE, &mut Stats::default())?
        .context("WET manifest exceeds 32 MiB input budget")?;
    manifest_object(raw)
}

fn wet_object<R: Read>(
    mut raw: io::Take<R>,
    emit: &mut dyn FnMut(Vec<Document>) -> Result<()>,
) -> Result<u64> {
    let mut out = Sink::producer(emit);
    decode(&mut raw, true, true, &mut out)?;
    ensure!(raw.limit() == 0, "truncated WET response");
    ensure!(
        out.stats.records > 0 && out.stats.non_wet_records == 0,
        "expected a WET conversion stream"
    );
    out.flush()?;
    Ok(out.stats.submitted)
}

/// Stream one object without writing an archive file. Each successful call to
/// the callback transfers at most 128 documents and 2 MiB of field data.
/// The return count includes duplicates; only the writer knows admissions.
/// On failure the caller may have received earlier batches and must replay
/// the object before marking it complete. A callback error stops immediately.
pub fn stream_wet<F: FnMut(Vec<Document>) -> Result<()>>(
    client: &Client,
    path: &str,
    mut emit: F,
) -> Result<u64> {
    ensure!(valid_path(path), "expected a WET object from the pinned archive");
    let raw = fetch(client, path, MAX_WET_WIRE, &mut Stats::default())?
        .context("WET object exceeds 512 MiB input budget")?;
    wet_object(raw, &mut emit).with_context(|| format!("decode {path}"))
}

pub fn seed(store: &mut Store, opts: &Seed) -> Result<Value> {
    ensure!(
        (1..=4096).contains(&opts.input_mib),
        "input budget must be 1..=4096 MiB"
    );
    ensure!((1..=32).contains(&opts.files), "expected 1..=32 files");
    let budget = opts.input_mib * MIB as u64;
    let mut out = Sink::new(store, Some(&opts.tier), opts.limit)?;
    out.stats.direct_pack = opts.direct_pack || automatic(budget, true, opts.limit, 1);
    let client = archive_client()?;
    let raw = fetch(&client, MANIFEST, budget, &mut out.stats)?
        .context("manifest exceeds input budget")?;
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
        let Some(raw) = fetch(&client, &path, budget, &mut out.stats)? else {
            out.stats.stop = "input budget";
            break;
        };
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
            discard_wet: false,
            direct_pack: false,
            publish_pages: None,
        }
    }

    fn wire(bytes: &[u8]) -> io::Take<&[u8]> {
        bytes.take(bytes.len() as u64)
    }

    #[test]
    fn direct_wet_keeps_no_fts_tail_or_completed_input() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let path = dir.path().join("direct.wet.gz");
        let mut bytes = member("warcinfo", "info", b"metadata")?;
        bytes.extend(member("conversion", "proof", b"An indexed story about efficient search.")?);
        std::fs::write(&path, bytes)?;
        let mut options = opts(path.clone());
        options.direct_pack = true;
        options.discard_wet = true;
        let stats = import(&mut s, &options)?;
        assert_eq!(stats["indexed"], 1);
        assert_eq!(stats["direct_pack"], true);
        assert_eq!(stats["discarded_wet"], true);
        assert!(!path.exists());
        assert_eq!(s.stats()?["index"]["packed_documents"], 1);
        assert_eq!(s.stats()?["index"]["pending_documents"], 0);
        s.check()
    }

    #[test]
    fn producer_batches_are_bounded_and_flush_at_eof() -> Result<()> {
        let mut bytes = member("warcinfo", "info", b"metadata")?;
        let body = vec![b'x'; MAX_BODY];
        for i in 0..5 {
            bytes.extend(member("conversion", &format!("{i}"), &body)?);
        }
        let mut sizes = Vec::new();
        let mut urls = Vec::new();
        let count = wet_object(wire(&bytes), &mut |batch| {
            let n: usize = batch.iter().map(|d| d.text.len() + d.title.len() + d.url.len()).sum();
            assert!(n <= BATCH_BYTES && batch.len() <= BATCH_DOCS);
            sizes.push(batch.len());
            urls.extend(batch.into_iter().map(|d| d.url));
            Ok(())
        })?;
        assert_eq!(count, 5);
        assert_eq!(sizes, [3, 2]);
        assert_eq!(urls[0], "https://example.org/0");
        assert_eq!(urls[4], "https://example.org/4");
        Ok(())
    }

    #[test]
    fn producer_stops_at_the_first_rejected_batch() -> Result<()> {
        let page = member("conversion", "sample", b"A small archived document")?;
        let mut input = page.repeat(BATCH_DOCS + 1);
        // A malformed tail would produce a different error if decoding continued.
        input.extend_from_slice(b"not another member");
        let mut calls = 0;
        let error = wet_object(wire(&input), &mut |batch| {
            calls += 1;
            assert_eq!(batch.len(), BATCH_DOCS);
            anyhow::bail!("writer stopped")
        }).unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(error.to_string(), "writer stopped");
        Ok(())
    }

    #[test]
    fn producer_requires_complete_members_and_declared_length() -> Result<()> {
        let member = member("conversion", "one", b"Single WET page")?;
        let mut emitted = 0;
        let mut emit = |batch: Vec<Document>| -> Result<()> {
            emitted += batch.len();
            Ok(())
        };
        // Valid gzip EOF at an object boundary still violates a larger declared length.
        assert!(wet_object(member.as_slice().take(member.len() as u64 + 1), &mut emit).is_err());
        assert!(wet_object(wire(&member[..member.len()-1]), &mut emit).is_err());
        assert_eq!(emitted, 0);
        let mut data = member.repeat(BATCH_DOCS + 1);
        data.truncate(data.len()-1);
        let mut prior = 0;
        assert!(wet_object(wire(&data), &mut |batch| {
            prior += batch.len();
            Ok(())
        }).is_err());
        assert_eq!(prior, BATCH_DOCS);
        Ok(())
    }

    #[test]
    fn producer_manifest_validates_before_scheduling() -> Result<()> {
        fn compress(data: &str) -> Result<Vec<u8>> {
            let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
            gzip.write_all(data.as_bytes())?;
            Ok(gzip.finish()?)
        }
        let a = format!("{CRAWL}segments/123.4/wet/CC-MAIN-20261114-2.warc.wet.gz");
        let b = format!("{CRAWL}segments/123.4/wet/CC-MAIN-20261114-1.warc.wet.gz");
        let valid = compress(&format!("{a}\n{b}\n"))?;
        assert_eq!(manifest_object(wire(&valid))?, [a.clone(), b]);
        for text in [String::new(), format!("{a}\n{a}\n"), format!("{a}\n../outside\n")] {
            assert!(manifest_object(wire(&compress(&text)?)).is_err());
        }
        assert!(manifest_object(wire(&valid[..valid.len()-1])).is_err());
        assert!(manifest_object(valid.as_slice().take(valid.len() as u64+1)).is_err());
        Ok(())
    }

    #[test]
    fn retries_are_finite_and_respect_server_backoff() -> Result<()> {
        for (i, seconds) in [2, 4, 8].into_iter().enumerate() {
            assert_eq!(retry_delay(503, i as u32, None, 0)?.as_secs(), seconds);
        }
        assert_eq!(retry_delay(429, 0, Some("23"), 0)?.as_secs(), 23);
        let date = "Wed, 21 Oct 2015 07:28:00 GMT";
        let clock = epoch("2015-10-21T07:27:31Z");
        assert_eq!(retry_delay(429, 1, Some(date), clock)?.as_secs(), 29);
        assert!(retry_delay(503, 3, None, 0).is_err());
        assert!(retry_delay(403, 0, None, 0).is_err());
        assert!(retry_delay(429, 0, Some("121"), 0).is_err());
        Ok(())
    }

    #[test]
    fn discard_is_explicit_and_requires_verified_eof() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(tmp.path(), None)?;
        let path = tmp.path().join("local.wet.gz");
        let mut args = opts(path.clone());
        let valid = member("conversion", "one", b"An archived observation.")?;
        fs::write(&path, &valid)?;
        assert_eq!(import(&mut store, &args)?["discarded_wet"], false);
        assert!(path.exists());
        args.discard_wet = true;
        args.limit = 1;
        assert_eq!(import(&mut store, &args)?["stop"], "limit");
        assert!(path.exists());
        args.limit = 10;
        fs::write(&path, &valid[..valid.len() - 4])?;
        assert!(import(&mut store, &args).is_err());
        assert!(path.exists());
        let mut rejected = valid.clone();
        rejected.extend(member("conversion", "bad", &[0xff])?);
        fs::write(&path, rejected)?;
        assert_eq!(import(&mut store, &args)?["discarded_wet"], false);
        assert!(path.exists());
        fs::write(&path, valid)?;
        assert_eq!(import(&mut store, &args)?["discarded_wet"], true);
        assert!(!path.exists());
        args.path = PathBuf::from("-");
        args.format = "wet".to_owned();
        assert!(import(&mut store, &args).is_err());
        Ok(())
    }

    #[test]
    fn pipe_accepts_raw_and_compressed_wet_and_bounds_json_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(tmp.path(), None)?;
        let compressed = member("conversion", "a", b"Compressed input")?;
        let other = member("conversion", "b", b"Raw input")?;
        let mut out = Sink::new(&mut store, None, 100)?;
        pipe(compressed.as_slice(), true, &mut out)?;
        pipe(MultiGzDecoder::new(other.as_slice()), true, &mut out)?;
        assert_eq!(out.stats.indexed, 2);
        let links = vec!["https://example.org/test"; 1024];
        let row = serde_json::json!({"url":"https://example.org/c", "text":"Links", "links":links});
        let data = serde_json::to_vec(&row)?;
        json_stream(data.as_slice(), &mut out)?;
        assert_eq!(out.pending[0].links.len(), 256);
        Ok(())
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

/// Populate only the volatile reader. A replay can never create a live id,
/// overwrite a published version, or resurrect an explicitly removed URL.
pub fn replay(dir:&std::path::Path,opts:&Import)->Result<Value> {
    ensure!(matches!(opts.format.as_str(),"wet"|"jsonl") && !opts.discard_wet &&
        !opts.direct_pack && opts.publish_pages.is_none() && opts.limit>0,
        "replay requires an explicit --format wet or jsonl with no publication options");
    ensure!(crate::atlas16::exact::connected(dir),"start a RAM positional reader first");
    let store=Store::reader(dir)?;
    let (mut sent,mut rejected)=(0usize,0usize);
    let mut ids=Vec::new();
    let mut docs=Vec::new();
    let mut bytes=0usize;
    let mut emit=|batch:Vec<Document>| -> Result<()> {
        for d in batch {
            let Some((id,_))=crate::draft_keys::url(&store.db,&d.url)? else {
                rejected+=1;continue;
            };
            if crate::draft_keys::digest(&store.db,&crate::draft_words::digest(&d.text))?!=Some(id) {
                rejected+=1;continue;
            }
            bytes+=d.text.len()+d.title.len()+d.url.len();
            ids.push(id);
            docs.push(d);
            if docs.len()==2048 || bytes>=22<<20 {
                crate::atlas16::exact::send(dir,&ids,&docs)?;
                sent+=docs.len();
                docs.clear();
                ids.clear();
                bytes=0;
            }
        }
        Ok(())
    };
    let mut sink=Sink::producer(&mut emit);
    sink.limit=opts.limit;
    let wet=opts.format=="wet";
    if opts.path==std::path::Path::new("-") {
        pipe(io::stdin().lock(),wet,&mut sink)?;
    } else {
        pipe(File::open(&opts.path)?,wet,&mut sink)?;
    }
    let mut stats=sink.finish()?;
    if !docs.is_empty(){crate::atlas16::exact::send(dir,&ids,&docs)?;sent+=docs.len();}
    stats["replayed"]=serde_json::json!(sent);
    stats["not_current"]=serde_json::json!(rejected);
    Ok(stats)
}
