//! Quantized retrieval with optional adaptive radix buckets. Queries retain
//! magnitudes for asymmetric scoring, including progressive and residual codes.
//! Network access is separate from SQLite and opt-in per service.

use anyhow::{anyhow, ensure, Context, Result};
use reqwest::blocking::Client;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::collections::HashSet;
#[cfg(test)]
use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;
use url::{Host, Url};

#[path = "projections.rs"]
mod projections;
#[path = "vector_radix.rs"]
mod radix;
pub(crate) use radix::{check, maintain, seal, status};
pub(crate) use projections::{payload_bytes, rerank_only, should_embed, CHECK_SQL};
use projections::{Geometry, Scorer};

const FORMAT: &str = "sift-hadamard2-msb-v1";
const FULL_SCAN: i64 = 4096;
const BANDS: usize = 6;
const BUCKET_CAP: usize = 96;

pub fn init(db: &Connection) -> Result<()> {
    // Old unbound stores can lack the 16 or 48 byte CHECK alternatives.
    // Replace just its empty vector tables in the writer's schema transaction.
    // Never rewrite a populated code table, or forget a binding after deletes.
    let schema: Option<String> = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name='vector_codes'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if schema.is_some_and(|s| !s.contains("16,32,48,64"))
        && !db.prepare("SELECT 1 FROM vector_meta LIMIT 1")?.exists([])?
        && !db.prepare("SELECT 1 FROM vector_codes LIMIT 1")?.exists([])?
    {
        db.execute_batch("DROP TABLE vector_codes; DROP TABLE vector_meta;")?;
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS vector_meta(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            model TEXT NOT NULL, dim INTEGER NOT NULL CHECK(dim IN (128,256,512)),
            format TEXT NOT NULL, population INTEGER NOT NULL DEFAULT 0 CHECK(population>=0)
        );
        CREATE TABLE IF NOT EXISTS vector_codes(
            id INTEGER PRIMARY KEY REFERENCES docs(id) ON DELETE CASCADE,
            code BLOB NOT NULL CHECK(length(code) IN (16,32,48,64))
        );
        CREATE TRIGGER IF NOT EXISTS vector_add AFTER INSERT ON vector_codes
          BEGIN UPDATE vector_meta SET population=population+1 WHERE singleton=1; END;
        CREATE TRIGGER IF NOT EXISTS vector_drop AFTER DELETE ON vector_codes
          BEGIN UPDATE vector_meta SET population=population-1 WHERE singleton=1; END;",
    )?;
    let configured = setting("SIFT_VECTOR_INDEX")?;
    if radix::init(db, configured.as_deref())? { return Ok(()); }
    // The legacy path uses one SQLite expression index per band.
    for band in 0..BANDS {
        let start = band * 3 + 1;
        db.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS vector_band_{band}
             ON vector_codes(substr(code,{start},3));"
        ))?;
    }
    Ok(())
}

fn setting(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().to_owned())),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(_) => Err(anyhow!("{name} must contain valid UTF-8")),
    }
}

fn model_for_db() -> Result<String> {
    let model = setting("SIFT_EMBED_MODEL")?.unwrap_or_else(|| "manual".to_owned());
    ensure!(model.len() <= 512, "embedding model name too long");
    Ok(model)
}

fn population(db: &Connection, model: &str, dim: usize) -> Result<Option<i64>> {
    population_for(db, model, dim, &Geometry::get()?.format(dim)?)
}

