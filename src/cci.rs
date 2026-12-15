//! Sample the static November 2026 Common Crawl CDXJ index. This is URL
//! discovery only. Skim applies its normal policy before any page request.
//! Shards are sorted by reversed hostname, so take one URL per host and use
//! several independent shard prefixes. No request goes to the public CDX API.
use anyhow::{ensure, Context, Result};
use flate2::read::MultiGzDecoder;
use reqwest::{blocking::{Client, Response}, header, StatusCode};
use serde::Deserialize;
use std::{
    collections::{BTreeSet, HashSet},
    io::{self, BufRead, BufReader, Read},
    time::Duration,
};
use url::Url;

const MANIFEST: &str = "crawl-data/CC-MAIN-2026-47/cc-index.paths.gz";
const INDEX: &str = "cc-index/collections/CC-MAIN-2026-47/indexes/cdx-";
const MIB: u64 = 1024 * 1024;
const PREFIX_BYTES: u64 = 8 * MIB;
const EXPANDED: u64 = 48 * MIB;
const LINE: u64 = 64 * 1024;
pub(crate) const BATCH: usize = 64;

fn shard(path: &str) -> bool {
    path.strip_prefix(INDEX)
        .and_then(|p| p.strip_suffix(".gz"))
        .is_some_and(|n| n.len() == 5 && n.bytes().all(|b| b.is_ascii_digit()))
}

// The shared archive client disables redirects, proxies and transparent gzip
// decoding. Never trust a manifest line or a persisted job as a URL.
fn open(client: &Client, path: &str) -> Result<Response> {
    ensure!(path == MANIFEST || shard(path), "invalid November CDXJ path");
    let url = format!("https://data.commoncrawl.org/{path}");
    let mut attempt = 0;
    loop {
        let mut request = client.get(&url).header(header::ACCEPT_ENCODING, "identity");
        if path != MANIFEST {
            request = request.header(header::RANGE, format!("bytes=0-{}", PREFIX_BYTES - 1));
        }
        let reply = match request.send() {
            Ok(r) => r,
            Err(e) if attempt < 3 && (e.is_timeout() || e.is_connect()) => {
                std::thread::sleep(Duration::from_secs(2 << attempt));
                attempt += 1;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(reply.url().as_str() == url, "unexpected CDXJ redirect");
        let code = reply.status();
        if code == StatusCode::OK {
            return Ok(reply);
        }
        if path != MANIFEST && code == StatusCode::PARTIAL_CONTENT {
            let range = reply.headers().get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok()).context("missing CDXJ Content-Range")?;
            ensure!(range.starts_with("bytes 0-"), "CDXJ range did not start at zero");
            return Ok(reply);
        }
        let after = reply.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok());
        let delay = crate::ingest::retry_delay(code.as_u16(), attempt, after, crate::store::now())?;
        drop(reply);
        std::thread::sleep(delay);
        attempt += 1;
    }
}

fn paths(input: impl Read) -> Result<Vec<String>> {
    let mut data = Vec::new();
    MultiGzDecoder::new(input.take(256 * 1024)).take(MIB + 1).read_to_end(&mut data)?;
    ensure!(data.len() <= MIB as usize, "oversized CDXJ manifest");
    let mut files = BTreeSet::new();
    for line in std::str::from_utf8(&data)?.lines() {
        if shard(line) {
            files.insert(line.to_owned());
        }
    }
    ensure!(!files.is_empty(), "no November CDXJ shards in manifest");
    Ok(files.into_iter().collect())
}

