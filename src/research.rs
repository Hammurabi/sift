//! Read-only tools for building grounded prompts and exploring the current index.
//! Never fetch a supplied URL. Quotes come exclusively from retained body spans.
use crate::{
    cache::Cache,
    columns::Reader,
    query::{self, Search},
    store::{canonical_url, urls},
};
use anyhow::{anyhow, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use url::Url;

#[path = "research_select.rs"]
mod select;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Lookup {
    url: Option<String>,
    digest: Option<String>,
}

fn document(db: &Connection, lookup: Lookup) -> Result<Value> {
    // Prefix IDs can be released and reused. Resolve the compact key and
    // read its display group under the same SQLite snapshot.
    let tx = db.unchecked_transaction()?;
    let base = urls::expand(&tx, "SELECT d.id,d.url,title,lang,tier,body,description,
        lower(hex(digest)),timestamp,quality FROM docs d WHERE ")?;
    let (predicate, key) = match (lookup.url, lookup.digest) {
        (Some(address), None) => {
            let canonical = canonical_url(&address)?;
            let key = urls::key(&tx, &canonical, false)?.into_owned();
            (urls::predicate!("?1"), rusqlite::types::Value::Text(key))
        }
        (None, Some(hash)) => {
            let digest = blake3::Hash::from_hex(hash).map_err(|_| anyhow!("invalid body digest"))?;
            ("substr(digest,1,8)=substr(?1,1,8) AND digest=?1",
             rusqlite::types::Value::Blob(digest.as_bytes().to_vec()))
        }
        _ => return Err(anyhow!("provide either url or digest")),
    };
    // Keep the predicate on the indexed column, never on its expansion.
    let mut stmt = tx.prepare_cached(&format!("{base}{predicate}"))?;
    let mut rows = stmt.query([key])?;
    let row = rows.next()?.context("document is not indexed")?;
    let id: i64 = row.get(0)?;
    let address = row.get_ref(1)?.as_str()?;
    let packed = row.get_ref(5)?.as_blob()?;
    let (title, text): (String, String) = if packed.is_empty() {
        (row.get(2)?, row.get(6)?)
    } else {
        Reader::default().decode(&tx, id, packed, row.get_ref(2)?.as_str()?, address)?
    };
    let tier = row.get_ref(4)?.as_str()?;
    Ok(json!({
        "id":id, "url":address, "title":title, "text":text,
        "lang":row.get_ref(3)?.as_str()?, "tier":tier, "summary_only":tier=="compact",
        "body_digest":row.get_ref(7)?.as_str()?, "timestamp":row.get::<_,i64>(8)?,
        "quality":row.get::<_,f64>(9)?,
    }))
}

fn changes(db: &Connection, after_id: i64, limit: usize) -> Result<Value> {
    // AUTOINCREMENT gives a monotone cursor even on backfills and on
    // consecutive imports with identical timestamps. No new writes or log.
    ensure!(after_id >= 0 && limit <= 100, "after_id >= 0 and limit <= 100");
    let mut stmt = db.prepare_cached(&urls::expand(db,
        "SELECT id,d.url,timestamp,tier,lower(hex(digest)) FROM docs d
         WHERE id>? ORDER BY id LIMIT ?")?)?;
    let mut rows = stmt.query(params![after_id, (limit+1) as i64])?;
    let mut docs = Vec::new();
    let mut next = after_id;
    let mut more = false;
    while let Some(r) = rows.next()? {
        if docs.len() == limit { more = true; break; }
        next = r.get(0)?;
        docs.push(json!({
            "id":next,"url":r.get_ref(1)?.as_str()?, "timestamp":r.get::<_,i64>(2)?,
            "tier":r.get_ref(3)?.as_str()?, "body_digest":r.get_ref(4)?.as_str()?,
        }));
    }
    Ok(json!({"results":docs,"next_after_id":next,"has_more":more}))
}

// A missing row means a withdrawn document. A NULL date means no known
// publication date, including on indexes built before date collection.
fn membership(db: &Connection) -> Result<rusqlite::CachedStatement<'_>> {
    let dates = db.prepare_cached("SELECT 1 FROM sqlite_schema
        WHERE type='table' AND name='skim_publication'")?.exists([])?;
    Ok(db.prepare_cached(if dates {
        "SELECT p.published FROM docs d LEFT JOIN skim_publication p ON d.id=p.id WHERE d.id=?"
    } else {
        "SELECT NULL FROM docs WHERE id=?"
    })?)
}

fn news(db: &Connection, mut s: Search) -> Result<Value> {
    ensure!(s.offset == 0 && s.limit <= 100, "news supports the first 100 results only");
    let limit = if s.limit == 0 { 10 } else { s.limit };
    s.limit = 100;
    s.category = "news".into();
    let mut search = query::search(db, &s)?;
    let hits = search["results"].as_array_mut().context("missing results")?;
    let tx = db.unchecked_transaction()?;
    let mut stmt = membership(&tx)?;
    let mut results = Vec::new();
    for mut hit in hits.drain(..) {
        let id = hit["id"].as_i64().context("missing document id")?;
        let date: Option<Option<i64>> = stmt.query_row([id], |r| r.get(0)).optional()?;
        let Some(published) = date else { continue };
        let captured = hit["timestamp"].as_i64().context("missing timestamp")?;
        hit["published"] = json!(published);
        hit["sort_time"] = json!(published.unwrap_or(captured));
        results.push(hit);
    }
    results.sort_by_key(|h| std::cmp::Reverse(h["sort_time"].as_i64()));
    results.truncate(limit);
    Ok(json!({"results":results,"candidate_window":100,"query":s.q,"warnings":search["warnings"]}))
}

// Input to generated lexical queries is restricted to alphanumeric words.
// In particular a document cannot inject operators, negations or filters.
fn terms(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() <= 48 && w.chars().count() >= 3 && w.chars().any(char::is_alphabetic))
        .map(str::to_lowercase)
        .filter(|w| !matches!(w.as_str(), "the" | "and" | "not" | "are" | "for" | "you" |
            "with" | "how" | "from" | "this" | "that" | "your" | "was" | "has" | "its" |
            "will" | "have" | "new" | "news" | "www" | "com" | "http" | "https"))
}

fn host(address: &str) -> Result<String> {
    let url = Url::parse(address)?;
    Ok(url.host_str().context("missing host")?.trim_start_matches("www.").to_owned())
}

fn trending(db: &Connection, limit: usize) -> Result<Value> {
    ensure!(limit <= 100, "limit <= 100");
    // Fixed cost. Count distinct hosts per title term in two adjacent
    // capture samples so a single prolific site cannot invent a trend.
    let tx = db.unchecked_transaction()?;
    let mut stmt = tx.prepare_cached(&urls::expand(&tx,
        "SELECT id,d.url,title,CASE WHEN title='' AND length(body)<=8192 THEN body END
         FROM docs d ORDER BY timestamp DESC,id LIMIT 256")?)?;
    let mut rows = stmt.query([])?;
    let mut titles = Vec::new();
    let mut display = Reader::default();
    while let Some(r) = rows.next()? {
        let url = r.get_ref(1)?.as_str()?;
        let title = if let rusqlite::types::ValueRef::Blob(frame) = r.get_ref(3)? {
            if frame.is_empty() { continue; }
            display.decode(&tx, r.get(0)?, frame, "", url)?.0
        } else {
            r.get(2)?
        };
        if !title.is_empty() {
            titles.push((host(url)?, title));
        }
    }
    let window = titles.len() / 2;
    let mut frequencies = BTreeMap::<String, [BTreeSet<&str>; 2]>::new();
    for (i, (domain, title)) in titles.iter().take(2 * window).enumerate() {
        for word in terms(title).take(16) {
            frequencies.entry(word).or_default()[usize::from(i >= window)].insert(domain);
        }
    }
    let mut scores = Vec::new();
    for (term, [recent, previous]) in frequencies {
        let (a, b) = (recent.len(), previous.len());
        if a >= 2 && a > b {
            scores.push(((a - b) as f64 / ((a + b) as f64).sqrt(), term, a, b));
        }
    }
    scores.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let results: Vec<_> = scores.into_iter().take(limit).map(|(score, term, a, b)| {
        json!({"term":term,"recent_hosts":a,"previous_hosts":b,"score":score})
    }).collect();
    Ok(json!({"window_documents":window,"results":results}))
}

pub(super) fn get(db: &Connection, path: &str, s: Search, params: &str) -> Result<Value> {
    let mut lookup = Lookup::default();
    let mut after_id = 0;
    for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
        match key.as_ref() {
            "url" => ensure!(lookup.url.replace(value.into_owned()).is_none(), "duplicate url"),
            "digest" => ensure!(lookup.digest.replace(value.into_owned()).is_none(), "duplicate digest"),
            "after_id" => after_id = value.parse()?,
            _ => {}
        }
    }
    let limit = if s.limit == 0 { 10 } else { s.limit };
    match path {
        "/api/document" => document(db, lookup),
        "/api/changes" => changes(db, after_id, limit),
        "/api/news" => news(db, s),
        "/api/trending" => trending(db, limit),
        _ => Err(anyhow!("unknown endpoint")),
    }
}

#[derive(Deserialize)]
struct Batch {
    queries: Vec<Search>,
}

fn batch(db: &Connection, cache: &Cache, bypass: bool, input: Value) -> Result<Value> {
    let Batch { queries } = serde_json::from_value(input)?;
    ensure!((1..=8).contains(&queries.len()), "batch requires 1..8 queries");
    let mut remaining = 100;
    for s in &queries {
        let n = if s.limit == 0 { 10 } else { s.limit };
        ensure!(n <= remaining, "batch result limit exceeds 100");
        remaining -= n;
    }
    let mut pages = Vec::<Value>::with_capacity(queries.len());
    for options in queries {
        pages.push(serde_json::from_str(&cache.search(db, &options, bypass)?)?);
    }
    Ok(json!({"responses":pages}))
}

fn similar(db: &Connection, input: Value, mut s: Search) -> Result<Value> {
    let seed = document(db, serde_json::from_value(input)?)?;
    ensure!(s.offset == 0 && s.limit <= 99 && s.vector.is_none() && s.q.is_empty(),
        "similar requires url or digest, offset 0, limit <= 99 and no query vector or q");
    let title = seed["title"].as_str().context("missing title")?;
    let text = seed["text"].as_str().context("missing text")?;
    let mut weights = BTreeMap::<String, usize>::new();
    for word in terms(title).take(24) {
        *weights.entry(word).or_default() += 4;
    }
    let excerpt: String = text.chars().take(2048).collect();
    for word in terms(&excerpt).take(200) {
        *weights.entry(word).or_default() += 1;
    }
    let mut words: Vec<_> = weights.into_iter().collect();
    words.sort_by_key(|(_, weight)| std::cmp::Reverse(*weight));
    let terms: Vec<_> = words.into_iter().take(8).map(|(word,_)| word).collect();
    ensure!(!terms.is_empty(), "document has no usable keywords");
    s.q = terms.join(" OR ");
    // Never forward words from the seed document to a configured model.
    s.lexical = true;
    let limit = if s.limit == 0 { 10 } else { s.limit };
    s.limit = limit + 1;
    let mut page = query::search(db, &s)?;
    let results = page["results"].as_array_mut().context("missing results")?;
    results.retain(|hit| hit["url"] != seed["url"]);
    results.truncate(limit);
    Ok(json!({"seed":seed["url"],"keywords":terms,"results":results}))
}

struct Candidate {
    hit: Value,
    domain: String,
    text: String,
    words: BTreeSet<String>,
    rank: f64,
    span_query: usize,
    query_ids: Vec<usize>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Budget {
    max_tokens: Option<usize>,
    max_sources: Option<usize>,
    queries: Option<Vec<String>>,
    optimize: bool,
    decompose: bool,
    suggest_refresh: bool,
}

// Rolling publication retires published pages from docs. Never verify against the
// unpublished SQL tail or interpret an unsupported query as a negative.
fn evidence_search(db: &Connection, reader: Option<&crate::live::Reader>, s: &Search) -> Result<Value> {
    let Some(reader) = reader else { return query::search(db, s); };
    let page = reader.lookup(db, s)?.context("exact snapshot reader is unavailable")?;
    ensure!(page["partial"] == false && page["phrase_exact"] == true,
            "unsupported evidence query on the exact lexical snapshot");
    Ok(page)
}

#[cfg(test)]
fn context(db: &Connection, input: Value, s: Search, multi: bool) -> Result<Value> {
    context_with_reader(db, input, s, multi, None)
}

// Collapse across queries by body identity, without comparing raw BM25
// magnitudes. Preserve the exact spans from the first matching query.
fn context_with_reader(db: &Connection, input: Value, mut s: Search, multi: bool,
                       reader: Option<&crate::live::Reader>) -> Result<Value> {
    let budget: Budget = serde_json::from_value(input)?;
    ensure!(reader.is_none() || !budget.optimize,
            "optimized context is unsupported on the exact lexical snapshot");
    let cap = budget.max_tokens.unwrap_or(1024);
    let count = budget.max_sources.unwrap_or(8);
    ensure!((1..=16384).contains(&cap) && (1..=20).contains(&count),
        "max_tokens must be 1..16384 and max_sources 1..20");
    ensure!(s.offset == 0 && s.limit <= 30, "context requires offset 0 and limit <= 30");
    ensure!(budget.optimize || !(budget.decompose || budget.suggest_refresh),
        "decompose and suggest_refresh require optimize");
    ensure!(!budget.decompose || s.vector.is_none(), "decompose excludes query vectors");
    let mut queries = if multi {
        ensure!(s.q.is_empty() && s.vector.is_none(), "research needs queries without q or vector");
        budget.queries.context("missing queries")?
    } else {
        ensure!(budget.queries.is_none(), "use research for multiple queries");
        vec![std::mem::take(&mut s.q)]
    };
    ensure!((1..=6).contains(&queries.len()) && queries.iter().all(|q| {
        !q.trim().is_empty() && q.len() <= 2048
    }), "supply 1..6 nonempty queries of at most 2048 bytes");
    ensure!(queries.iter().map(|q| q.trim()).collect::<BTreeSet<_>>().len() == queries.len(),
        "duplicate research query");
    let submitted = queries.len();
    if budget.decompose { select::expand(&mut queries); }
    s.evidence_only = true;
    if s.limit == 0 { s.limit = 20; }
    let mut pool = BTreeMap::<String, Candidate>::new();
    let mut warnings = BTreeSet::new();
    for (i, q) in queries.iter().enumerate() {
        s.q.clone_from(q);
        let mut page = evidence_search(db, reader, &s)?;
        if let Some(messages) = page["warnings"].as_array() {
            warnings.extend(messages.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        let results = page["results"].as_array_mut().context("missing results")?;
        for (position, hit) in results.drain(..).enumerate() {
            let evidence = &hit["evidence"];
            if evidence["spans_cover_query"] != true { continue; }
            let mut digest = evidence["body_digest"].as_str().context("missing digest")?.to_owned();
            let spans = evidence["spans"].as_array().context("missing spans")?;
            if budget.optimize {
                // Only credit another query when the visible quotes match too.
                for span in spans {
                    digest.push_str(&format!("/{}-{}", span["start_byte"], span["end_byte"]));
                }
            }
            let rank = 1.0 / (21.0 + position as f64);
            if let Some(item) = pool.get_mut(&digest) {
                item.rank += rank;
                item.query_ids.push(i);
                continue;
            }
            let domain = host(hit["url"].as_str().context("missing URL")?)?;
            let text = spans.iter().filter_map(|span| span["text"].as_str())
                .collect::<Vec<_>>().join("\n[…]\n");
            if text.is_empty() { continue; }
            let words = terms(&text).take(64).collect();
            pool.insert(digest, Candidate {
                hit, domain, text, words, rank, span_query:i, query_ids:vec![i],
            });
        }
    }
    if budget.optimize {
        let request = select::Request {
            cap, count, submitted, queries, warnings, suggest_refresh: budget.suggest_refresh,
        };
        return select::pack(db, s, pool.into_values().collect(), request);
    }
    // Recheck membership after all retrieval and optional model calls.
    // Short read transaction ends before any budget calculations.
    {
        let tx = db.unchecked_transaction()?;
        let mut stmt = tx.prepare_cached("SELECT 1 FROM docs WHERE id=?")?;
        let mut stale = Vec::new();
        for (digest, item) in &pool {
            let id = item.hit["id"].as_i64().context("missing document id")?;
            let present = if reader.is_some() {
                let url = item.hit["url"].as_str().context("missing document URL")?;
                crate::draft_keys::url(&tx, url)?.is_some_and(|(current, _)| current == id)
            } else { stmt.exists([id])? };
            if !present { stale.push(digest.clone()); }
        }
        for key in stale { pool.remove(&key); }
    }
    let mut pending: Vec<_> = pool.into_values().collect();
    let mut used = BTreeSet::<String>::new();
    let mut covered = BTreeSet::<String>::new();
    let mut sources = Vec::new();
    let mut context = String::new();
    let mut tokens = 0;
    while !pending.is_empty() && sources.len() < count && tokens < cap {
        // Penalize redundant vocabulary, preserve independent sources.
        let mut best = None;
        let mut score = 0.0;
        for (i, item) in pending.iter().enumerate() {
            if used.contains(&item.domain) { continue; }
            let overlap = item.words.intersection(&covered).count() as f64
                / item.words.len().max(1) as f64;
            let adjusted = item.rank * (1.0 - 0.6 * overlap);
            if adjusted > score { score = adjusted; best = Some(i); }
        }
        let Some(i) = best else { break };
        let item = pending.swap_remove(i);
        let url = item.hit["url"].as_str().context("missing URL")?;
        let id = sources.len() + 1;
        let start = context.len();
        if start > 0 { context.push_str("\n\n"); }
        context.push_str(&format!("[{id}] {url}\n{}", item.text));
        // Count the exact final string including URLs, labels and boundaries.
        let size = crate::tokens::base_encode(&context).len();
        if size > cap {
            context.truncate(start);
            continue;
        }
        tokens = size;
        used.insert(item.domain);
        covered.extend(item.words);
        sources.push(json!({
            "citation":id,"url":url,"title":item.hit["title"],"timestamp":item.hit["timestamp"],
            "tier":item.hit["tier"],"evidence":item.hit["evidence"],"span_query":item.span_query,
            "query_ids":item.query_ids,"rrf":item.rank,
        }));
    }
    Ok(json!({"queries":queries,"context":context,"sources":sources,"tokens":tokens,
        "max_tokens":cap,"warnings":warnings}))
}

pub(super) fn post(
    db: &Connection, cache: &Cache, bypass: bool, path: &str, body: &[u8],
) -> Result<Value> {
    let input: Value = serde_json::from_slice(body)?;
    ensure!(input.is_object(), "expected a JSON object");
    if path == "/api/batch" { return batch(db, cache, bypass, input); }
    let mut s: Search = serde_json::from_value(input.clone())?;
    let reader = if matches!(path, "/api/context" | "/api/research" | "/api/verify")
        && crate::atlas16::exact::enabled() {
        Some(cache.atlas.as_ref().context("exact snapshot reader is unavailable")?)
    } else { None };
    match path {
        "/api/similar" => similar(db, input, s),
        "/api/context" | "/api/research" =>
            context_with_reader(db, input, s, path == "/api/research", reader),
        "/api/verify" => {
            ensure!(!s.q.trim().is_empty() && s.limit <= 20 && s.vector.is_none(),
                "verify needs q, limit <= 20 and no query vector");
            s.evidence_only = true;
            let matches = evidence_search(db, reader, &s)?;
            let comparison = if let Some(counter) = input.get("counter_query") {
                s.q = counter.as_str().context("expected comparison query")?.to_owned();
                ensure!(!s.q.trim().is_empty(), "empty comparison query");
                Some(evidence_search(db, reader, &s)?)
            } else { None };
            Ok(json!({"matches":matches,"comparison":comparison,"mode":"textual_evidence_only"}))
        }
        "/api/explain" => {
            s.evidence = true;
            s.limit = 1;
            let page = query::search(db, &s)?;
            let signals = if let Some(url) = page["results"][0]["url"].as_str() {
                let tx = db.unchecked_transaction()?;
                let ranking = crate::ranking::inspect(&tx, url)?;
                ensure!(ranking["id"] == page["results"][0]["id"], "document changed, retry");
                Some(ranking)
            } else { None };
            Ok(json!({"search":page,"ranking":signals}))
        }
        _ => Err(anyhow!("unknown endpoint")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Document, Store};

    #[test]
    fn context_counts_headers_and_never_cuts_quotes_to_fit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path(), None)?;
        store.put(Document {
            url: "https://example.org/search?q=solar&lang=en".into(),
            title: "Research notes".into(),
            text: "Café measurements of solar output. 光伏发电".into(),
            tier: "full".into(),
            ..Document::default()
        })?;
        let pack = |cap: usize| context(
            &store.db, json!({"max_tokens":cap}),
            Search { q:"solar".into(), lexical:true, ..Search::default() }, false,
        );
        let first = pack(1024)?;
        let text = first["context"].as_str().unwrap();
        assert!(text.contains("[1] https://example.org/") && text.contains("Café"));
        let n = crate::tokens::base_encode(text).len();
        assert_eq!(first["tokens"], n);
        assert_eq!(pack(n)?["context"], first["context"]);
        assert_eq!(pack(n - 1)?["sources"], json!([]));
        Ok(())
    }
}