fn population_for(db: &Connection, model: &str, dim: usize, codec: &str) -> Result<Option<i64>> {
    let stored = db
        .query_row(
            "SELECT model,dim,format,population FROM vector_meta WHERE singleton=1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()?;
    if let Some((name, width, format, count)) = stored {
        ensure!(name == model && width == dim as i64 && format == codec,
                "vector model, dimension or encoding mismatch; use the original embedding space or a fresh index");
        return Ok(Some(count));
    }
    Ok(None)
}

fn validate(v: &[f32]) -> Result<()> {
    ensure!(
        matches!(v.len(), 128 | 256 | 512),
        "expected 128, 256 or 512 embedding components"
    );
    ensure!(
        v.iter().all(|x| x.is_finite()) && v.iter().any(|&x| x != 0.0),
        "embedding must be finite and nonzero"
    );
    Ok(())
}

// Two orthogonal sign/Hadamard passes spread sparse, constant or skewed input
// coordinates before taking signs. This is deterministic, with no trained state.
// The constant transform scale cancels when we normalize the result.
fn rotate(v: &[f32]) -> Result<Vec<f64>> {
    validate(v)?;
    let mut x: Vec<f64> = v.iter().copied().map(f64::from).collect();
    let mut seed = 0xf13a_78c2_c49c_01d5u64;
    for _ in 0..2 {
        for y in &mut x {
            seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            if (z ^ (z >> 31)) & 1 == 1 {
                *y = -*y;
            }
        }
        let mut half = 1;
        while half < x.len() {
            for chunk in x.chunks_exact_mut(2 * half) {
                let (left, right) = chunk.split_at_mut(half);
                for (a, b) in left.iter_mut().zip(right) {
                    (*a, *b) = (*a + *b, *a - *b);
                }
            }
            half *= 2;
        }
    }
    let norm = x.iter().map(|y| y * y).sum::<f64>().sqrt();
    for y in &mut x {
        *y /= norm;
    }
    Ok(x)
}

fn pack(x: &[f64]) -> Vec<u8> {
    x.chunks_exact(8)
        .map(|chunk| {
            chunk
                .iter()
                .fold(0u8, |a, &b| (a << 1) | u8::from(b >= 0.0))
        })
        .collect()
}

/// Call in the same transaction as the document insert/update. A fresh database
/// binds the model and dimension at the first vector, even after later deletes.
pub fn index(db: &Connection, id: i64, v: &[f32]) -> Result<()> {
    index_with_quality(db, id, v, 0.5)
}

pub fn index_with_quality(db: &Connection, id: i64, v: &[f32], quality: f64) -> Result<()> {
    write_code(db, id, v, quality, Geometry::get()?)
}

fn write_code(db: &Connection, id: i64, v: &[f32], quality: f64, geometry: &Geometry) -> Result<()> {
    let code = geometry.encode(v, quality)?;
    let format = geometry.format(v.len())?;
    let model = model_for_db()?;
    db.execute(
        "INSERT INTO vector_meta(singleton,model,dim,format)
         VALUES(1,?1,?2,?3) ON CONFLICT(singleton) DO NOTHING",
        params![model, v.len() as i64, format],
    )?;
    population_for(db, &model, v.len(), &format)?.context("missing vector metadata")?;
    db.execute(
        "INSERT INTO vector_codes(id,code) VALUES(?1,?2)
         ON CONFLICT(id) DO UPDATE SET code=excluded.code
         WHERE vector_codes.code<>excluded.code",
        params![id, code],
    )?;
    Ok(())
}

pub fn remove(db: &Connection, id: i64) -> Result<()> {
    db.execute("DELETE FROM vector_codes WHERE id=?1", [id])?;
    Ok(())
}

// Each query pays for at most 16, 32 or 64 small tables. A candidate takes one
// lookup per byte instead of evaluating one branch per bit or unpacking floats.
fn score_table(x: &[f64]) -> Vec<[f64; 256]> {
    let scale = (x.len() as f64).sqrt().recip();
    x.chunks_exact(8)
        .map(|chunk| {
            let mut table = [0.0; 256];
            table[0] = -chunk.iter().sum::<f64>() * scale;
            for i in 1usize..256 {
                table[i] =
                    table[i & (i - 1)] + 2.0 * scale * chunk[7 - i.trailing_zeros() as usize];
            }
            table
        })
        .collect()
}

fn score(tables: &[[f64; 256]], code: &[u8]) -> Result<f64> {
    ensure!(tables.len() == code.len(), "corrupt vector code length");
    Ok(tables
        .iter()
        .zip(code)
        .map(|(t, &b)| t[b as usize])
        .sum::<f64>()
        .clamp(-1.0, 1.0))
}

// Prefix keys are unsigned, big-endian, 24-bit values. The range is inclusive.
fn prefix_range(key: u32, width: usize) -> ([u8; 3], [u8; 3]) {
    let suffix = (1u32 << (24 - width)) - 1;
    let bytes = |v: u32| [(v >> 16) as u8, (v >> 8) as u8, v as u8];
    (bytes(key & !suffix), bytes(key | suffix))
}

fn probes(q: &[f64], width: usize) -> Vec<u32> {
    // Probe all one-bit disagreements and pairs among the six least certain
    // signs. Near-zero query coordinates are particularly prone to flipping.
    let mut bits: Vec<usize> = (0..width).collect();
    bits.sort_by(|&a, &b| q[a].abs().total_cmp(&q[b].abs()));
    let mut masks = vec![0];
    masks.extend(bits.iter().map(|&b| 1u32 << (23 - b)));
    for i in 0..6 {
        for j in 0..i {
            masks.push((1u32 << (23 - bits[i])) | (1u32 << (23 - bits[j])));
        }
    }
    masks
}

fn top_hits(mut hits: Vec<(i64, f64)>, limit: usize) -> Vec<(i64, f64)> {
    let order = |a: &(i64, f64), b: &(i64, f64)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0));
    // The ID tie-breaker must participate in partitioning as well as sorting.
    if hits.len() > limit {
        hits.select_nth_unstable_by(limit, order);
        hits.truncate(limit);
    }
    hits.sort_unstable_by(order);
    hits
}

