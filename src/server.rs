//! Search page and read-only JSON API. `GET /api` describes every endpoint.

use crate::{crawl::Shared, index::Mode, query::{self, Ask, Sort}, store::Reader};
use anyhow::{Context, Result};
use axum::{body::Bytes, extract::{RawQuery, State}, http::{header, HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::get, Json, Router};
use serde_json::{json, Value};
use std::{collections::HashMap, net::SocketAddr, sync::{Arc, Mutex}, time::{Duration, Instant}};

type Counts = Mutex<Option<(Instant, (i64, i64))>>;
type SitePages = Mutex<Option<(Instant, Arc<HashMap<String, i64>>)>>;
pub struct App { pub reader: Arc<Reader>, pub progress: Shared, pub counts: Counts, pub pages: SitePages, pub gate: tokio::sync::Semaphore }

fn fail(code: StatusCode, why: &str) -> Response { (code, Json(json!({"error": why}))).into_response() }
fn bad(why: impl AsRef<str>) -> Response { fail(StatusCode::BAD_REQUEST, why.as_ref()) }

/// Settings from a query string or a JSON object. A setting may repeat, and list
/// settings also take values separated by commas.
struct Params(Vec<(String, String)>);

impl Params {
    fn from_query(q: Option<String>) -> Self {
        Self(url::form_urlencoded::parse(q.unwrap_or_default().as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
    }
    fn from_json(body: &[u8]) -> Result<Self, String> {
        let v: Value = serde_json::from_slice(body).map_err(|e| format!("the body is not JSON: {e}"))?;
        let Value::Object(o) = v else { return Err("send a JSON object, such as {\"q\": \"heat stroke\"}".into()) };
        let one = |v: &Value| match v { Value::String(s) => Some(s.clone()), Value::Number(n) => Some(n.to_string()), Value::Bool(b) => Some(b.to_string()), _ => None };
        let mut out = Vec::new();
        for (k, v) in o {
            match &v {
                Value::Array(a) => out.extend(a.iter().filter_map(one).map(|x| (k.clone(), x))),
                Value::Null => {}
                _ => out.extend(one(&v).map(|x| (k.clone(), x))),
            }
        }
        Ok(Self(out))
    }
    fn last(&self, keys: &[&str]) -> Option<&str> { self.0.iter().rev().find(|(k, _)| keys.contains(&k.as_str())).map(|(_, v)| v.trim()).filter(|v| !v.is_empty()) }
    fn all<'a>(&'a self, keys: &'a [&str]) -> impl Iterator<Item = &'a str> + 'a {
        self.0.iter().filter(|(k, _)| keys.contains(&k.as_str())).flat_map(|(_, v)| v.split(',')).map(str::trim).filter(|v| !v.is_empty())
    }
    /// Every value of one setting, whole. Words and phrases may hold commas.
    fn each<'a>(&'a self, key: &'a str) -> impl Iterator<Item = String> + 'a {
        self.0.iter().filter(move |(k, _)| k == key).map(|(_, v)| v.trim().to_owned()).filter(|v| !v.is_empty())
    }
    fn number(&self, keys: &[&str]) -> Result<Option<usize>, String> {
        self.last(keys).map(|v| v.parse().map_err(|_| format!("{} must be a whole number", keys[0]))).transpose()
    }
}

/// One search request: the query box text and the filters beside it.
struct Request { q: String, ask: Ask, limit: usize, offset: usize, mode: Mode }

fn request(p: &Params) -> Result<Request, String> {
    let q = p.last(&["q", "query"]).unwrap_or("").to_owned();
    if q.is_empty() { return Err("add a search with ?q=".into()); }
    if q.chars().count() > 1_000 { return Err("the search is longer than 1,000 characters".into()); }
    let mut a = Ask::parse(&q)?;
    for s in p.all(&["site", "sites"]) { a.sites.push(query::site(s)?); }
    for s in p.all(&["exclude_site", "exclude_sites", "not_site"]) { a.not_sites.push(query::site(s)?); }
    a.langs.extend(p.all(&["lang", "langs"]).map(str::to_lowercase));
    a.categories.extend(p.all(&["category", "categories"]).map(str::to_lowercase));
    a.not.extend(p.each("exclude"));
    for w in p.each("require") { a.text = format!("{} {w}", a.text).trim().to_owned(); a.must.push(w); }
    for w in p.each("intitle") { a.text = format!("{} {w}", a.text).trim().to_owned(); a.in_title.push(w); }
    a.in_url.extend(p.each("inurl").map(|v| v.to_lowercase()));
    if let Some(v) = p.last(&["after", "since"]) { let d = query::date(v)?; a.after = Some(a.after.map_or(d.clone(), |x| x.max(d))); }
    if let Some(v) = p.last(&["before", "until"]) { let d = query::date(v)?; a.before = Some(a.before.map_or(d.clone(), |x| x.min(d))); }
    if let Some(t) = p.number(&["min_trust"])? {
        if t > 100 { return Err("min_trust is a number from 0 to 100".into()); }
        a.min_trust = a.min_trust.max(t as u64);
    }
    if let Some(s) = p.last(&["sort"]) { a.sort = Sort::parse(s)?; }
    let mode = match p.last(&["mode"]).unwrap_or("") {
        "" | "hybrid" => Mode::Hybrid, "keywords" => Mode::Keywords, "filter" => Mode::Filter, "vectors" => Mode::Vectors,
        _ => return Err("mode is hybrid, keywords, filter or vectors".into()),
    };
    let limit = p.number(&["limit"])?.unwrap_or(10).clamp(1, 50);
    let offset = match (p.number(&["offset"])?, p.number(&["page"])?) {
        (Some(o), _) => o,
        (None, Some(n)) => n.max(1).saturating_sub(1).saturating_mul(limit),
        _ => 0,
    }.min(500);
    if !a.searchable() && a.filtered() { return Err("add words to search for. Filters narrow a search but are not one".into()); }
    Ok(Request { q, ask: a, limit, offset, mode })
}

fn filters(a: &Ask) -> Value {
    json!({
        "sites": a.sites, "exclude_sites": a.not_sites, "langs": a.langs, "categories": a.categories,
        "after": a.after, "before": a.before, "min_trust": a.min_trust,
        "require": a.must, "exclude": a.not, "intitle": a.in_title, "inurl": a.in_url,
    })
}

async fn run_search(app: Arc<App>, p: Params) -> Response {
    let r = match request(&p) { Ok(r) => r, Err(e) => return bad(e) };
    let Ok(_permit) = app.gate.acquire().await else { return fail(StatusCode::SERVICE_UNAVAILABLE, "stopping") };
    let reader = app.reader.clone();
    let Request { q, ask, limit, offset, mode } = r;
    let echo = filters(&ask);
    match tokio::task::spawn_blocking(move || reader.search(&ask, limit, offset, mode, true)).await {
        Ok(Ok(mut found)) => {
            found.query = q;
            let mut v = serde_json::to_value(found).unwrap_or_default();
            v["filters"] = echo;
            Json(v).into_response()
        }
        Ok(Err(e)) => { eprintln!("Search failed: {e:#}"); fail(StatusCode::INTERNAL_SERVER_ERROR, "search failed") }
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "search failed"),
    }
}

async fn search(State(app): State<Arc<App>>, RawQuery(q): RawQuery) -> Response { run_search(app, Params::from_query(q)).await }

async fn search_json(State(app): State<Arc<App>>, body: Bytes) -> Response {
    match Params::from_json(&body) { Ok(p) => run_search(app, p).await, Err(e) => bad(e) }
}

async fn page(State(app): State<Arc<App>>, RawQuery(q): RawQuery) -> Response {
    let p = Params::from_query(q);
    let Some(url) = p.last(&["url"]).map(str::to_owned) else { return bad("add the address with ?url=") };
    let Ok(_permit) = app.gate.acquire().await else { return fail(StatusCode::SERVICE_UNAVAILABLE, "stopping") };
    let reader = app.reader.clone();
    match tokio::task::spawn_blocking(move || reader.page(&url)).await {
        Ok(Ok(Some(page))) => Json(page).into_response(),
        Ok(Ok(None)) => fail(StatusCode::NOT_FOUND, "that address is not stored"),
        Ok(Err(e)) => { eprintln!("Reading a page failed: {e:#}"); fail(StatusCode::INTERNAL_SERVER_ERROR, "reading the page failed") }
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "reading the page failed"),
    }
}

