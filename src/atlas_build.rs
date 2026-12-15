//! One isolated compiler invocation, scoped to one changed range of live IDs.
//! Its caller owns the deadline, staging directory and eventual publication.
//! Never hold a SQLite snapshot during decompression, indexing or verification.

use crate::{atlas16, compile15, ingest, store::{self, Store}, tokens};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use clap::Parser;
use flate2::{Decompress, FlushDecompress, Status};
use ring::digest::{Context as Hash, SHA256};
use serde::Deserialize;
use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::time::Duration;

const WIDTH: i64 = 4096;
const MAX_INPUT: usize = 14 << 20;
const MAX_LINE: usize = 13 << 20;
const CHUNK: usize = 32 << 20;

struct Source {
    id: i64,
    url: String,
    digest: [u8; 32],
    bytes: usize,
}

// Spool compressed rows, never a 4096 * 2 MiB vector of source pages.
// Record identities independently from the feed, in the same read transaction.
fn capture(dir: &Path, bucket: i64, spool: &Path, allowance: u64)
    -> Result<(String, i64, Vec<Source>)>
{
    ensure!((0..=i64::MAX / WIDTH).contains(&bucket), "invalid Atlas bucket");
    let low = bucket * WIDTH + 1;
    let high = low.saturating_add(WIDTH - 1);
    let mut out = BufWriter::new(File::create_new(spool)?);
    let mut store = Store::reader(dir)?;
    store.db.busy_timeout(Duration::from_millis(250))?;
    let tx = store.db.transaction()?;
    let token: String = tx.query_row(
        "SELECT lower(hex(token)) FROM atlas_versions WHERE bucket=?", [bucket], |r| r.get(0))?;
    ensure!(token.len() == 32, "invalid Atlas bucket token");
    let invalidated: i64 = tx.query_row("SELECT invalidated FROM atlas_clock", [], |r| r.get(0))?;
    let sql = store::urls::expand(&tx,
        "SELECT d.id,d.url,d.digest,f.payload FROM docs d
         LEFT JOIN atlas_feed f ON f.id=d.id WHERE d.id BETWEEN ? AND ? ORDER BY d.id")?;
    let mut query = tx.prepare(&sql)?;
    let mut rows = query.query([low, high])?;
    let mut ids = Vec::new();
    let mut bytes = 0u64;
    while let Some(row) = rows.next()? {
        let data = row.get_ref(3)?.as_blob().context("missing Atlas feed record")?;
        ensure!((1..=MAX_INPUT).contains(&data.len()), "invalid Atlas feed length");
        bytes += data.len() as u64;
        ensure!(bytes <= allowance, "Atlas capture exceeds free storage");
        out.write_all(data)?;
        ids.push(Source {
            id: row.get(0)?,
            url: row.get(1)?,
            digest: row.get_ref(2)?.as_blob()?.try_into()?,
            bytes: data.len(),
        });
    }
    drop(rows);
    drop(query);
    tx.commit()?;
    out.flush()?;
    Ok((token, invalidated, ids))
}

// A corrupt feed must not inject a second record, links, vectors or control
// fields into the private compiler. The final body digest is verified again
// against the live database after the compiler has normalized the document.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Capture {
    url: String, title: String, text: String, quality: f64, lang: String, timestamp: i64,
}

fn inflate(payload: &[u8], url: &str, buffer: &mut Vec<u8>) -> Result<()> {
    buffer.clear();
    if payload.starts_with(&[0x28,0xb5,0x2f,0xfd]) {
        ensure!(zstd::zstd_safe::find_frame_compressed_size(payload).ok()==Some(payload.len()),
            "invalid Atlas frame");
        let size=zstd::zstd_safe::get_frame_content_size(payload).ok().flatten()
            .filter(|&n|n>0 && n<MAX_LINE as u64).context("invalid Atlas frame size")?;
        buffer.resize(size as usize,0);
        let n=zstd::bulk::decompress_to_buffer(payload,buffer.as_mut_slice())?;
        ensure!(n==buffer.len(),"invalid Atlas frame size");
    } else {
        // A previously journaled directory can still contain zlib records.
        buffer.reserve(MAX_LINE);
        let mut decoder = Decompress::new(true);
        let state = decoder.decompress_vec(payload, buffer, FlushDecompress::Finish)?;
        ensure!(state==Status::StreamEnd && decoder.total_in()==payload.len() as u64,
            "invalid Atlas feed member");
    }
    ensure!(buffer.len() < MAX_LINE && !buffer.contains(&b'\n') && !buffer.contains(&b'\r'),
        "invalid or oversized Atlas feed member");
    let row: Capture = serde_json::from_slice(buffer)?;
    ensure!(row.url == url && row.timestamp > 0 && (0.0..=1.0).contains(&row.quality)
        && row.title.len() <= 65536 && row.lang.len() <= 256
        && (1..=2 << 20).contains(&row.text.len()), "invalid Atlas feed metadata");
    buffer.push(b'\n');
    Ok(())
}