// Recomputing a top-k threshold once per k arrivals avoids one heap update
// per document. The stale threshold is conservative and can only cost work.
struct Pool {
    hits: Vec<(i64, f64)>,
    limit: usize,
    floor: f64,
}

impl Pool {
    fn new(limit: usize) -> Self {
        Self { hits: Vec::new(), limit, floor: f64::NEG_INFINITY }
    }

    fn offer(&mut self, id: i64, code: &[u8], scorer: &Scorer) -> Result<()> {
        if let Some(value) = scorer.score_above(code, self.floor)? {
            self.hits.push((id, value));
            if self.hits.len() >= self.limit.saturating_mul(2).max(64) {
                self.hits = top_hits(std::mem::take(&mut self.hits), self.limit);
                self.floor = self.hits.last().map_or(f64::NEG_INFINITY, |hit|hit.1);
            }
        }
        Ok(())
    }

    fn finish(self) -> Vec<(i64, f64)> { top_hits(self.hits, self.limit) }
}

/// Approximate above FULL_SCAN. Bounds work even for heavily skewed buckets,
/// at the cost of potentially missing neighbors. Results use score descending,
/// then document ID ascending. A missing vector index yields no candidates.
pub fn search(db: &Connection, v: &[f32], limit: usize) -> Result<Vec<(i64, f64)>> {
    candidates(db, v, limit, false)
}

/// A structured lexical constraint defines a small, closed candidate set.
/// Score those codes directly. Global neighbors outside that set can never
/// qualify, and an LSH miss shouldn't throw away a qualifying vector.
pub(crate) fn score_ids(
    db: &Connection, v: &[f32], ids: impl Iterator<Item = i64>,
) -> Result<Vec<(i64, f64)>> {
    let x = Geometry::get()?.project(v)?;
    if population(db, &model_for_db()?, v.len())?.unwrap_or(0) == 0 {
        return Ok(Vec::new());
    }
    let scorer = Scorer::new(&x, Geometry::get()?)?;
    let mut stmt = db.prepare_cached("SELECT code FROM vector_codes WHERE id=?")?;
    let mut hits = Vec::new();
    for id in ids {
        let mut rows = stmt.query([id])?;
        if let Some(row) = rows.next()? {
            hits.push((id, scorer.score(row.get_ref(0)?.as_blob()?)?));
        }
    }
    Ok(top_hits(hits, usize::MAX))
}

/// For filtered searches the query layer applies the limit *after* the
/// metadata predicate. Keep all scores in the bounded probe pool for it.
pub(crate) fn candidates(
    db: &Connection, v: &[f32], limit: usize, filtered: bool,
) -> Result<Vec<(i64, f64)>> {
    retrieve(db, v, limit, filtered, Geometry::get()?)
}