/// Pages per site take a full pass over the page table, so they are counted at most every ten minutes.
async fn site_pages(app: &Arc<App>) -> Option<Arc<HashMap<String, i64>>> {
    if let Some((at, n)) = &*app.pages.lock().unwrap() { if at.elapsed() < Duration::from_secs(600) { return Some(n.clone()); } }
    let _permit = app.gate.acquire().await.ok()?;
    let a = app.clone();
    let n = Arc::new(tokio::task::spawn_blocking(move || a.reader.site_pages()).await.ok()?.ok()?);
    *app.pages.lock().unwrap() = Some((Instant::now(), n.clone()));
    Some(n)
}

async fn sites(State(app): State<Arc<App>>, RawQuery(q): RawQuery) -> Response {
    let p = Params::from_query(q);
    let find = p.last(&["q"]).unwrap_or("").to_lowercase();
    let cats: Vec<String> = p.all(&["category", "categories"]).map(str::to_lowercase).collect();
    let (min, limit, offset) = match (p.number(&["min_trust"]), p.number(&["limit"]), p.number(&["offset"])) {
        (Ok(m), Ok(l), Ok(o)) => (m.unwrap_or(0) as u64, l.unwrap_or(100).clamp(1, 1_000), o.unwrap_or(0)),
        (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => return bad(e),
    };
    let pages = site_pages(&app).await.unwrap_or_default();
    let all: Vec<_> = app.reader.sources.sites.iter().filter(|s| {
        s.trust >= min && (find.is_empty() || s.name.contains(&find)) && (cats.is_empty() || s.categories.iter().any(|c| cats.contains(c)))
    }).collect();
    let list: Vec<Value> = all.iter().skip(offset).take(limit).map(|s| json!({
        "name": s.name, "trust": s.trust, "categories": s.categories, "method": s.method, "lang": s.lang,
        "schedule": match s.priority { 1 => "daily", 2 => "weekly", _ => "monthly" },
        "pages": pages.get(&s.name).copied().unwrap_or(0),
    })).collect();
    Json(json!({"total": all.len(), "offset": offset, "sites": list})).into_response()
}

async fn categories(State(app): State<Arc<App>>) -> Response {
    let mut n: HashMap<&str, usize> = HashMap::new();
    for s in &app.reader.sources.sites { for c in &s.categories { *n.entry(c).or_default() += 1; } }
    let mut list: Vec<_> = n.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    Json(json!({"categories": list.into_iter().map(|(name, sites)| json!({"name": name, "sites": sites})).collect::<Vec<_>>()})).into_response()
}

async fn stats(State(app): State<Arc<App>>) -> Response {
    let a = app.clone();
    let counts = tokio::task::spawn_blocking(move || -> Result<(i64, i64)> {
        let mut c = a.counts.lock().unwrap();
        if let Some((at, n)) = *c { if at.elapsed() < Duration::from_secs(10) { return Ok(n); } }
        let n = a.reader.counts()?;
        *c = Some((Instant::now(), n));
        Ok(n)
    }).await;
    let Ok(Ok((pages, queue))) = counts else { return fail(StatusCode::INTERNAL_SERVER_ERROR, "stats failed") };
    let crawl = app.progress.lock().unwrap().clone();
    Json(json!({"version": env!("CARGO_PKG_VERSION"), "pages": pages, "passages": app.reader.index.snapshot().passages(), "known_urls": queue, "crawl": crawl})).into_response()
}

async fn help() -> Json<Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "endpoints": {
            "GET /api/search": "Search. POST the same settings as a JSON object to send lists as arrays",
            "GET /api/page?url=": "The stored copy of one address, with every passage",
            "GET /api/sites": "The approved sites: q (part of the name), category, min_trust, limit (up to 1000), offset",
            "GET /api/categories": "Site categories, for the category filter",
            "GET /api/stats": "Pages, passages and crawl progress",
            "GET /health": "Answers {\"ok\": true} while SIFT runs",
        },
        "search": {
            "q": "The search, up to 1,000 characters. It may hold the operators below",
            "limit": "Results per request, 1 to 50, default 10",
            "offset": "Results to skip, up to 500. Or page, counted from 1",
            "site": "Only these sites, such as who.int or github.com/rust-lang. Subdomains count. Repeat or separate with commas",
            "exclude_site": "Leave these sites out",
            "lang": "Only these languages, such as en,ar,ckb",
            "category": "Only sites in these categories, from /api/categories",
            "min_trust": "Only sites with at least this trust, 0 to 100",
            "after": "Dated on or after this day: 2024-05-01, 2024-05, 2024, or 7d, 2w, 6m, 1y back from today",
            "before": "Dated before this day, in the same forms",
            "sort": "relevance (default), newest or oldest. Date sorting orders the 2,000 most relevant matches",
            "require": "A word or phrase every result must hold. Repeat for more",
            "exclude": "A word or phrase no result may hold. Repeat for more",
            "intitle": "A word that must be in the title",
            "inurl": "Text that must be in the address",
            "mode": "hybrid (default), keywords, vectors or filter, to compare ranking methods",
        },
        "operators": {
            "\"exact words\"": "Only passages with these words together, in this order",
            "-word or -\"some words\"": "Leave out pages with these words",
            "+word": "Only pages with this word",
            "site:who.int, -site:reddit.com": "Only, or never, these sites",
            "lang:ar": "Only this language", "category:news": "Only sites in this category", "trust:75": "Only sites with at least this trust",
            "after:2024-01-01, before:2025": "Date range. A page's date is its published date, or the day it was read",
            "intitle:word, inurl:text": "In the title, in the address", "sort:newest": "Newest first",
        },
        "dates": "Every result has published (as the page states it, often empty), fetched (the day it was read) and date (published if known, else fetched)",
    }))
}