#[derive(Parser)]
struct Compiler {
    #[command(flatten)]
    opts: compile15::Options,
}

fn options(stream: &Path) -> Result<compile15::Options> {
    // Parse the existing public option schema. Do not fork the compiler or
    // change the per-process policy in a live writer.
    let flags = ["--format", "jsonl", "--tier", "auto", "--limit", "4097",
        "--terms", "8192", "--tail-terms", "57343", "--script-tail", "131072",
        "--field-terms", "2048", "--supplement-bytes", "36000000",
        "--phrase-bytes", "3200000", "--evidence-bytes", "2000000",
        "--deep-evidence", "--layered-evidence"];
    Ok(Compiler::try_parse_from([OsStr::new("sift"), stream.as_os_str()]
        .into_iter().chain(flags.iter().map(|s| OsStr::new(s))))?.opts)
}

struct Line {
    source: Source,
    raw: Vec<u8>,
}

fn identity(lines: &[Line]) -> String {
    use std::fmt::Write as _;
    let mut hash = Hash::new(&SHA256);
    for (i, row) in lines.iter().enumerate() {
        hash.update(&((i as u64 + 1).to_le_bytes()));
        hash.update(row.source.url.as_bytes());
        hash.update(&[0]);
        hash.update(&row.source.digest);
    }
    let mut result = String::with_capacity(64);
    for byte in hash.finish().as_ref() {
        write!(result, "{byte:02x}").unwrap();
    }
    result
}

fn compile(work: &Path, output: &Path, lines: &[Line], allowance: u64) -> Result<(u64, String)> {
    let stream = work.join("pages.jsonl");
    let store = work.join("index");
    let n = lines.len();
    let raw = lines.iter().map(|r| r.raw.len() as u64).sum::<u64>();
    // Leave room for forward tape (one u32 per token plus display excerpts)
    // and constrain the scratch store separately from the durable live store.
    let budget = allowance.saturating_sub(5 * raw + 1024 * n as u64);
    ensure!(budget >= 16 << 20, "insufficient Atlas compiler workspace");
    {
        let mut f = BufWriter::new(File::create_new(&stream)?);
        for row in lines { f.write_all(&row.raw)?; }
        f.flush()?;
    }
    let mut gaps = Vec::new();
    let report = compile15::run_with_gaps(&store, Some(budget.min(1 << 30)),
                                           &options(&stream)?, Some(&mut gaps))?;
    fs::remove_file(stream)?;
    ensure!(report["stop"] == "complete" && report["compiler"]["documents"] == n
        && ["indexed", "submitted", "records"].iter().all(|&k| report[k] == n)
        && ["updated", "duplicate", "blocked", "rejected", "oversized", "full"]
            .iter().all(|&k| report[k] == 0), "Atlas compiler dropped an accepted page");
    let built = atlas16::run(output, &atlas16::Command::Build {
        source: store.clone(), profile: atlas16::Profile::Balanced,
    })?;
    fs::remove_dir_all(store)?;
    let size = fs::metadata(output.join("atlas.sft"))?.len();
    ensure!(size > 0 && size <= allowance, "Atlas file exceeds free storage");
    let audit = atlas16::run(output, &atlas16::Command::Check)?;
    ensure!(audit["integrity"] == "ok" && audit["profile"] == "Balanced"
        && audit["bytes"] == size && audit["documents"] == n
        && audit["docs_sha256"] == identity(lines) && built["verified_documents"] == n
        && audit["columns"] == built["verified_operands"]
        && audit["columns_blake3"] == built["columns_blake3"],
        "Atlas verification failed after source removal");
    let guard = if !gaps.is_empty() && built["policy"]["input_keys"] == built["verified_operands"] {
        let digest = blake3::hash(&gaps);
        let mut frame = zstd::bulk::compress(&gaps,1)?;
        frame.extend_from_slice(digest.as_bytes());
        STANDARD.encode(frame)
    } else { String::new() };
    Ok((size, guard))
}

fn capacity(err: &anyhow::Error) -> bool {
    matches!(err.root_cause().to_string().as_str(),
        "split compilation at 40M tokens" |
        "split compilation at 2M tokens in the vocabulary or 96 MiB of keys" |
        "split oversized documents into smaller stores" | "split large atlas frame" |
        "atlas documents overflow" | "oversized predictor" |
        "atlas column limit exceeded" | "atlas size limit exceeded" |
        "insufficient Atlas compiler workspace")
}