fn retrieve(
    db: &Connection, v: &[f32], limit: usize, filtered: bool, geometry: &Geometry,
) -> Result<Vec<(i64, f64)>> {
    let x = geometry.project(v)?;
    let count = population_for(db, &model_for_db()?, v.len(), &geometry.format(v.len())?)?.unwrap_or(0);
    if count == 0 || limit == 0 {
        return Ok(Vec::new());
    }
    let scorer = Scorer::new(&x, geometry)?;
    let scan_cap = if filtered { 4 * FULL_SCAN } else { FULL_SCAN };
    let limit = if filtered { usize::MAX } else { limit };
    let mut pool = Pool::new(limit);
    if count <= scan_cap {
        // The primary key guarantees uniqueness. Only LSH probes can overlap.
        let mut stmt = db.prepare_cached("SELECT id,code FROM vector_codes LIMIT ?")?;
        let mut rows = stmt.query([scan_cap])?;
        while let Some(row) = rows.next()? {
            pool.offer(row.get(0)?, row.get_ref(1)?.as_blob()?, &scorer)?;
        }
        return Ok(pool.finish());
    }
    if radix::enabled(db)? {
        radix::candidates(db, &x, filtered, &mut pool, &scorer)?;
        return Ok(pool.finish());
    }
    let mut seen = HashSet::new();
    let mut consume = |mut rows: rusqlite::Rows<'_>| -> Result<()> {
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)?;
            if seen.insert(id) {
                pool.offer(id, row.get_ref(1)?.as_blob()?, &scorer)?;
            }
        }
        Ok(())
    };
    // Aim for about 32 rows per probed key under uniform signs. Alternate
    // traversal directions across bands to avoid always favoring old IDs.
    let target = if filtered { 64.0 } else { 32.0 };
    let bucket_cap = if filtered { BUCKET_CAP * 2 } else { BUCKET_CAP };
    let width = ((count as f64 / target).log2().ceil() as usize).clamp(8, 24);
    let packed = pack(&x);
    // Use only complete 24-bit keys. 128-bit documents participate in
    // the first five bands. With mixed widths a one-byte sixth key falls
    // below the corresponding three-byte lower bound.
    for band in 0..BANDS.min(packed.len() / 3) {
        let i = band * 3;
        let key = u32::from_be_bytes([0, packed[i], packed[i + 1], packed[i + 2]]);
        let order = if band % 2 == 0 { "ASC" } else { "DESC" };
        let expr = format!("substr(code,{},3)", i + 1);
        let mut stmt = db.prepare_cached(&format!(
            "SELECT id,code FROM vector_codes INDEXED BY vector_band_{band}
             WHERE {expr} BETWEEN ?1 AND ?2
             ORDER BY {expr} {order},id {order} LIMIT {bucket_cap}"
        ))?;
        // Also inspect the precise bucket when the coarser range overflows.
        for mask in probes(&x[i * 8..], width) {
            let (lo, hi) = prefix_range(key ^ mask, width);
            consume(stmt.query(params![&lo[..], &hi[..]])?)?;
        }
        if width < 24 {
            let (lo, hi) = prefix_range(key, 24);
            consume(stmt.query(params![&lo[..], &hi[..]])?)?;
        }
    }
    Ok(pool.finish())
}

// Only process configuration can select a destination. Never use a URL from
// a document or query, send data through redirects, or log the response body.
fn endpoint(raw: &str) -> Result<Url> {
    ensure!(raw.len() <= 4096, "endpoint URL too long");
    let url = Url::parse(raw).context("invalid model URL")?;
    let local = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local),
        "model endpoint requires HTTPS or loopback HTTP"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none() && url.fragment().is_none(),
        "do not include credentials or fragments in model URLs"
    );
    Ok(url)
}

fn client() -> Result<&'static Client> {
    static HTTP: OnceLock<Client> = OnceLock::new();
    if let Some(c) = HTTP.get() {
        return Ok(c);
    }
    let c = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()?;
    Ok(HTTP.get_or_init(|| c))
}

// The blocking model client must be created and used outside a Tokio
// runtime. Only a configured model call needs this handoff. CLI calls
// and the ordinary local lexical reader keep their synchronous path.
fn post<T: DeserializeOwned + Send>(url: Url, key: &str, payload: Value) -> Result<T> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::scope(|scope| {
            std::thread::Builder::new().name("sift-model".into())
                .spawn_scoped(scope, move || blocking_post(url, key, payload))?
                .join().map_err(|_| anyhow!("model client worker stopped"))?
        });
    }
    blocking_post(url, key, payload)
}

fn blocking_post<T: DeserializeOwned>(url: Url, key: &str, payload: Value) -> Result<T> {
    let mut request = client()?.post(url).json(&payload);
    if let Some(secret) = setting(key)? {
        ensure!(secret.len() <= 8192, "invalid model credential length");
        request = request.bearer_auth(secret);
    }
    let response = request
        .send()
        .map_err(|_| anyhow!("model request failed"))?;
    ensure!(
        response.status().is_success(),
        "model HTTP status {}",
        response.status()
    );
    const MAX: usize = 128 * 1024;
    let mut body = Vec::new();
    response
        .take(MAX as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| anyhow!("failed reading model response"))?;
    ensure!(body.len() <= MAX, "model response too large");
    serde_json::from_slice(&body).map_err(|_| anyhow!("invalid model response"))
}

fn clip(text: &str, max_bytes: usize) -> &str {
    let mut n = text.len().min(max_bytes);
    while !text.is_char_boundary(n) {
        n -= 1;
    }
    &text[..n]
}