/// Lets browsers add SIFT as a search engine.
async fn opensearch(headers: HeaderMap) -> Response {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).filter(|h| h.chars().all(|c| c.is_ascii_alphanumeric() || ".:-[]".contains(c)) && !h.is_empty()).unwrap_or("127.0.0.1:8787");
    let xml = format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/"><ShortName>SIFT</ShortName><Description>Search the pages SIFT has read</Description><InputEncoding>UTF-8</InputEncoding><Url type="text/html" method="get" template="http://{host}/?q={{searchTerms}}"/><Url type="application/json" method="get" template="http://{host}/api/search?q={{searchTerms}}"/></OpenSearchDescription>"#);
    ([(header::CONTENT_TYPE, "application/opensearchdescription+xml; charset=utf-8")], xml).into_response()
}

async fn home() -> impl IntoResponse {
    let csp = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CONTENT_SECURITY_POLICY, csp), (header::REFERRER_POLICY, "no-referrer")], include_str!("index.html"))
}

pub async fn serve(bind: SocketAddr, app: Arc<App>, stop: impl std::future::Future<Output = ()> + Send + 'static) -> Result<()> {
    let routes = Router::new().route("/", get(home)).route("/opensearch.xml", get(opensearch))
        .route("/api", get(help)).route("/api/search", get(search).post(search_json)).route("/api/page", get(page))
        .route("/api/sites", get(sites)).route("/api/categories", get(categories)).route("/api/stats", get(stats))
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .fallback(|| async { fail(StatusCode::NOT_FOUND, "unknown address") }).with_state(app);
    let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("cannot listen on {bind}"))?;
    println!("SIFT is ready at http://{bind}");
    if !bind.ip().is_loopback() { println!("Anyone who can reach this address can search it. Traffic is not encrypted."); }
    axum::serve(listener, routes).with_graceful_shutdown(stop).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settings_beside_the_query() {
        let p = Params::from_query(Some("q=heat+site%3Awho.int&site=cdc.gov,nhs.uk&exclude_site=reddit.com&lang=en&lang=ar&after=2024&min_trust=80&sort=newest&page=3&limit=20&exclude=myth&require=%22first+aid%22".into()));
        let r = request(&p).unwrap();
        assert_eq!((r.limit, r.offset), (20, 40));
        assert_eq!(r.ask.sites, ["who.int", "cdc.gov", "nhs.uk"]);
        assert_eq!((r.ask.not_sites.as_slice(), r.ask.langs.as_slice()), (&["reddit.com".to_owned()][..], &["en".to_owned(), "ar".to_owned()][..]));
        assert_eq!((r.ask.after.as_deref(), r.ask.min_trust, r.ask.sort), (Some("2024-01-01"), 80, Sort::Newest));
        assert_eq!((r.ask.text.as_str(), r.ask.not.as_slice()), ("heat \"first aid\"", &["myth".to_owned()][..]));
        let j = Params::from_json(br#"{"q": "heat", "site": ["who.int", "cdc.gov"], "limit": 5, "lang": null}"#).unwrap();
        let r = request(&j).unwrap();
        assert_eq!((r.ask.sites.len(), r.limit, r.offset), (2, 5, 0));
        // The old form keeps working.
        let r = request(&Params::from_query(Some("q=beans&limit=99&offset=900&lang=en&mode=keywords".into()))).unwrap();
        assert_eq!((r.limit, r.offset, r.mode, r.ask.langs.as_slice()), (50, 500, Mode::Keywords, &["en".to_owned()][..]));
        for bad in ["", "q=", "q=x&limit=ten", "q=x&mode=other", "q=x&site=nothing", "q=x&after=soon", "q=site%3Awho.int", "q=x&min_trust=101"] {
            assert!(request(&Params::from_query(Some(bad.into()))).is_err(), "{bad}");
        }
    }
}