fn emit(stage: &Path, lines: &[Line], remaining: &mut u64, parts: &mut Vec<Value>) -> Result<()> {
    if lines.is_empty() { return Ok(()); }
    let name = format!("{:04}", parts.len());
    let work = stage.join(".compile");
    fs::create_dir(&work)?;
    let result = compile(&work, &stage.join(&name), lines, *remaining);
    fs::remove_dir_all(work)?;
    match result {
        Err(err) if lines.len() > 1 && capacity(&err) => {
            // Retry only size limits. I/O and consistency errors must abort.
            let (left, right) = lines.split_at(lines.len() / 2);
            emit(stage, left, remaining, parts)?;
            emit(stage, right, remaining, parts)
        }
        other => {
            let (size, gaps) = other?;
            *remaining -= size;
            let ids = lines.iter().map(|line| line.source.id).collect::<Vec<_>>();
            parts.push(json!({"file":format!("{name}/atlas.sft"), "ids":ids, "gaps":gaps}));
            Ok(())
        }
    }
}

/// Run only in the isolated snapshot worker. The caller must pass a private,
/// fresh stage and clean it up on any failure, including process termination.
pub fn build(dir: &Path, bucket: i64, stage: &Path, allowance: u64) -> Result<Value> {
    ensure!(stage.symlink_metadata()?.is_dir(), "expected a private Atlas staging directory");
    ingest::configure_staging(true);
    tokens::configure(true);
    store::density::configure_impact(256, 0)?;
    let spool = stage.join(".capture");
    let (token, invalidated, sources) = capture(dir, bucket, &spool, allowance)?;
    let captured = spool.metadata()?.len();
    let mut remaining = allowance.checked_sub(captured)
        .context("Atlas capture exceeds free storage")?;
    let mut parts = Vec::new();
    let mut lines = Vec::new();
    let mut input = BufReader::new(File::open(&spool)?);
    let mut packed = Vec::new();
    let mut raw = Vec::new();
    let mut bytes = 0usize;
    for source in sources {
        packed.resize(source.bytes, 0);
        input.read_exact(&mut packed)?;
        inflate(&packed, &source.url, &mut raw)?;
        if !lines.is_empty() && bytes + raw.len() > CHUNK {
            emit(stage, &lines, &mut remaining, &mut parts)?;
            bytes = 0;
            lines.clear();
        }
        bytes += raw.len();
        lines.push(Line { source, raw: raw.clone() });
    }
    drop(input);
    fs::remove_file(spool)?;
    remaining += captured;
    emit(stage, &lines, &mut remaining, &mut parts)?;
    Ok(json!({"token":token, "invalidated":invalidated, "parts":parts}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{atlas_feed, store::Document};

    #[test]
    fn bounded_single_feed_member() -> Result<()> {
        let d = Document { url: "https://example.test/one".into(), text: "العربية".into(),
            timestamp: 9, ..Default::default() };
        let mut data = atlas_feed::encode(&d)?;
        let mut buf = Vec::new();
        inflate(&data, &d.url, &mut buf)?;
        assert_eq!(buf.last(), Some(&b'\n'));
        assert!(inflate(&data, "wrong", &mut buf).is_err());
        assert!(inflate(&data[..data.len()-1], &d.url, &mut buf).is_err());
        data.push(0);
        assert!(inflate(&data, &d.url, &mut buf).is_err());
        Ok(())
    }

    #[test]
    fn staged_layered_input_parses() -> Result<()> {
        let opts = options(Path::new("pages.jsonl"))?;
        assert_eq!(opts.source.format, "jsonl");
        assert_eq!(opts.source.limit, WIDTH as u64 + 1);
        Ok(())
    }

    #[test]
    fn pins_bucket_and_restores_sparse_ids() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut store = Store::open_compact(root.path(), None)?;
        let tx = store.db.transaction()?;
        atlas_feed::init(&tx, true)?;
        tx.commit()?;
        let url = "https://example.test/documents/";
        for i in 1..=3 {
            store.put(Document { url: format!("{url}{i}"), text: format!("anchor text {i}"),
                ..Default::default() })?;
        }
        store.remove(&format!("{url}2"))?;
        let token: String = store.db.query_row(
            "SELECT lower(hex(token)) FROM atlas_versions WHERE bucket=0", [], |r| r.get(0))?;
        let temporary = tempfile::tempdir()?;
        let spool = temporary.path().join("payload");
        assert!(capture(root.path(), 0, &spool, 0).is_err());
        fs::remove_file(&spool)?;
        let (version, invalidated, sources) = capture(root.path(), 0, &spool, 1 << 20)?;
        assert_eq!(version, token);
        let clock: i64 = store.db.query_row("SELECT invalidated FROM atlas_clock", [], |r| r.get(0))?;
        assert_eq!(invalidated, clock);
        assert_eq!(sources.iter().map(|s| s.id).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(sources[1].url, format!("{url}3"));
        Ok(())
    }
}