#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingRow>,
    model: Option<String>,
}

#[derive(Deserialize)]
struct EmbeddingRow {
    embedding: Vec<f32>,
}

/// OpenAI-compatible full /v1/embeddings URL. With no SIFT_EMBED_URL the
/// function returns None without constructing an HTTP client.
pub fn embed(text: &str) -> Result<Option<Vec<f32>>> {
    let Some(raw) = setting("SIFT_EMBED_URL")? else {
        return Ok(None);
    };
    let model = setting("SIFT_EMBED_MODEL")?.context("set SIFT_EMBED_MODEL")?;
    ensure!(model.len() <= 512, "embedding model name too long");
    let mut body = json!({"model": model, "input": clip(text, 8192), "encoding_format": "float"});
    let dim = setting("SIFT_EMBED_DIM")?
        .map(|v| v.parse::<usize>())
        .transpose()?;
    if let Some(d) = dim {
        ensure!(matches!(d, 128 | 256 | 512), "SIFT_EMBED_DIM must be 128, 256 or 512");
        body["dimensions"] = json!(d);
    }
    let mut reply: EmbeddingResponse = post(endpoint(&raw)?, "SIFT_EMBED_KEY", body)?;
    if let Some(name) = reply.model {
        ensure!(
            name == model,
            "embedding service returned a different model"
        );
    }
    ensure!(reply.data.len() == 1, "expected one embedding result");
    let vector = reply.data.remove(0).embedding;
    validate(&vector)?;
    if let Some(d) = dim {
        ensure!(
            vector.len() == d,
            "embedding service returned a different dimension"
        );
    }
    Ok(Some(vector))
}

pub(crate) fn signature(h: &mut blake3::Hasher) {
    projections::signature(h);
    if let Ok(count @ 2..=8) = passage_count("SIFT_EMBED_PASSAGES", 8) {
        h.update(b"passage-pool-v1");
        h.update(&[count as u8]);
    }
}

fn passage_count(name: &str, max: usize) -> Result<usize> {
    let count = setting(name)?.map(|v| v.parse::<usize>())
        .transpose().with_context(|| format!("invalid {name}"))?.unwrap_or(1);
    ensure!((1..=max).contains(&count), "{name} must be 1..={max}");
    Ok(count)
}

// Sample the lead, evenly spaced interior spans and the final words. Byte
// offsets from split_whitespace keep the cuts on UTF-8 boundaries. Retain
// only the start/end offsets of at most eight slices even for long pages.
fn passage_views(text: &str, requested: usize, width: usize) -> Vec<&str> {
    if requested <= 1 { return vec![text]; }
    let words = text.split_whitespace().count();
    let count = requested.min(words.div_ceil(width));
    if count <= 1 { return vec![text]; }
    let len = width.min(words / count);
    let mut views = Vec::with_capacity(count);
    let mut words_iter = text.split_whitespace().enumerate().peekable();
    for i in 0..count {
        let start = (words - len) * i / (count - 1);
        while words_iter.peek().is_some_and(|(index, _)| *index < start) {
            words_iter.next();
        }
        let Some((_, first)) = words_iter.next() else { break };
        let last = words_iter.by_ref().take(len - 1).last().map_or(first, |(_, w)| w);
        let base = text.as_ptr() as usize;
        let begin = first.as_ptr() as usize - base;
        let end = last.as_ptr() as usize - base + last.len();
        let view = &text[begin..end];
        if !views.contains(&view) { views.push(view); }
    }
    views
}

// Each passage has unit mass before pooling so an encoder's output norm
// cannot silently dominate the remaining text. Keep the lead for the rare
// case of an exactly cancelling pair. No partial vector is committed on error.
fn pooled_embedding(
    title: Option<&str>, text: &str, requested: usize, width: usize,
    mut encode: impl FnMut(&str) -> Result<Option<Vec<f32>>>,
) -> Result<Option<Vec<f32>>> {
    let views = passage_views(text, requested, width);
    let first = match title {
        Some(t) => format!("{}\n{}", t, clip(views[0], 8192)),
        None => views[0].to_owned(),
    };
    let Some(lead) = encode(&first)? else { return Ok(None) };
    if views.len() == 1 { return Ok(Some(lead)); }
    let mut sum = vec![0.0f64; lead.len()];
    let mut add = |v: &[f32], weight: f64| -> Result<()> {
        validate(v)?;
        ensure!(v.len() == sum.len(), "passage embedding dimension changed");
        let norm = v.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>().sqrt();
        for (total, &x) in sum.iter_mut().zip(v) {
            *total += weight * f64::from(x) / norm;
        }
        Ok(())
    };
    add(&lead, if title.is_some() { 1.25 } else { 1.0 })?;
    for view in &views[1..] {
        let v = encode(view)?.context("missing passage embedding")?;
        add(&v, 1.0)?;
    }
    let norm = sum.iter().map(|x| x*x).sum::<f64>().sqrt();
    if norm <= 1e-10 { return Ok(Some(lead)); }
    let pooled: Vec<_> = sum.iter().map(|v| (v / norm) as f32).collect();
    validate(&pooled)?;
    Ok(Some(pooled))
}