pub fn manifest(client: &Client) -> Result<Vec<String>> {
    paths(open(client, MANIFEST)?)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Status {
    Code(u16),
    Text(String),
}

#[derive(Deserialize)]
struct Capture {
    url: String,
    status: Status,
    mime: Option<String>,
    #[serde(rename = "mime-detected")]
    detected: Option<String>,
}

fn candidate(line: &[u8]) -> Option<Url> {
    // A CDXJ row has a SURT key, a 14-digit capture timestamp and a JSON
    // object. Deserializing just these fields skips WARC locations and digests.
    let line = std::str::from_utf8(line).ok()?;
    let (_, tail) = line.split_once(char::is_whitespace)?;
    let (time, json) = tail.trim_start().split_once(char::is_whitespace)?;
    if time.len() != 14 || !time.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let c: Capture = serde_json::from_str(json).ok()?;
    match c.status {
        Status::Code(200) => {}
        Status::Text(s) if s == "200" => {}
        _ => return None,
    }
    let mime = c.detected.as_deref().filter(|m| !m.is_empty() && *m != "-")
        .or(c.mime.as_deref())?.split(';').next()?.trim();
    if !(mime.eq_ignore_ascii_case("text/html") || mime.eq_ignore_ascii_case("application/xhtml+xml"))
        || c.url.len() > 2048 || c.url.chars().any(char::is_control)
    {
        return None;
    }
    crate::crawl::checked(Url::parse(&c.url).ok()?).ok()
}

fn sample(
    input: impl Read,
    budget: u64,
    limit: usize,
    mut emit: impl FnMut(Vec<String>) -> Result<()>,
) -> Result<u64> {
    let mut reader = BufReader::new(MultiGzDecoder::new(input.take(budget)).take(EXPANDED));
    let mut hosts = HashSet::new();
    let mut batch = Vec::with_capacity(BATCH);
    let mut line = Vec::new();
    let mut skipping = false;
    while hosts.len() < limit {
        line.clear();
        match reader.by_ref().take(LINE).read_until(b'\n', &mut line) {
            Ok(0) => break,
            // The deliberate range boundary may bisect a gzip member. Never
            // accept the partial row or swallow an earlier transport error.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof
                && reader.get_ref().get_ref().get_ref().limit() == 0 => break,
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        if line.last() != Some(&b'\n') {
            skipping = true;
            continue;
        }
        if std::mem::take(&mut skipping) {
            continue;
        }
        let Some(url) = candidate(&line) else { continue };
        let Some(host) = url.host_str() else { continue };
        if !hosts.insert(host.to_owned()) {
            continue;
        }
        batch.push(url.into());
        if batch.len() == BATCH {
            emit(std::mem::take(&mut batch))?;
        }
    }
    if !batch.is_empty() {
        emit(batch)?;
    }
    Ok(hosts.len() as u64)
}

/// Returns the number of offered URLs. A sorted prefix can contain fewer
/// eligible hosts than requested. The durable frontier decides admission.
pub fn stream<F: FnMut(Vec<String>) -> Result<()>>(
    client: &Client,
    path: &str,
    limit: usize,
    emit: F,
) -> Result<u64> {
    ensure!(shard(path), "not a November CDXJ shard");
    ensure!((1..=65_536).contains(&limit), "expected 1..=65536 URLs per CDXJ shard");
    sample(open(client, path)?, PREFIX_BYTES, limit, emit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    fn gzip(data: &str) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(data.as_bytes()).unwrap();
        enc.finish().unwrap()
    }

    fn row(url: &str) -> String {
        let capture = serde_json::json!({"url":url,"status":"200","mime":"text/html"});
        format!("org,example)/ 20261106101214 {capture}\n")
    }

    #[test]
    fn manifest_accepts_only_the_pinned_data_files() -> Result<()> {
        let one = format!("{INDEX}00001.gz");
        let data = gzip(&format!("{one}\r\n{one}\ncluster.idx\n{INDEX}0000.gz\n{INDEX}00002.gz?x\n"));
        assert_eq!(paths(&data[..])?, vec![one.clone()]);
        assert!(!shard(&one.replace("2026-47", "2026-45")));
        assert!(!shard(&format!("{INDEX}../01.gz")));
        assert!(paths(&gzip("arbitrary\n")[..]).is_err());
        Ok(())
    }

    #[test]
    fn streamed_prefix_is_diverse_and_filtered() -> Result<()> {
        let mut data = gzip(&[
            row("http://127.0.0.1/"), row("https://user:pw@private.example"),
            row("https://bad.example/").replace("200", "404"),
            row("https://photo.example/").replace("text/html","image/jpeg"),
            row("https://one.example/a#fragment"), row("https://one.example/b"),
            "x".repeat(70_000) + "\n",
        ].concat());
        data.extend(gzip(&[
            row("https://two.example/").replace("\"200\"", "200"),
            row("https://three.example/"),
        ].concat()));
        let mut urls = Vec::new();
        let n = sample(&data[..], PREFIX_BYTES, 2, |part| { urls.extend(part); Ok(()) })?;
        assert_eq!(n, 2);
        assert_eq!(urls, ["https://one.example/a","https://two.example/"]);
        let n = sample(&data[..], data.len() as u64 - 4, 5, |_| Ok(()))?;
        assert_eq!(n, 3);
        assert!(sample(&data[..data.len()-4], PREFIX_BYTES, 5, |_| Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn cancellation_stops_the_stream_after_one_bounded_batch() {
        let input = gzip(&(0..100).map(|i| row(&format!("https://s{i}.example/"))).collect::<String>());
        let mut calls = 0;
        assert!(sample(&input[..], PREFIX_BYTES, 100, |part| {
            calls += 1;
            assert_eq!(part.len(), BATCH);
            anyhow::bail!("consumer stopped")
        }).is_err());
        assert_eq!(calls, 1);
    }
}