pub(crate) fn embed_document(title: &str, text: &str) -> Result<Option<Vec<f32>>> {
    let n = passage_count("SIFT_EMBED_PASSAGES", 8)?;
    pooled_embedding(Some(title), text, n, 64, embed)
}

pub(crate) fn embed_query(text: &str) -> Result<Option<Vec<f32>>> {
    let n = passage_count("SIFT_QUERY_PASSAGES", 4)?;
    if n == 1 { return embed(text); }
    pooled_embedding(None, text, n, 24, embed)
}

#[cfg(test)]
mod passage_tests {
    use super::*;
    #[test]
    fn sample_edges_and_pool_scaled_views() -> Result<()> {
        let text = "واحد اثنان   blue green red sun snow moon";
        assert_eq!(passage_views(text, 3, 2), ["واحد اثنان", "green red", "snow moon"]);
        assert_eq!(passage_views("", 8, 64), [""]);
        assert_eq!(passage_views("hello   space", 1, 64), ["hello   space"]);
        assert_eq!(passage_views("a b a b a b", 3, 2), ["a b"]);
        let mut inputs = vec![];
        let v = pooled_embedding(Some("title"), "a b c d", 2, 2, |input| {
            inputs.push(input.to_string());
            let mut vec = vec![0.0; 128];
            if input == "c d" { vec[1] = 100.0; } else { vec[0] = 1.0; }
            Ok(Some(vec))
        })?.unwrap();
        assert_eq!(inputs, ["title\na b", "c d"]);
        assert!((v[0] / v[1] - 1.25).abs() < 1e-5);
        assert!((v.iter().map(|x| x*x).sum::<f32>() - 1.0).abs() < 1e-5);
        Ok(())
    }

    #[test]
    fn default_request_and_bad_passages() -> Result<()> {
        let long = "x".repeat(9000);
        let mut calls = 0;
        pooled_embedding(Some("T"), &long, 1, 64, |request| {
            calls += 1;
            assert_eq!(request, format!("T\n{}", &long[..8192]));
            Ok(Some(vec![2.0; 128]))
        })?;
        assert_eq!(calls, 1);
        assert!(pooled_embedding(None, "a b", 2, 1, |input| {
            Ok(Some(vec![1.0; if input == "a" { 128 } else { 256 }]))
        }).is_err());
        let v = pooled_embedding(None, "a b", 2, 1, |input| {
            Ok(Some(vec![if input == "a" { 1.0 } else { -1.0 }; 128]))
        })?.unwrap();
        assert_eq!(v, vec![1.0; 128]);
        Ok(())
    }
}

#[derive(Deserialize)]
struct RerankResponse {
    results: Vec<Ranked>,
}

#[derive(Deserialize)]
struct Ranked {
    index: usize,
    relevance_score: f64,
}

fn align(results: Vec<Ranked>, n: usize) -> Result<Vec<f64>> {
    ensure!(results.len() == n, "incomplete rerank response");
    let mut scores = vec![f64::NAN; n];
    for row in results {
        ensure!(
            row.index < n && scores[row.index].is_nan() && row.relevance_score.is_finite(),
            "invalid rerank index or score"
        );
        scores[row.index] = row.relevance_score;
    }
    Ok(scores)
}

/// Cohere-compatible full /rerank URL. Each returned score corresponds to the
/// input at the same offset, irrespective of response order.
pub fn rerank(query: &str, texts: &[String]) -> Result<Option<Vec<f64>>> {
    let Some(raw) = setting("SIFT_RERANK_URL")? else {
        return Ok(None);
    };
    if texts.is_empty() {
        return Ok(Some(Vec::new()));
    }
    ensure!(
        texts.len() <= 100,
        "reranking supports up to 100 candidates"
    );
    let model = setting("SIFT_RERANK_MODEL")?.context("set SIFT_RERANK_MODEL")?;
    ensure!(model.len() <= 512, "reranking model name too long");
    let docs: Vec<_> = texts.iter().map(|s| clip(s, 4096)).collect();
    let result: RerankResponse = post(
        endpoint(&raw)?,
        "SIFT_RERANK_KEY",
        json!({
            "query": clip(query, 4096), "documents": docs, "model": model, "top_n": texts.len()
        }),
    )?;
    Ok(Some(align(result.results, texts.len())?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE docs(id INTEGER PRIMARY KEY);
             INSERT INTO docs VALUES(1),(2),(3);",
        )?;
        init(&db)?;
        init(&db)?;
        Ok(db)
    }

    #[test]
    fn partial_selection_matches_full_sort_with_ties() {
        let hits: Vec<_> = (1i64..=4096).rev().map(|i| (i, (i % 7) as f64)).collect();
        let mut expected = hits.clone();
        expected.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for k in [0, 1, 10, 30, 512, 4095, 4096, 8192] {
            assert_eq!(top_hits(hits.clone(), k), expected[..k.min(hits.len())]);
        }
    }

    fn original_scan(db: &Connection, v: &[f32], limit: usize) -> Result<Vec<(i64, f64)>> {
        let x = rotate(v)?;
        population(db, &model_for_db()?, v.len())?;
        let tables = score_table(&x);
        let mut scores = HashMap::<i64, f64>::new();
        let mut stmt = db.prepare("SELECT id,code FROM vector_codes LIMIT 4096")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id = row.get::<_, i64>(0)?;
            if let std::collections::hash_map::Entry::Vacant(entry) = scores.entry(id) {
                entry.insert(score(&tables, row.get_ref(1)?.as_blob()?)?);
            }
        }
        let mut hits: Vec<_> = scores.into_iter().collect();
        hits.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hits.truncate(limit);
        Ok(hits)
    }

    #[test]
    #[ignore = "release diagnostic for synthetic in-memory SQLite vector retrieval"]
    fn measure_vector_geometry() -> Result<()> {
        use std::hint::black_box;
        use std::time::Instant;

        for dim in [256, 512] {
            let db = db()?;
            let query = vec![1.0; dim];
            index(&db, 1, &query)?;
            let mut seed = 13u64;
            db.execute_batch(
                "WITH RECURSIVE ids(i) AS (SELECT 4 UNION ALL SELECT i+1 FROM ids WHERE i<4096)
                 INSERT INTO docs SELECT i FROM ids;",
            )?;
            let mut stmt = db.prepare("INSERT INTO vector_codes VALUES(?1,?2)")?;
            let mut code = vec![0u8; dim / 8];
            for id in 2..=FULL_SCAN {
                for byte in &mut code {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    *byte = (seed >> 56) as u8;
                }
                stmt.execute(params![id, code])?;
            }
            drop(stmt);
            assert_eq!(original_scan(&db, &query, 30)?, search(&db, &query, 30)?);
            let mut elapsed = [Duration::ZERO; 2];
            for round in 0usize..128 {
                for mode in [round % 2, 1 - round % 2] {
                    let start = Instant::now();
                    let scan = if mode == 0 { original_scan } else { search };
                    black_box(scan(&db, &query, 30)?);
                    elapsed[mode] += start.elapsed();
                }
            }
            println!(
                "GEOMETRY dim={dim} rows={FULL_SCAN} k=30 rounds=128 old_qps={:.1} new_qps={:.1}",
                128.0 / elapsed[0].as_secs_f64(),
                128.0 / elapsed[1].as_secs_f64()
            );
        }
        Ok(())
    }

    #[test]
    fn rotation_and_asymmetric_scores() -> Result<()> {
        for n in [128usize, 256, 512] {
            let mut impulse = vec![0.0; n];
            impulse[5] = 1.0;
            let x = rotate(&impulse)?;
            let other = rotate(&vec![1.0; n])?;
            let inner = x.iter().zip(&other).map(|(a, b)| a * b).sum::<f64>();
            assert!((inner - (n as f64).sqrt().recip()).abs() < 1e-10);
            let code = pack(&x);
            assert_eq!(code.len(), n / 8);
            let ones = code.iter().map(|b| b.count_ones() as usize).sum::<usize>();
            assert!(ones > n / 4 && ones < 3 * n / 4);
            let table = score_table(&x);
            let similarity = score(&table, &code)?;
            assert!(similarity > 0.6 && similarity <= 1.0);
            let other_code = pack(&other);
            let expected = x
                .iter()
                .zip(&other)
                .map(|(&q, &d)| if d >= 0.0 { q } else { -q })
                .sum::<f64>()
                / (n as f64).sqrt();
            assert!((score(&table, &other_code)? - expected).abs() < 1e-10);
            assert!(score(&table, &other_code[1..]).is_err());
        }
        assert!(rotate(&[1.0; 255]).is_err());
        assert!(rotate(&[0.0; 256]).is_err());
        assert!(rotate(&[f32::NAN; 256]).is_err());
        assert!(rotate(&[f32::INFINITY; 512]).is_err());
        Ok(())
    }

    #[test]
    fn index_upsert_mismatch_and_deletion() -> Result<()> {
        let db = db()?;
        let positive = [1.0; 256];
        let negative = [-1.0; 256];
        assert!(search(&db, &positive, 10)?.is_empty());
        index(&db, 1, &negative)?;
        index(&db, 2, &positive)?;
        assert_eq!(search(&db, &positive, 1)?[0].0, 2);
        index(&db, 1, &positive)?;
        let hits = search(&db, &positive, 3)?;
        assert_eq!(hits, original_scan(&db, &positive, 3)?);
        assert_eq!(hits.iter().map(|h| h.0).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(population(&db, &model_for_db()?, 256)?, Some(2));
        assert!(index(&db, 3, &[1.0; 512]).is_err());
        assert!(search(&db, &[1.0; 512], 5).is_err());
        remove(&db, 2)?;
        db.execute("DELETE FROM docs WHERE id=1", [])?;
        assert_eq!(population(&db, &model_for_db()?, 256)?, Some(0));
        assert!(search(&db, &positive, 2)?.is_empty());
        db.execute("UPDATE vector_meta SET model=model||'!'", [])?;
        assert!(index(&db, 3, &positive).is_err());
        assert!(search(&db, &positive, 1).is_err());
        Ok(())
    }

    #[test]
    fn lsh_probes_and_skewed_buckets() -> Result<()> {
        for dim in [128, 512] {
            let db = db()?;
            let v = vec![1.0; dim];
            index(&db, 1, &v)?;
            // Enough identical codes to force the bounded indexed path,
            // including an exact duplicate at each end of the ID range.
            db.execute_batch(
                "WITH RECURSIVE ids(i) AS (SELECT 4 UNION ALL SELECT i+1 FROM ids WHERE i<5000)
                 INSERT INTO docs SELECT i FROM ids;
                 INSERT INTO vector_codes SELECT id,(SELECT code FROM vector_codes WHERE id=1)
                 FROM docs WHERE id>1;",
            )?;
            let hits = search(&db, &v, 5000)?;
            assert_eq!(hits.len(), BUCKET_CAP * 2);
            assert_eq!(hits[0].0, 1);
            assert_eq!(hits.last().unwrap().0, 5000);
        }
        assert_eq!(prefix_range(0xabcdef, 8), ([0xab, 0, 0], [0xab, 255, 255]));
        assert_eq!(
            prefix_range(0xabcdef, 24),
            ([0xab, 0xcd, 0xef], [0xab, 0xcd, 0xef])
        );
        let masks = probes(&[0.0; 24], 24);
        assert_eq!(masks.len(), 40);
        assert!(masks.contains(&1) && masks.contains(&(3 << 22)));
        Ok(())
    }

    #[test]
    fn model_endpoint_and_rerank_contract() -> Result<()> {
        assert!(endpoint("http://localhost:8000/v1/embeddings").is_ok());
        assert!(endpoint("http://[::1]:8080/rerank").is_ok());
        assert!(endpoint("http://example.org/rerank").is_err());
        assert!(endpoint("https://user:secret@example.org/rerank").is_err());
        assert!(endpoint("file:///tmp/model.json").is_err());
        assert_eq!(clip("Aλx", 2), "A");
        let reply: RerankResponse = serde_json::from_value(json!({
            "results": [{"index":1,"relevance_score":0.9},{"index":0,"relevance_score":0.1}]
        }))?;
        assert_eq!(align(reply.results, 2)?, [0.1, 0.9]);
        let row = |index| Ranked {
            index,
            relevance_score: 0.2,
        };
        assert!(align(vec![row(1), row(1)], 2).is_err());
        assert!(align(vec![row(2), row(0)], 2).is_err());
        assert!(align(vec![row(0)], 2).is_err());
        Ok(())
    }
}
