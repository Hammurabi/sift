//! Skim. A single SQLite writer commits the results of parallel public-web
//! fetches. A job remains pending until commit; a restart may repeat a GET.
//!
//! Live workers share a bounded completion queue. Each origin owns at
//! most one job until its response is handed back to the SQLite writer.
//!
//! New URLs receive a bounded priority head start of 0–30 minutes on the
//! existing due-time index. Older work eventually outranks any new discovery.
//! This never advances a retry, an existing recrawl deadline or an origin gate.
//! In continuous mode, a bounded family model adjusts new priorities using
//! observed useful pages and body changes per decoded response cost.
//! A parent contributes at most four low-priority trap candidates per fetch.
//! Revisit scheduling blends per-page exponential backoff with an online
//! family change-rate estimate after four observed intervals. The multiplier
//! stays in [1/4, 8]. With the default, that is 42 hours to 56 days.
//! A new base affects future schedules on completion, not pending deadlines.
//!
//! PageRank receives followed hyperlinks from indexable documents, including
//! those at maximum depth. Discovery also considers navigation hints, feeds
//! and sitemaps. Those sources do not confer a ranking vote.
#[path = "robots.rs"]
mod robots;
#[path = "feed.rs"]
mod feed;
#[path = "structured.rs"]
mod structured;
#[path = "render.rs"]
mod render;
#[path = "predict.rs"]
mod predict;
#[path = "demand.rs"]
mod demand;
pub use demand::configure_demand;
pub(crate) use demand::record_miss;

use crate::store::{canonical_url, now, Document, Outcome, Store};
use anyhow::{bail, ensure, Context, Result};
use reqwest::{blocking::{Client, Response}, header, redirect::Policy};
use rusqlite::{params, Connection, OptionalExtension};
use scraper::{ElementRef, Html, Selector};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Read,
    net::{IpAddr, ToSocketAddrs},
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::{Host, Position, Url};

const MAX_URL: usize = 2048;
const MAX_HTML: u64 = 2 * 1024 * 1024;
const MAX_XML: u64 = 8 * 1024 * 1024;
const MAX_LINKS: usize = 512;
const MAX_XML_LINKS: usize = 10_000;

#[derive(clap::Args, Clone, Debug)]
pub struct Crawl {
    /// Public HTTP(S) seeds. With no seeds, resume the stored frontier.
    pub urls: Vec<String>,
    /// URL jobs this invocation, including redirects and errors. Robots are extra.
    #[arg(long, default_value_t = 100)]
    pub limit: usize,
    /// Up to 256 distinct origins per batch.
    #[arg(long, default_value_t = 8)]
    pub workers: usize,
    /// Minimum gap between request starts per origin, 1000 to 30000 ms.
    #[arg(long, default_value_t = 2000)]
    pub delay_ms: u64,
    /// Put the crawler product token first, then version and contact details.
    #[arg(long, default_value = "SkimBot/0.1")]
    pub user_agent: String,
    /// Total retained URL records, including recrawl schedules.
    #[arg(long, default_value_t = 100_000)]
    pub max_queue: usize,
    /// Base for adaptive refresh (1/4 to 8 times this value, default 7 days).
    #[arg(long, default_value_t = 168)]
    pub refresh_hours: u32,
    /// Opt in to faster feed and new article revisits. 0 disables, otherwise 5..=1440.
    #[arg(long, default_value_t = 0)]
    pub news_refresh_minutes: u32,
    #[arg(long, default_value_t = 6)]
    pub max_depth: u16,
    /// Opt in to bounded rendering through an isolated local Unix socket.
    #[arg(long)]
    pub render_socket: Option<std::path::PathBuf>,
    /// Concurrent browser contexts (1 or 2). Ignored without --render-socket.
    #[arg(long, default_value_t = 1)]
    pub render_workers: usize,
}

pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS skim_queue(
            url TEXT PRIMARY KEY, origin TEXT NOT NULL, depth INTEGER NOT NULL,
            hops INTEGER NOT NULL, due INTEGER NOT NULL, failures INTEGER NOT NULL DEFAULT 0,
            etag TEXT, modified TEXT, refresh_step INTEGER NOT NULL DEFAULT 0,
            last_good INTEGER NOT NULL DEFAULT 0, feed_stamp BLOB, published INTEGER);
         CREATE INDEX IF NOT EXISTS skim_due ON skim_queue(due,depth);
         CREATE TABLE IF NOT EXISTS skim_publication(
            id INTEGER PRIMARY KEY REFERENCES docs(id) ON DELETE CASCADE, published INTEGER NOT NULL);
         CREATE INDEX IF NOT EXISTS skim_published ON skim_publication(published);
         CREATE TABLE IF NOT EXISTS cci_cursor(
            shard INTEGER PRIMARY KEY, consumed INTEGER NOT NULL, accepted INTEGER NOT NULL,
            complete INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS cci_waiting(
            shard INTEGER NOT NULL REFERENCES cci_cursor(shard) ON DELETE CASCADE,
            offset INTEGER NOT NULL, url TEXT NOT NULL, PRIMARY KEY(shard,offset)) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS skim_gate(k TEXT PRIMARY KEY, until_ms INTEGER NOT NULL)
         WITHOUT ROWID;",
    )?;
    // Preserve queued URLs, validators and deadlines in stores created before
    // adaptive refresh. Store::open already encloses setup in a transaction.
    let adaptive: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('skim_queue') WHERE name='refresh_step')",
        [], |r| r.get(0),
    )?;
    if !adaptive {
        db.execute("ALTER TABLE skim_queue ADD COLUMN refresh_step INTEGER NOT NULL DEFAULT 0", [])?;
    }
    for (column, migration) in [
        ("last_good", "ALTER TABLE skim_queue ADD COLUMN last_good INTEGER NOT NULL DEFAULT 0"),
        ("feed_stamp", "ALTER TABLE skim_queue ADD COLUMN feed_stamp BLOB"),
        ("published", "ALTER TABLE skim_queue ADD COLUMN published INTEGER"),
    ] {
        if !db.prepare("SELECT 1 FROM pragma_table_info('skim_queue') WHERE name=?")?
            .exists([column])? {
            db.execute(migration, [])?;
        }
    }
    Ok(())
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !matches!((a,b,c),
                (0 | 10 | 127 | 224..=255, _, _) |
                (100, 64..=127, _) | (169,254,_) | (172,16..=31,_) |
                (192,0,0 | 2) | (192,88,99) | (192,168,_) |
                (198,18 | 19,_) | (198,51,100) | (203,0,113))
                && v.octets() != [168,63,129,16] // Azure platform virtual address
        }
        IpAddr::V6(v) => {
            let [a,b, ..] = v.segments();
            // Only native global unicast. Reject mapped, translation, transition,
            // special-purpose and documentation prefixes, including 6to4.
            (0x2000..=0x3fff).contains(&a)
                && !matches!((a,b),
                    (0x2001,0..=0x1ff | 0xdb8) | (0x2002,_) | (0x3fff,0..=0xfff))
        }
    }
}

/// Validate syntax and literal addresses. This is not a DNS check. Network
/// requests also resolve, verify and pin the address in Network::get.
pub(crate) fn checked(mut u: Url) -> Result<Url> {
    u.set_fragment(None);
    ensure!(u.as_str().len() <= MAX_URL, "URL too long");
    ensure!(matches!(u.scheme(), "https" | "http") && u.port().is_none(),
        "only public HTTP(S) with default ports is allowed");
    ensure!(u.username().is_empty() && u.password().is_none(), "userinfo forbidden");
    match u.host().context("missing host")? {
        Host::Ipv4(v) => ensure!(public_ip(v.into()), "non-public address"),
        Host::Ipv6(v) => ensure!(public_ip(v.into()), "non-public address"),
        Host::Domain(h) => {
            ensure!(h.len() <= 253 && h.contains('.') && h.split('.').all(|label|
                !label.is_empty() && label.len() <= 63 &&
                !label.starts_with('-') && !label.ends_with('-') &&
                label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
                "invalid public hostname");
            ensure!(![".localhost",".local",".internal",".lan",".onion",".home.arpa",".invalid",".test"]
                .iter().any(|s| h.ends_with(*s)), "non-public name");
        }
    }
    Ok(u)
}

fn millis() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

#[derive(Default)]
struct Gates {
    deadlines: HashMap<String, i64>,
    changed: HashSet<String>,
    cleanup: i64,
}

impl Gates {
    fn defer(&mut self, key: &str, until: i64) {
        if self.deadlines.get(key).is_none_or(|&v| until > v) {
            self.deadlines.insert(key.to_owned(), until);
            self.changed.insert(key.to_owned());
        }
    }
}

// A gate collision is neither a network failure nor a retry. Live jobs
// remain in the due index while the worker switches to another origin.
#[derive(Debug)]
struct GateBusy;
impl std::fmt::Display for GateBusy {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.write_str("waiting for origin or IP gate")
    }
}
impl std::error::Error for GateBusy {}

#[derive(Default)]
struct Network {
    live: AtomicBool,
    render: render::State,
    gates: Mutex<Gates>,
    stopping: AtomicBool,
    robots: Mutex<HashMap<String, (i64, Arc<robots::Rules>)>>,
    clients: Mutex<HashMap<(String, std::net::SocketAddr), Client>>,
}

impl Network {
    fn reserve(&self, origin: &str, peer: &str, delay: u64, deadline: Option<Instant>,
               can_yield: bool) -> Result<()> {
        loop {
            ensure!(!self.stopping.load(Ordering::Relaxed), "stopping crawler");
            if let Some(end) = deadline { ensure!(Instant::now() < end, "render deadline"); }
            let wait = {
                let mut map = self.gates.lock().unwrap();
                let t = millis();
                let next = map.deadlines.get(origin).copied().unwrap_or(0)
                    .max(map.deadlines.get(peer).copied().unwrap_or(0));
                if next <= t {
                    map.defer(origin, t.saturating_add(delay.min(i64::MAX as u64) as i64));
                    map.defer(peer, t + 1000);
                    return Ok(());
                }
                if can_yield && self.live.load(Ordering::Relaxed) {
                    // Pin this origin's gate to the resolved peer's deadline.
                    // A later dispatch must still perform all normal DNS checks.
                    map.defer(origin,next);
                    return Err(GateBusy.into());
                }
                next - t
            };
            ensure!(wait <= 30_000, "host deferred");
            if let Some(end) = deadline {
                ensure!(Duration::from_millis(wait as u64) < end.saturating_duration_since(Instant::now()),
                    "resource deferred beyond render deadline");
            }
            thread::sleep(Duration::from_millis(wait.min(250) as u64));
        }
    }

    fn defer(&self, key: &str, until: i64) {
        self.gates.lock().unwrap().defer(key, until);
    }

    fn get(&self, u: &Url, cfg: &Crawl, delay: u64, job: Option<&Job>) -> Result<Response> {
        self.request(u, cfg, delay, job, None)
    }

    fn request(&self, u: &Url, cfg: &Crawl, delay: u64, job: Option<&Job>,
               deadline: Option<Instant>) -> Result<Response> {
        // Never use system HTTP proxies or automatic redirects. The same
        // validated address is used for the socket, retaining Host and SNI.
        let u = checked(u.clone())?;
        let host = u.host_str().context("missing host")?;
        let port = u.port_or_known_default().context("missing port")?;
        let addr = match u.host().context("missing host")? {
            Host::Domain(h) => {
                let addrs: Vec<_> = (format!("{h}."), port).to_socket_addrs()?.collect();
                ensure!(addrs.iter().all(|a| public_ip(a.ip())), "non-public DNS result");
                addrs.into_iter().min_by_key(|a| a.is_ipv6()).context("no address")?
            }
            Host::Ipv4(v) => (v, port).into(),
            Host::Ipv6(v) => (v, port).into(),
        };
        // Reuse a connection only if its DNS pin is still current.
        let key = (host.to_owned(), addr);
        let previous = self.clients.lock().unwrap().get(&key).cloned();
        let client = if let Some(client) = previous { client } else {
            let client = Client::builder()
                .no_proxy().redirect(Policy::none()).referer(false)
                .user_agent(cfg.user_agent.as_str()).resolve(host, addr)
                .timeout(Duration::from_secs(18)).connect_timeout(Duration::from_secs(6))
                .build()?;
            let mut pool = self.clients.lock().unwrap();
            // Every blocking client owns a runtime thread. Bound idle reuse
            // even when the user allocates hundreds of crawl workers.
            if pool.len() >= (cfg.workers * 2).clamp(4, 96) {
                if let Some(old) = pool.keys().next().cloned() { pool.remove(&old); }
            }
            pool.insert(key, client.clone());
            client
        };
        let accept = if deadline.is_some() {
            "application/javascript, text/javascript, application/json"
        } else {
            "text/html, application/xhtml+xml, text/plain, application/xml, text/xml, application/rss+xml, application/atom+xml"
        };
        let mut req = client.get(u.clone()).header(header::ACCEPT, accept);
        if let Some(j) = job {
            if let Some(val) = &j.etag {
                req = req.header(header::IF_NONE_MATCH, val.as_str());
            } else if let Some(val) = &j.modified {
                req = req.header(header::IF_MODIFIED_SINCE, val.as_str());
            }
        }
        let origin = u.origin().ascii_serialization();
        let ip = addr.ip().to_string();
        self.reserve(&origin, &ip, delay.max(cfg.delay_ms), deadline, job.is_some())?;
        if let Some(end) = deadline {
            let left = end.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "render deadline");
            req = req.timeout(left.min(Duration::from_secs(5)));
        }
        let res = req.send()?;
        ensure!(res.remote_addr() == Some(addr), "unexpected peer");
        if matches!(res.status().as_u16(), 429 | 503) {
            let wait = retry_seconds(value(&res, "retry-after")).max(60);
            self.defer(&origin, millis().saturating_add(wait.saturating_mul(1000)));
            bail!("server requested backoff");
        }
        Ok(res)
    }
}

fn retry_seconds(raw: &str) -> i64 {
    raw.trim().parse::<i64>().ok()
        .or_else(|| chrono::DateTime::parse_from_rfc2822(raw).ok().map(|v| v.timestamp() - now()))
        .unwrap_or(60).max(0)
}

fn value<'a>(res: &'a Response, key: &str) -> &'a str {
    res.headers().get(key).and_then(|s| s.to_str().ok()).unwrap_or("")
}

fn bounded(r: impl Read, max: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    r.take(max + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= max, "decoded body too large");
    Ok(data)
}

fn redirect(base: &Url, res: &Response) -> Result<Url> {
    let target = value(res, "location").trim();
    ensure!(!target.is_empty(), "empty redirect");
    checked(base.join(target)?)
}

fn bot_name(cfg: &Crawl) -> &str {
    cfg.user_agent.split(['/', ' ']).next().unwrap_or("")
}

#[derive(Clone, Copy, Default)]
struct Restrictions {
    exclude: bool,
    nofollow: bool,
}

impl Restrictions {
    fn apply(&mut self, raw: &str) {
        // This index generates snippets for every result. If a publisher
        // prohibits snippets, conservatively omit the result altogether.
        let raw = raw.to_ascii_lowercase();
        let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
        self.exclude |= compact.contains("max-snippet:") && !compact.contains("max-snippet:-1");
        for part in raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == ':') {
            self.exclude |= matches!(part, "noindex" | "none" | "nosnippet" | "unavailable_after");
            self.nofollow |= matches!(part, "nofollow" | "none");
        }
    }
}

#[derive(Default)]
struct Page {
    rules: Restrictions,
    response_bytes: usize,
    structured: bool,
    candidate: bool,
    render: Option<Box<render::Input>>,
    status: render::Status,
    predicted_skip: bool,
    similar: bool,
    shared_template: bool,
    feed_stamp: Option<Vec<u8>>,
    feed_unchanged: bool,
    published: Option<i64>,
    link_dates: HashMap<String,i64>,
    doc: Option<Document>,
    // Includes metadata-only discovery hints, never passed to PageRank as-is.
    links: Vec<String>,
}

fn metadata(text: &str, limit: usize) -> String {
    let mut value = String::new();
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() || c.is_control() {
            space = !value.is_empty();
            continue;
        }
        if value.len() + (space as usize) + c.len_utf8() > limit { break; }
        if space { value.push(' '); }
        space = false;
        value.push(c);
    }
    value
}

fn excluded_element(el: ElementRef<'_>) -> bool {
    matches!(el.value().name(), "script" | "style" | "template" | "svg"
        | "noscript" | "iframe" | "canvas")
        || el.value().attr("hidden").is_some()
        || el.value().attr("inert").is_some()
        || el.value().attr("data-nosnippet").is_some()
        || el.value().attr("aria-hidden") == Some("true")
}

// A UTF-8 scalar occupies at most four bytes. Most article bodies are
// large enough to skip counting characters entirely.
fn thin(s: &str) -> bool {
    const MIN_TEXT: usize = 240;
    s.len() < MIN_TEXT || (s.len() <= (MIN_TEXT - 1) * 4 && s.chars().nth(MIN_TEXT - 1).is_none())
}

impl Page {
    fn loading_shell(&self) -> bool {
        if self.structured { return false; }
        let Some(doc) = &self.doc else { return true };
        let body = doc.text.trim().trim_end_matches(['.', '…', '!', ' ']);
        body.is_empty() || ["loading", "please wait", "loading content", "please enable javascript",
            "you need to enable javascript to run this app", "جار التحميل", "جاري التحميل"]
            .iter().any(|s| body.eq_ignore_ascii_case(s))
    }

    fn keep_previous(&self, exists: bool) -> bool {
        if !self.candidate || self.rules.exclude || self.rules.nofollow { return false; }
        // A short article can be complete even when the site has a script.
        // Only suppress known placeholders or an actual interrupted refresh.
        self.loading_shell() || (exists && matches!(self.status,
            render::Status::Busy | render::Status::Failed))
    }
}

fn html_page(base: &Url, text: &str, token: &str, rules: Restrictions) -> Result<Page> {
    extract_html(base, text, token, rules, true)
}

fn extract_html(base: &Url, text: &str, token: &str, mut rules: Restrictions, initial: bool) -> Result<Page> {
    // scraper is a DOM parser, so bound both decoded bytes and markup density.
    ensure!(text.bytes().filter(|b| *b == b'<').count() <= 45_000, "excess markup");
    let html = Html::parse_document(text);
    let select = |s: &str| Selector::parse(s).expect("static selector");
    let mut description = String::new();
    let mut alt_title = String::new();
    let mut alt_description = String::new();
    let mut published = None;
    for el in html.select(&select("meta[content]")) {
        let name = el.value().attr("name").unwrap_or("").trim();
        let property = el.value().attr("property").unwrap_or("").trim();
        let value = el.value().attr("content").unwrap_or("");
        if name.eq_ignore_ascii_case("robots") || name.eq_ignore_ascii_case(token) {
            rules.apply(value);
        } else if published.is_none() && (property.eq_ignore_ascii_case("article:published_time")
            || property.eq_ignore_ascii_case("og:published_time")
            || name.eq_ignore_ascii_case("datePublished")
            || el.value().attr("itemprop").is_some_and(|v| v.eq_ignore_ascii_case("datePublished"))) {
            published = feed::published(value);
        } else if name.eq_ignore_ascii_case("description") && description.is_empty() {
            description = metadata(value, 1024);
        } else if property.eq_ignore_ascii_case("og:title") && alt_title.is_empty() {
            alt_title = metadata(value, 512);
        } else if property.eq_ignore_ascii_case("og:description") && alt_description.is_empty() {
            alt_description = metadata(value, 1024);
        }
    }
    if description.is_empty() { description = alt_description; }
    if published.is_none() && text.contains("datePublished") {
        published = html.select(&select("time[itemprop=datePublished][datetime]"))
            .find_map(|el| feed::published(el.value().attr("datetime")?))
            .or_else(|| structured::published(&html));
    }
    let mut page = Page { rules, published, ..Page::default() };
    let mut outgoing = Vec::new();
    if !rules.nofollow {
        let root = match html.select(&select("base[href]")).next() {
            Some(el) => base.join(el.value().attr("href").unwrap_or("")).ok()
                .and_then(|u| checked(u).ok()),
            None => Some(base.clone()),
        };
        let mut seen = HashSet::new();
        // Process anchors first. A canonical hint for the same destination
        // must neither mint a vote nor mask an actual followed hyperlink.
        let anchors = select("a[href],area[href]");
        let hints = select("link[rel][href]");
        for el in html.select(&anchors).chain(html.select(&hints)) {
            let hint = el.value().name() == "link";
            let rel = el.value().attr("rel").unwrap_or("").to_ascii_lowercase();
            if rel.split(|c: char| c.is_whitespace() || c == ',')
                .any(|v| matches!(v, "nofollow" | "noindex" | "sponsored" | "ugc")) {
                continue;
            }
            if hint && !rel.split_whitespace()
                .any(|v| matches!(v, "next" | "prev" | "alternate" | "canonical")) {
                continue;
            }
            if excluded_element(el) || el.ancestors().enumerate().any(|(depth, a)|
                depth > 80 || ElementRef::wrap(a).is_some_and(excluded_element))
            { continue; }
            let href = el.value().attr("href").unwrap_or("").trim();
            if href.is_empty() || href.starts_with('#') || href.len() > MAX_URL { continue; }
            let parsed = match &root {
                Some(root) => root.join(href),
                None => Url::parse(href),
            };
            if let Some(u) = parsed.ok().and_then(|u| checked(u).ok()) {
                // A canonical is a hint, never an identity assertion. Reject foreign
                // canonicals without suppressing independent followed hyperlinks.
                if hint && rel.split_whitespace().any(|v| v == "canonical")
                    && u.origin() != base.origin() { continue; }
                if u != *base && seen.insert(u.clone()) {
                    if !hint && !rules.exclude { outgoing.push(u.to_string()); }
                    page.links.push(u.into());
                }
            }
            if page.links.len() >= MAX_LINKS { break; }
        }
    }
    if rules.exclude { return Ok(page); }

    let mut title = html.select(&select("head title")).next()
        .map(|el| metadata(&el.text().collect::<String>(), 512))
        .filter(|s| !s.is_empty())
        .or_else(|| (!alt_title.is_empty()).then_some(alt_title))
        .or_else(|| html.select(&select("h1")).find(|el| !excluded_element(*el))
            .map(|el| metadata(&el.text().collect::<String>(), 512)).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| base.to_string());
    let lang = html.root_element().value().attr("lang").unwrap_or("")
        .split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
    let root = html.select(&select("main")).next()
        .or_else(|| html.select(&select("body")).next()).unwrap_or_else(|| html.root_element());
    let mut body = String::new();
    'node: for n in root.descendants() {
        let Some(raw) = n.value().as_text() else { continue };
        for (depth, a) in n.ancestors().enumerate() {
            if depth > 80 { continue 'node; }
            if let Some(el) = ElementRef::wrap(a) {
                if matches!(el.value().name(), "nav" | "footer" | "head")
                    || excluded_element(el)
                { continue 'node; }
            }
        }
        for word in raw.split_whitespace() {
            if !body.is_empty() { body.push(' '); }
            body.push_str(word);
        }
    }
    // No extra full-DOM walk or JSON parsing for a populated document.
    // Count scalars, not bytes, so a short Arabic or CJK shell qualifies too.
    if initial && thin(&body) && text.contains('<') {
        if let Some(data) = structured::extract(&html) {
            if data.text.chars().take(240).count() > body.chars().count() {
                if !data.title.is_empty() { title = data.title; }
                if description.is_empty() { description = data.description; }
                body = data.text;
                page.structured = true;
            }
        }
        page.candidate = thin(&body) && structured::needs_js(&html);
    }
    if !body.is_empty() {
        page.doc = Some(Document { url: base.to_string(), title, text: body, description, lang,
            links: outgoing, timestamp: now(), ..Default::default() });
    }
    Ok(page)
}

// The stamp describes a successfully parsed, fully submitted site map or
// feed. Always re-fetch and respect header policies, but avoid parsing an
// identical XML response up to three times before forcing fresh discovery.
// Incomplete schedules must not publish a stamp.
#[cfg(test)]
fn feed_page(body: &[u8], u: &Url, previous: Option<&[u8]>) -> Result<Page> {
    feed_window(body, u, previous, MAX_LINKS)
}

// Normal stamps contain a body digest and recheck count. A 21-byte stamp
// stores a continuation on this exact XML body, never a reusable validator.
fn feed_window(body: &[u8], u: &Url, previous: Option<&[u8]>, limit:usize) -> Result<Page> {
    let hash = blake3::hash(body);
    let digest = &hash.as_bytes()[..16];
    let skips = previous.filter(|p| p.len() == 17 && &p[..16] == digest && p[16] < 3)
        .map_or(0, |p| p[16] + 1);
    let mut stamp = digest.to_vec();
    stamp.push(skips);
    let offset = previous.filter(|p| p.len()==21 && &p[..16]==digest)
        .map_or(0, |p| u32::from_le_bytes(p[17..].try_into().unwrap()));
    let window = if skips > 0 { feed::Window::default() }
        else { feed::window(std::str::from_utf8(body)?, u, offset, limit)? };
    if let Some(next) = window.next { stamp.extend_from_slice(&next.to_le_bytes()); }
    Ok(Page { links: window.links, link_dates: window.dates,
        feed_stamp: Some(stamp), feed_unchanged: skips > 0,
        response_bytes: body.len(), ..Page::default() })
}

fn parse_body(u: &Url, res: Response, cfg: &Crawl, rules: Restrictions, policy: Arc<robots::Rules>,
              previous_feed: Option<&[u8]>) -> Result<Page> {
    let mime = value(&res, "content-type").split(';').next().unwrap_or("")
        .trim().to_ascii_lowercase();
    let gzip = matches!(mime.as_str(), "application/gzip" | "application/x-gzip" | "application/octet-stream")
        && u.path().to_ascii_lowercase().ends_with(".xml.gz");
    let xml = gzip || matches!(mime.as_str(), "text/xml" | "application/xml"
        | "application/atom+xml" | "application/rss+xml");
    if xml {
        if rules.nofollow { return Ok(Page::default()); }
        let mut body = bounded(res, MAX_XML)?;
        if body.starts_with(&[0x1f, 0x8b]) {
            body = bounded(flate2::read::MultiGzDecoder::new(body.as_slice()), MAX_XML)?;
        }
        return feed_window(&body, u, previous_feed, cfg.max_queue.saturating_sub(1).clamp(1, MAX_LINKS));
    }
    if !matches!(mime.as_str(), "text/html" | "application/xhtml+xml" | "text/plain") {
        return Ok(Page::default());
    }
    let csp = if cfg.render_socket.is_some() && mime == "text/html" && !rules.exclude
        && !res.headers().contains_key("content-disposition") {
        res.headers().get_all("content-security-policy").iter()
            .map(|h| h.to_str().ok().map(str::to_owned)).collect::<Option<Vec<_>>>()
    } else { None };
    let body = bounded(res, MAX_HTML)?;
    let text = String::from_utf8_lossy(&body);
    ensure!(text.len() as u64 <= MAX_HTML, "converted body too large");
    if mime == "text/plain" {
        return Ok(Page { response_bytes: body.len(), doc: (!rules.exclude && !text.trim().is_empty()).then(|| Document {
            url: u.to_string(), title: u.to_string(), text: text.into_owned(),
            timestamp: now(), ..Default::default()
        }), ..Page::default() });
    }
    let mut page = html_page(u, &text, bot_name(cfg), rules)?;
    page.response_bytes = body.len();
    if page.candidate && body.len() <= render::MAX_DOM {
        if let (Some(csp), std::borrow::Cow::Borrowed(html)) = (csp, text) {
            page.render = Some(Box::new(render::Input { html: html.to_owned(), csp, policy }));
        }
    }
    ensure!(page.doc.as_ref().map_or(0, |d| d.text.len()) as u64 <= MAX_HTML,
        "extracted text too large");
    Ok(page)
}

impl Network {
    fn policy(&self, url: &Url, cfg: &Crawl) -> Result<Arc<robots::Rules>> {
        let origin = url.origin().ascii_serialization();
        if let Some((expiry, rules)) = self.robots.lock().unwrap().get(&origin) {
            if *expiry > now() { return Ok(Arc::clone(rules)); }
        }
        let mut u = url.join("/robots.txt")?;
        for _ in 0..=5 {
            let res = self.get(&u, cfg, 0, None)?;
            let policy = match res.status().as_u16() {
                301 | 302 | 303 | 307 | 308 => {
                    u = redirect(&u, &res)?;
                    continue;
                }
                404 | 410 | 204 => robots::Rules::default(),
                200 => {
                    let raw = bounded(res, 512 * 1024)?;
                    let text = std::str::from_utf8(&raw)?.trim_start_matches('\u{feff}');
                    ensure!(!text.trim_start().starts_with('<'), "invalid robots response");
                    robots::Rules::parse(text, bot_name(cfg))
                }
                _ => bail!("robots unavailable"),
            };
            self.defer(&origin, millis().saturating_add(policy.delay_ms.min(i64::MAX as u64) as i64));
            let rules = Arc::new(policy);
            let mut cache = self.robots.lock().unwrap();
            if cache.len() >= 256 {
                cache.retain(|_, (expiry, _)| *expiry > now());
                if cache.len() >= 256 {
                    if let Some(old) = cache.keys().next().cloned() { cache.remove(&old); }
                }
            }
            cache.insert(origin, (now() + 3600, Arc::clone(&rules)));
            return Ok(rules);
        }
        bail!("too many robots redirects")
    }
}

#[derive(Debug)]
struct Job {
    origin: String,
    url: String,
    depth: u16,
    hops: u8,
    failures: u8,
    etag: Option<String>,
    modified: Option<String>,
    digest: Option<Vec<u8>>,
    refresh_step: i64,
    last_good: i64,
    feed_stamp: Option<Vec<u8>>,
    published: Option<i64>,
}

enum Change {
    Same,
    Revalidate,
    Remove,
    Redirect(String),
    Page(Page, Option<String>, Option<String>),
}

fn validator(res: &Response, key: &str) -> Option<String> {
    let v = value(res, key);
    (!v.is_empty() && v.len() <= 512 && v.is_ascii()).then(|| v.to_owned())
}

fn fetch(net: &Network, j: &Job, cfg: &Crawl) -> Result<(Change, Vec<String>)> {
    let u = checked(Url::parse(&j.url)?)?;
    let policy = match net.policy(&u, cfg) {
        Ok(r) => r,
        Err(err) => {
            net.defer(&u.origin().ascii_serialization(), millis() + 60_000);
            return Err(err);
        }
    };
    let maps = policy.sitemaps.iter()
        .filter_map(|s| checked(Url::parse(s).ok()?).ok())
        .filter(|s| s.host_str() == u.host_str())
        .map(|s| s.to_string()).collect();
    if !policy.allows(&u[Position::BeforePath..]) {
        return Ok((Change::Remove, maps));
    }
    let res = net.get(&u, cfg, policy.delay_ms, Some(j))?;
    let mut rules = Restrictions::default();
    for tag in res.headers().get_all("x-robots-tag").iter() {
        rules.apply(tag.to_str().unwrap_or("none"));
    }
    let outcome = match res.status().as_u16() {
        304 if rules.exclude => Change::Remove,
        // Validators describe the representation, not its current link policy.
        // Remove old votes and request a full representation on the next job.
        304 if rules.nofollow && (j.etag.is_some() || j.modified.is_some()) => Change::Revalidate,
        304 if j.etag.is_some() || j.modified.is_some() => Change::Same,
        301 | 302 | 303 | 307 | 308 if j.hops < 5 =>
            Change::Redirect(redirect(&u, &res)?.to_string()),
        200 if rules.exclude && rules.nofollow => Change::Remove,
        200 => {
            let (tag, modified) = if rules.nofollow {
                // Avoid a cycle of 304, purge, then full GET on every refresh.
                (None, None)
            } else {
                (validator(&res, "etag"), validator(&res, "last-modified"))
            };
            // An explicit header exclusion supersedes an extraction error.
            let exclude = rules.exclude;
            let page = match parse_body(&u, res, cfg, rules, policy, j.feed_stamp.as_deref()) {
                Err(_) if exclude => return Ok((Change::Remove, maps)),
                result => result?,
            };
            // HTML validators cannot validate independently changing JS or JSON.
            if page.candidate { Change::Page(page, None, None) }
            else { Change::Page(page, tag, modified) }
        }
        204 | 301 | 302 | 303 | 307 | 308 | 400 | 401 | 403 | 404 | 410 | 451 => Change::Remove,
        status => bail!("unexpected HTTP {status}"),
    };
    Ok((outcome, maps))
}

// Routing signals only, never a claim about the authority of a document.
// Keep the original query intact because parameter order can affect content.
fn priority(u: &Url) -> i64 {
    let path = u.path().to_ascii_lowercase();
    let mut points: i64 = 25;
    if u.query().is_none() { points += 10; }
    if path.ends_with(".html") || path.ends_with(".htm")
        || path.split('/').any(|p| matches!(p, "docs" | "articles" | "paper" | "news" | "wiki" | "guides"))
    { points += 15; }
    if path.ends_with(".xml") || path.ends_with(".xml.gz") { points += 20; }
    if path.split('/').any(|p| matches!(p, "calendar" | "search" | "login" | "cart" | "logout"))
        || matches!(path.rsplit('.').next(), Some("jpg" | "png" | "zip" | "mp4" | "css" | "js" | "webp" | "gif"))
    { points -= 40; }
    let mut last = "";
    let mut repeats = 0;
    for part in path.split('/').filter(|v| !v.is_empty()) {
        repeats = if part == last { repeats + 1 } else { 0 };
        if repeats >= 2 { points -= 40; break; }
        last = part;
    }
    // Infinite paths may alternate two components, defeating a run counter.
    // Only lower rank. Never normalize a signed path or reorder query pairs.
    let mut previous = ["",""];
    let mut alternating = 0;
    for (i,part) in path.split('/').filter(|p| !p.is_empty()).enumerate() {
        alternating = if previous[i%2]==part { alternating+1 } else { 0 };
        if alternating>=4 || i>=18 { points-=40; break; }
        previous[i%2]=part;
    }
    let mut pairs = 0;
    for (k, v) in u.query_pairs() {
        pairs += 1;
        let k = k.to_ascii_lowercase();
        if matches!(k.as_str(), "sort" | "sid" | "session" | "sessionid" | "filter" | "calendar"
            | "fbclid" | "gclid") || k.starts_with("utm_")
            || (matches!(k.as_str(),"page" | "paged" | "pageno") && v.parse::<u64>().unwrap_or(0) > 100)
            || (matches!(k.as_str(),"offset" | "start") && v.parse::<u64>().unwrap_or(0) > 10000)
        { points -= 30; break; }
    }
    if pairs > 3 { points -= 20; }
    points.clamp(0, 60)
}

fn discoveries(links: impl Iterator<Item = String>, model: Option<&predict::Predictor>) -> Vec<(Url, i64)> {
    let mut origins = HashMap::new();
    let mut ranked: Vec<_> = links.filter_map(|raw| {
        let u = checked(Url::parse(&raw).ok()?).ok()?;
        let base = priority(&u);
        let score = model.map_or(base, |m| m.score(&u, base));
        // Stable sampling prevents the first calendar links monopolizing the
        // exploration slots and is reproducible across restarts.
        let sample = if score < 20 { *blake3::hash(raw.as_bytes()).as_bytes() } else { [0; 32] };
        // When frontier space is scarce, give each origin a first chance
        // before admitting a second equally valuable link from one site.
        let round = if model.is_some() && score >= 25 {
            let count = origins.entry((u[..Position::BeforePath].to_owned(), score)).or_insert(0usize);
            *count += 1;
            *count
        } else { 0 };
        Some((std::cmp::Reverse(score), round, sample, u))
    }).collect();
    ranked.sort_by_key(|v| (v.0, v.1, v.2));
    let mut probes = 0;
    ranked.into_iter().filter_map(|(std::cmp::Reverse(score), _, _, u)| {
        if score < 20 {
            probes += 1;
            if probes > 4 { return None; }
        }
        Some((u, score))
    }).collect()
}

fn next_refresh(hours: u32, step: i64, changed: Option<bool>) -> (i64, i64) {
    let step = step.clamp(-2, 3);
    let next = match changed {
        Some(false) => (step + 1).min(3),
        Some(true) => (step - 1).max(-2),
        None => 0,
    };
    let base = i64::from(hours) * 3600;
    (next, (base / 4) << (next + 2))
}

pub(crate) fn queue_len(db: &Connection) -> Result<usize> {
    Ok(db.prepare_cached("SELECT n_queue FROM live_counts WHERE id=1")?
        .query_row([], |r| r.get::<_, i64>(0))?.try_into()?)
}

fn insert_url(db: &Connection, u: &Url, depth: u16, hops: u8,
    max_queue: usize, score: i64) -> Result<usize> {
    // The trigger-maintained count is tested in the same write that claims
    // the slot. Cached capacity alone races concurrent archive writers.
    Ok(db.prepare_cached(
        "INSERT OR IGNORE INTO skim_queue(url,origin,depth,hops,due)
         SELECT ?1,?2,?3,?4,?5 FROM live_counts WHERE id=1 AND n_queue < ?6
            AND NOT EXISTS (SELECT 1 FROM blocked WHERE url=?1)"
    )?.execute(params![u.as_str(), u.origin().ascii_serialization(), depth, hops,
                      now() - 30 * score, i64::try_from(max_queue)?])?)
}

/// Add bootstrap candidates without resetting existing retries or revisits.
/// The caller may include this in its own checkpoint transaction.
pub fn seed_urls(db: &Connection, urls: &[String], max_queue: usize) -> Result<usize> {
    if db.is_autocommit() && crate::draft19::dynamic(db)? {
        let tx = db.unchecked_transaction()?;
        let added = seed_urls(&tx, urls, max_queue)?;
        crate::store::commit_auxiliary(tx)?;
        return Ok(added);
    }
    let room = max_queue.saturating_sub(queue_len(db)?);
    let mut added = 0;
    for raw in urls {
        if added >= room { break; }
        let Ok(url) = canonical_url(raw) else { continue };
        let Ok(u) = checked(Url::parse(&url)?) else { continue };
        added += insert_url(db, &u, 0, 0, max_queue, 60)?;
    }
    Ok(added)
}

fn seeds_waiting(db: &Connection) -> Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM site_seeds WHERE url IS NOT NULL LIMIT 1")?
        .exists([])?)
}

// On a full frontier, rotate an unproductive schedule only when its
// replacement is both unseen and eligible. Keep the indexed page and all
// unrelated deadlines. The caller already holds the SQLite write lock.
fn rotate_schedule(db: &Connection, source: &str, depth: u16, max_queue: usize,
                   choices: &[(Url, i64)]) -> Result<usize> {
    let mut eligible = db.prepare_cached(
        concat!("SELECT NOT EXISTS (SELECT 1 FROM blocked WHERE url=?1)
            AND NOT EXISTS (SELECT 1 FROM skim_queue WHERE url=?1)
            AND NOT EXISTS (SELECT 1 FROM docs WHERE ", crate::store::urls::predicate!("?2"), ")")
    )?;
    for (u, score) in choices.iter().take(32) {
        if *score < 25 || !eligible.query_row(
            params![u.as_str(), crate::store::urls::key(db, u.as_str(), false)?],
            |r| r.get::<_, bool>(0))? {
            continue;
        }
        if db.execute("DELETE FROM skim_queue WHERE url=?1", [source])? == 0 {
            break;
        }
        // Only claim a slot after ordinary rotation policy already chose
        // to retire this schedule. A waiting seed cannot force retirement.
        if seeds_waiting(db)? && crate::seeds::drain(db, max_queue, 1)? == 1 {
            return Ok(1);
        }
        if crate::bootstrap::drain(db,max_queue,1)? == 1 { return Ok(1); }
        ensure!(insert_url(db, u, depth, 0, max_queue, *score)? == 1,
            "unable to replace a stale crawl schedule");
        return Ok(1);
    }
    Ok(0)
}

// Leave explicit starting URLs and known fast-changing pages in rotation.
// A small sample of first visits trades its slot for the next unseen page.
// This keeps discovery moving when a bootstrap fills every available slot.
fn may_rotate(source: &str, depth: u16, step: i64, cfg: &Crawl) -> bool {
    if step < 0 || cfg.urls.iter().any(|s| canonical_url(s).ok().as_deref() == Some(source)) {
        return false;
    }
    if depth > 0 && step >= 2 { return true; }
    step == 0 && (blake3::hash(source.as_bytes()).as_bytes()[0] & 15) == 0
}

// Continue beyond dense runs of gated or already active origins. Fetch
// validators and document hashes only for URLs we can actually dispatch.
const SCAN_ROWS: usize = 1024;
type Cursor = (i64, i64, i64);

fn ready_page(db: &Connection, n: usize, busy: &HashSet<String>,
              cursor: &mut Option<Cursor>, budget: usize, phase: Option<&mut u8>) -> Result<Vec<Job>> {
    // The queue scan can reach EOF before we fetch the chosen rows. Keep
    // row IDs, due checks and validators on one read snapshot throughout.
    let _snapshot = if db.is_autocommit() { Some(db.unchecked_transaction()?) } else { None };
    let start = *cursor;
    let resuming = cursor.is_some();
    let (due, depth, rowid) = cursor.unwrap_or((i64::MIN, 0, 0));
    let mut query = db.prepare_cached(
        "SELECT q.due,q.depth,q.rowid,q.origin,h.until_ms,q.last_good>0 OR q.feed_stamp IS NOT NULL
         FROM skim_queue q INDEXED BY skim_due LEFT JOIN skim_gate h ON h.k=q.origin
         WHERE (q.due,q.depth,q.rowid)>(?1,?2,?3) AND q.due<=?4
         ORDER BY q.due,q.depth,q.rowid LIMIT ?5"
    )?;
    let mut rows = query.query(params![due, depth, rowid, now(), budget as i64])?;
    let mut details = db.prepare_cached(
        "SELECT q.url,q.hops,q.failures,q.etag,q.modified,q.refresh_step,q.last_good,q.feed_stamp,q.published
         FROM skim_queue q WHERE q.rowid=?"
    )?;
    let mut lookup = db.prepare_cached(concat!("SELECT digest FROM docs WHERE ",
        crate::store::urls::predicate!("?1")))?;
    let t = millis();
    let mut origins = HashSet::new();
    let mut out = Vec::new();
    let mut scanned = 0;
    // Only the live coordinator balances first visits against refreshes.
    // Look ahead by at most eight eligible origins or 32 extra rows. Never
    // fetch validators or document digests for the unselected candidates.
    let extra = if phase.is_some() { n.clamp(2, 8) } else { 0 };
    let mut lookahead = 0;
    let mut lanes = [VecDeque::new(), VecDeque::new()];
    while lookahead < 32 {
        let Some(row) = rows.next()? else { break };
        if origins.len() >= n {
            lookahead += 1;
        }
        scanned += 1;
        let key: Cursor = (row.get(0)?, row.get(1)?, row.get(2)?);
        *cursor = Some(key);
        if row.get::<_, Option<i64>>(4)?.is_some_and(|until| until > t) { continue; }
        let origin = row.get_ref(3)?.as_str()?;
        if busy.contains(origin) || !origins.insert(origin.to_owned()) { continue; }
        let lane = usize::from(phase.is_some() && row.get::<_, bool>(5)?);
        lanes[lane].push_back((key, origin.to_owned()));
        if origins.len() == n + extra { break; }
    }
    let mut turn = phase.as_deref().copied().unwrap_or(0);
    while out.len() < n {
        let preferred = usize::from(turn == 3);
        let lane = if lanes[preferred].is_empty() { 1 - preferred } else { preferred };
        let Some((key, origin)) = lanes[lane].pop_front() else { break };
        turn = (turn + 1) % 4;
        let job = {
            let mut detail = details.query([key.2])?;
            let r = detail.next()?.context("missing queued URL")?;
            // After eviction the old HTTP validators no longer describe an
            // indexed body. Force a fresh GET, even if the server has a copy.
            let url: String = r.get(0)?;
            let digest: Option<Vec<u8>> = lookup.query_row(
                [crate::store::urls::key(db, &url, false)?], |r| r.get(0)).optional()?;
            let feed_stamp: Option<Vec<u8>> = r.get(7)?;
            let exists = digest.is_some() || feed_stamp.as_deref()
                .is_some_and(|stamp| stamp.len()==17 && stamp[16]<3);
            Job {
                origin, url, depth: key.1.try_into()?,
                hops: r.get(1)?, failures: r.get(2)?,
                etag: if exists { r.get(3)? } else { None },
                modified: if exists { r.get(4)? } else { None },
                digest, refresh_step: r.get(5)?, last_good: r.get(6)?, feed_stamp, published:r.get(8)?,
            }
        };
        out.push(job);
    }
    if let Some(phase) = phase { *phase = turn; }
    // Keep a bookmark beyond a dense prefix. Resetting as soon as one
    // origin is found would repeatedly scan the same thousands of rows.
    if lanes.iter().any(|lane| !lane.is_empty()) {
        // Unselected jobs remain due. Include them in the next window.
        *cursor = start;
    } else if scanned < budget && (!resuming || out.len() < n) { *cursor = None; }
    Ok(out)
}

fn ready(db: &Connection, n: usize) -> Result<Vec<Job>> {
    ready_page(db, n, &HashSet::new(), &mut None, i64::MAX as usize, None)
}

fn restore_gates(db: &Connection) -> Result<Network> {
    let mut network = Network::default();
    let tx = db.unchecked_transaction()?;
    tx.execute("DELETE FROM skim_gate WHERE until_ms<=?1", [millis()])?;
    crate::store::commit_auxiliary(tx)?;
    let mut stmt = db.prepare("SELECT k,until_ms FROM skim_gate")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        network.gates.get_mut().unwrap().deadlines.insert(row.get(0)?, row.get(1)?);
    }
    Ok(network)
}

fn save_gates(net: &Network, db: &Connection) -> Result<()> {
    // Snapshot just deadlines changed since the previous drain. A slow WAL
    // writer must not hold up another worker's IP reservation.
    let t = millis();
    let (cleanup, changed) = {
        let mut gates = net.gates.lock().unwrap();
        let cleanup = gates.cleanup <= t;
        if cleanup {
            gates.deadlines.retain(|_, until| *until > t);
        }
        let changed: Vec<_> = gates.changed.iter().filter_map(|k|
            gates.deadlines.get(k).map(|&until| (k.clone(), until))).collect();
        if cleanup {
            let Gates { deadlines, changed, .. } = &mut *gates;
            changed.retain(|k| deadlines.contains_key(k));
        }
        (cleanup, changed)
    };
    if !cleanup && changed.is_empty() { return Ok(()); }
    let tx = db.unchecked_transaction()?;
    if cleanup {
        tx.execute("DELETE FROM skim_gate WHERE until_ms<=?1", [t])?;
    }
    {
        let mut upsert = tx.prepare_cached(
            "INSERT INTO skim_gate VALUES (?1,?2) ON CONFLICT(k) DO UPDATE
             SET until_ms=excluded.until_ms WHERE excluded.until_ms > skim_gate.until_ms"
        )?;
        for (k, until) in &changed {
            if *until > t { upsert.execute(params![k, until])?; }
        }
    }
    crate::store::commit_auxiliary(tx)?;
    let mut gates = net.gates.lock().unwrap();
    if cleanup { gates.cleanup = t + 1000; }
    for (key, until) in changed {
        // A concurrent extension or failed transaction stays dirty.
        if gates.deadlines.get(&key) == Some(&until) { gates.changed.remove(&key); }
    }
    Ok(())
}

fn validate(cfg: &Crawl) -> Result<()> {
    ensure!((1..=2).contains(&cfg.render_workers), "render-workers must be 1 or 2");
    if let Some(socket) = &cfg.render_socket {
        ensure!(cfg!(unix) && socket.is_absolute(),
            "use an absolute Unix render socket on Linux, or the optional Compose deployment");
    }
    ensure!((1..=256).contains(&cfg.workers), "workers must be 1..=256");
    ensure!((1000..=30000).contains(&cfg.delay_ms), "delay-ms must be 1000..=30000");
    ensure!(cfg.refresh_hours > 0 && cfg.max_queue > 0, "refresh-hours and max-queue must be positive");
    ensure!(cfg.news_refresh_minutes == 0 || (5..=1440).contains(&cfg.news_refresh_minutes),
        "news-refresh-minutes must be 0 or 5..=1440");
    ensure!(i64::try_from(cfg.max_queue).is_ok(), "max-queue too large");
    ensure!(!bot_name(cfg).is_empty() && bot_name(cfg).bytes()
        .all(|c| c.is_ascii_alphabetic() || c == b'_' || c == b'-')
        && header::HeaderValue::from_str(&cfg.user_agent).is_ok(), "invalid crawler identity");
    Ok(())
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct StageCounts {
    structured: u64,
    candidates: u64,
    rendered: u64,
    no_gain: u64,
    failed: u64,
    deferred: u64,
    predicted_skips: u64,
    feed_unchanged: u64,
    similar_pages: u64,
    shared_templates: u64,
    learned_revisits: u64,
}

impl StageCounts {
    fn observe(&mut self, page: &Page) {
        self.structured += u64::from(page.structured);
        self.candidates += u64::from(page.candidate);
        self.predicted_skips += u64::from(page.predicted_skip);
        self.feed_unchanged += u64::from(page.feed_unchanged);
        self.similar_pages += u64::from(page.similar);
        self.shared_templates += u64::from(page.shared_template);
        match page.status {
            render::Status::Rendered => self.rendered += 1,
            render::Status::NoGain => self.no_gain += 1,
            render::Status::Failed => self.failed += 1,
            render::Status::Busy => self.deferred += 1,
            render::Status::Off => {}
        }
    }

    pub(crate) fn accumulate(&mut self, v: Self) {
        self.structured += v.structured;
        self.candidates += v.candidates;
        self.rendered += v.rendered;
        self.no_gain += v.no_gain;
        self.failed += v.failed;
        self.deferred += v.deferred;
        self.predicted_skips += v.predicted_skips;
        self.feed_unchanged += v.feed_unchanged;
        self.similar_pages += v.similar_pages;
        self.shared_templates += v.shared_templates;
        self.learned_revisits += v.learned_revisits;
    }
}

type Fetched = Result<(Change, Vec<String>)>;
type Completion = (Job, Fetched);
type Fetcher = dyn Fn(&Network, &Job, &Crawl) -> Fetched + Send + Sync;

// The coordinator is the only owner of SQLite. Workers see owned jobs and
// send results in completion order. The origin set is also a credit budget:
// queued + fetching + completed but undrained jobs never exceed the limit.
struct Pool {
    settings: Arc<Crawl>,
    model: predict::Predictor,
    fetcher: Arc<Fetcher>,
    workers: usize,
    submit: mpsc::SyncSender<Job>,
    inbox: Arc<Mutex<mpsc::Receiver<Job>>>,
    report: mpsc::SyncSender<Completion>,
    results: mpsc::Receiver<Completion>,
    pending: HashSet<String>,
    browser: render::Queue,
    cursor: Option<Cursor>,
    phase: u8,
    advanced: usize,
    probe: Instant,
}

impl Pool {
    fn new(cfg: &Crawl) -> Self {
        let (submit, inbox) = mpsc::sync_channel(cfg.workers);
        let (report, results) = mpsc::sync_channel(cfg.workers);
        Self {
            settings: Arc::new(cfg.clone()), fetcher: Arc::new(fetch), workers: 0,
            model: predict::Predictor::default(),
            submit, inbox: Arc::new(Mutex::new(inbox)), report, results,
            browser: render::Queue::default(), pending: HashSet::new(), cursor: None, phase: 0,
            advanced: 0, probe: Instant::now(),
        }
    }

    fn grow(&mut self, net: &Arc<Network>, needed: usize) -> Result<()> {
        // Grow lazily. An empty frontier creates no fetch threads, even if
        // the configured ceiling is large.
        while self.workers < needed {
            let (net, cfg, fetcher) = (net.clone(), self.settings.clone(), self.fetcher.clone());
            let (inbox, report) = (self.inbox.clone(), self.report.clone());
            let name = format!("skim-{}", self.workers);
            thread::Builder::new().name(name).spawn(move || loop {
                // Release the inbox lock before the request. Receiver has
                // one consumer at a time; network work remains independent.
                let job = inbox.lock().unwrap().recv();
                let Ok(job) = job else { break };
                if net.stopping.load(Ordering::Relaxed) { break; }
                let fetched = std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                    fetcher(&net, &job, &cfg)))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("fetch worker panic")));
                if report.send((job, fetched)).is_err() { break; }
            })?;
            self.workers += 1;
        }
        Ok(())
    }

    fn fetching(&self) -> usize {
        self.pending.len().saturating_sub(self.browser.len())
    }

    fn scanning(&self, limit: usize) -> bool {
        self.cursor.is_some() && self.fetching() < self.settings.workers.min(limit)
    }

    fn poll(&mut self, net: &Arc<Network>, db: &Connection, limit: usize,
            dispatch: bool) -> Result<Vec<Completion>> {
        let slots = self.settings.workers.min(limit).saturating_sub(self.fetching());
        // Pacing can suppress admission for a long time. Finish already
        // dispatched fetches and browser jobs, including withdrawals.
        if dispatch && slots > 0 && Instant::now() >= self.probe {
            let jobs = ready_page(db, slots, &self.pending, &mut self.cursor, SCAN_ROWS,
                                  Some(&mut self.phase))?;
            // Periodically return to the head for newly inserted priorities
            // and gates that have since opened.
            self.advanced += jobs.len();
            if self.advanced >= 64 { self.cursor = None; }
            if self.cursor.is_none() { self.advanced = 0; }
            if jobs.len() < slots && self.cursor.is_none() {
                // Hold off on rescanning a sparse frontier while a slow
                // request is outstanding. A completion wakes it sooner.
                self.probe = Instant::now() + Duration::from_millis(500);
            }
            self.grow(net, self.fetching() + jobs.len())?;
            for job in jobs {
                let origin = job.origin.clone();
                self.submit.send(job).map_err(|_| anyhow::anyhow!("fetch pool closed"))?;
                self.pending.insert(origin);
            }
        }
        let scanning = dispatch && self.scanning(limit);
        let wait = Duration::from_millis(if scanning { 8 } else { 100 });
        if self.pending.is_empty() {
            if scanning { thread::sleep(wait); }
            return Ok(Vec::new());
        }
        let first = match self.results.recv_timeout(wait) {
            Ok(item) => item,
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut done = vec![first];
        done.extend(self.results.try_iter().take(limit.saturating_sub(1)));
        // A rendering origin stays reserved but immediately returns its
        // network slot. Slow JS cannot occupy the native fetch pool.
        if self.settings.render_socket.is_some() {
            for (job, result) in &mut done {
                let Ok((Change::Page(page, ..), _)) = result else { continue };
                // Never speculate on a known page or a loading placeholder.
                // Already dispatched render jobs have no pending render input.
                if page.render.is_some() && job.digest.is_none() && !page.rules.exclude
                    && !page.rules.nofollow && !page.loading_shell() && self.model.skip_render(&job.url)
                {
                    page.render = None;
                    page.predicted_skip = true;
                }
            }
            done = self.browser.route(done, net, &self.settings, &self.report);
        }
        for (job, result) in &mut done {
            self.pending.remove(&job.origin);
            let Ok((Change::Page(page, ..), _)) = result else { continue };
            match page.status {
                render::Status::NoGain => self.model.render_result(&job.url, false),
                render::Status::Rendered => self.model.render_result(&job.url, true),
                _ => {}
            }
            // A near duplicate is a discovery hint only. Its text, outgoing
            // votes, withdrawal rules and admission checks are unchanged.
            if job.digest.is_none() && !page.rules.exclude && !page.keep_previous(false) {
                if let Some(doc) = &page.doc {
                    (page.similar, page.shared_template) =
                        self.model.resemblance(&job.url, &doc.text);
                }
            }
        }
        self.probe = Instant::now();
        Ok(done)
    }
}

/// A persistent session owns its robots policies, address-pinned connection
/// cache and host/IP gates. A crawler identity change requires a fresh session.
pub struct Session {
    net: Arc<Network>,
    pool: Pool,
    dir: std::path::PathBuf,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Dropping the channels wakes idle workers. In-progress network
        // reads can finish without holding SQLite open or sending new GETs.
        self.net.stopping.store(true, Ordering::Relaxed);
    }
}

impl Session {
    pub(crate) fn has_in_flight(&self) -> bool {
        !self.pool.pending.is_empty()
    }

    pub(crate) fn flush(&mut self, store: &mut Store) {
        if self.dir == store.dir { self.pool.model.checkpoint(store, true); }
    }

    pub fn new(store: &mut Store, cfg: &Crawl) -> Result<Self> {
        validate(cfg)?;
        for seed in &cfg.urls {
            checked(Url::parse(seed)?)?;
        }
        let net = restore_gates(&store.db)?;
        let tx = store.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM skim_queue WHERE url IN (SELECT url FROM blocked)", [])?;
        ensure!(queue_len(&tx)? <= cfg.max_queue, "existing frontier exceeds max-queue");
        seed_urls(&tx, &cfg.urls, cfg.max_queue)?;
        crate::store::commit_auxiliary(tx)?;
        let mut pool = Pool::new(cfg);
        pool.model.restore(store);
        Ok(Self { net: Arc::new(net), pool, dir: store.dir.clone() })
    }

    /// Process ready work up to the current limit. The caller handles idle
    /// waiting, status reporting and scheduling the next iteration.
    pub fn step(&mut self, store: &mut Store, cfg: &Crawl) -> Result<serde_json::Value> {
        validate(cfg)?;
        let settings = &self.pool.settings;
        ensure!(settings.user_agent == cfg.user_agent && settings.delay_ms == cfg.delay_ms
                && settings.workers == cfg.workers && self.dir == store.dir
                && settings.render_socket == cfg.render_socket && settings.render_workers == cfg.render_workers,
            "crawler session changed network settings or data directory");
        self.net.live.store(true,Ordering::Relaxed);
        let step = process(&self.net, store, cfg, Some(&mut self.pool))?;
        self.pool.model.checkpoint(store, false);
        Ok(step)
    }
}

/// Run one bounded foreground crawl. Brief gaps between origins are allowed
/// here so a single-domain invocation can follow multiple pages.
pub fn run(store: &mut Store, cfg: &Crawl) -> Result<serde_json::Value> {
    let session = Session::new(store, cfg)?;
    process(&session.net, store, cfg, None)
}

// Coalesce only pages that have already completed in this poll. Never wait
// for another origin to fill a batch. A removal, redirect, failed job or
// ambiguous rendering result is an ordering boundary.
const COMMIT_PAGES: usize = 32;
fn commit_ready_pages(store: &mut Store, done: &mut [Completion]) -> Result<Vec<Outcome>> {
    let mut bytes = 0;
    let mut count = 0;
    for (job, result) in done.iter().take(COMMIT_PAGES) {
        let Ok((Change::Page(page, _, _), _)) = result else { break };
        let Some(doc) = &page.doc else { break };
        if page.keep_previous(job.digest.is_some()) { break; }
        bytes += doc.text.len() + doc.links.iter().map(String::len).sum::<usize>();
        if bytes > 2 * 1024 * 1024 { break; }
        count += 1;
    }
    if count < 2 { return Ok(Vec::new()); }
    let mut docs = Vec::with_capacity(count);
    for (_, result) in &mut done[..count] {
        let Ok((Change::Page(page, _, _), _)) = result else { unreachable!() };
        docs.push(page.doc.take().context("missing live batch document")?);
    }
    // On rollback the original queue deadlines still describe pending work.
    let outcomes = store.put_live_batch(docs)?;
    ensure!(outcomes.len() == count, "incomplete live batch");
    Ok(outcomes)
}

#[derive(Default)]
struct Dates {
    published: Option<i64>,
    links: HashMap<String,i64>,
    indexed: bool,
}

struct Schedule {
    dates: Dates,
    url: String,
    depth: u16,
    hops: u8,
    due: i64,
    step: i64,
    last_good: i64,
    feed_stamp: Option<Vec<u8>>,
    etag: Option<String>,
    modified: Option<String>,
    expendable: bool,
    revalidate: bool,
    target: Option<String>,
    choices: Vec<(Url, i64)>,
}

// Keep all repeated edits to a frontier leaf in the same WAL frame.
// No network request or extraction happens under the SQLite writer lock.
fn commit_schedules(db: &mut Connection, cfg: &Crawl, continuous: bool,
                    pending: &mut Vec<Schedule>) -> Result<usize> {
    if pending.is_empty() { return Ok(0); }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut retired = 0;
    let mut waiting = continuous && seeds_waiting(&tx)?;
    let mut credit = 256;
    for entry in pending.drain(..) {
        let Schedule { url, depth, hops, due, step, etag, modified, expendable,
                       revalidate, target, choices, last_good, feed_stamp, dates } = entry;
        if let Some(published) = dates.published.filter(|_| dates.indexed) {
            tx.prepare_cached(concat!("INSERT INTO skim_publication(id,published)
                 SELECT id,?1 FROM docs WHERE ", crate::store::urls::predicate!("?2"), "
                 ON CONFLICT(id) DO UPDATE SET published=excluded.published
                 WHERE published<>excluded.published"))?
                .execute(params![published,crate::store::urls::key(&tx,&url,false)?])?;
        }
        let count = queue_len(&tx)?;
        let mut room = cfg.max_queue.saturating_sub(count);
        let retire = continuous && expendable && count >= cfg.max_queue - cfg.max_queue / 10;
        if retire {
            // A retired job needs no rewrite of its due index or validators.
            if tx.execute("DELETE FROM skim_queue WHERE url=?1", [&url])? == 0 { continue; }
            retired += 1;
            room = cfg.max_queue.saturating_sub(queue_len(&tx)?);
        }
        // An explicit redirect can continue its existing chain. Waiting
        // seeds then take precedence over newly discovered links. Drain
        // within this same commit so a failed schedule also retries seeds.
        let slots = room.saturating_sub(usize::from(target.is_some())).min(credit);
        if waiting && slots > 0 {
            room -= crate::seeds::drain(&tx, cfg.max_queue, slots)?;
            credit -= slots;
            waiting = seeds_waiting(&tx)?;
        }
        if continuous && !waiting && room>usize::from(target.is_some()) && credit>0 {
            let slots=(room-usize::from(target.is_some())).min(credit);
            let n=crate::bootstrap::drain(&tx,cfg.max_queue,slots)?;
            room-=n;
            credit-=n;
        }
        if !retire {
            // Every discovery must fit in the transaction before a stamp
            // can suppress a later XML walk. Be conservative for duplicates.
            let is_feed = feed_stamp.is_some();
            let stamp = feed_stamp.filter(|_| !waiting && depth < cfg.max_depth && choices.len() <= room);
            let valid = !is_feed || stamp.as_deref().is_some_and(|s| s.len()==17 && s[16]<3);
            // A full frontier may delay this window, but never jump over it.
            let keep_cursor = is_feed && stamp.is_none();
            let scheduled = tx.prepare_cached(
                "UPDATE skim_queue SET due=?1,etag=?2,modified=?3,failures=0,refresh_step=?4,
                 last_good=?5,feed_stamp=CASE WHEN ?8 AND length(feed_stamp)=21 THEN feed_stamp ELSE ?6 END,
                 published=?9 WHERE url=?7"
            )?.execute(params![due, etag.filter(|_|valid), modified.filter(|_|valid), step, last_good,
                               stamp, url, keep_cursor, dates.published])?;
            if scheduled == 0 { continue; }
        }
        if let Some(raw) = target {
            let u = checked(Url::parse(&raw)?)?;
            room -= insert_url(&tx, &u, depth, hops + 1, cfg.max_queue, 60)?;
        }
        if continuous && count == cfg.max_queue && room == 0 && !expendable
            && !choices.is_empty() && !revalidate && may_rotate(&url, depth, step, cfg)
        {
            retired += rotate_schedule(&tx, &url, depth + 1, cfg.max_queue, &choices)?;
        }
        for (u, score) in choices {
            if room == 0 || waiting { break; }
            room -= insert_url(&tx, &u, depth + 1, 0, cfg.max_queue, score)?;
            if let Some(date) = dates.links.get(u.as_str()) {
                tx.prepare_cached("UPDATE skim_queue SET published=?1
                                   WHERE url=?2 AND published IS NULL AND last_good=0")?
                    .execute(params![date,u.as_str()])?;
            }
        }
    }
    crate::store::commit_auxiliary(tx)?;
    Ok(retired)
}

fn process(net: &Arc<Network>, store: &mut Store, cfg: &Crawl, mut pool: Option<&mut Pool>)
    -> Result<serde_json::Value>
{
    let continuous = pool.is_some();
    let (mut jobs, mut indexed, mut updated, mut duplicates, mut unchanged, mut removed, mut failed)
        = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    let (mut retired, mut refused) = (0usize, 0usize);
    let mut stages = StageCounts::default();
    let mut full = false;
    while jobs < cfg.limit && !full {
        let completed: Vec<Completion> = if let Some(live) = pool.as_deref_mut() {
            let done = live.poll(net, &store.db, cfg.limit, !crate::wear::paused())?;
            if done.is_empty() { break; }
            done
        } else {
            let batch = ready(&store.db, cfg.workers.min(cfg.limit - jobs))?;
            if batch.is_empty() {
                let next: Option<i64> = store.db.query_row(
                    "SELECT min(h.until_ms) FROM skim_queue q JOIN skim_gate h ON h.k=q.origin
                     WHERE q.due<=?1", [now()], |r| r.get(0),
                )?;
                let Some(until) = next else { break };
                let wait = (until - millis()).max(1);
                if wait > 30_000 { break; }
                thread::sleep(Duration::from_millis(wait as u64));
                continue;
            }
            let results = thread::scope(|scope| {
                let handles: Vec<_> = batch.iter()
                    .map(|j| thread::Builder::new().spawn_scoped(scope, move || fetch(net, j, cfg)))
                    .collect();
                handles.into_iter().map(|h| match h {
                    Ok(h) => h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("fetch panic"))),
                    Err(e) => Err(anyhow::anyhow!("worker unavailable: {e}")),
                }).collect::<Vec<_>>()
            });
            let mut finished: Vec<_> = batch.into_iter().zip(results).collect();
            if cfg.render_socket.is_some() { render::batch(&mut finished, net, cfg); }
            finished
        };
        save_gates(net, &store.db)?;
        jobs += completed.len();
        let mut ready = completed.into_iter();
        let mut committed = Vec::<Outcome>::new().into_iter();
        let mut pending = Vec::new();
        let mut links_held = 0;
        while !ready.as_slice().is_empty() {
            if continuous && committed.len() == 0 {
                committed = commit_ready_pages(store, ready.as_mut_slice())?.into_iter();
            }
            let (j, result) = ready.next().unwrap();
            let batched = committed.next();
            let (change, maps) = match result {
                Ok(result) => result,
                Err(e) if continuous && e.is::<GateBusy>() => {
                    // save_gates persisted the deadline. Preserve URL state,
                    // including all validators and the existing failure count.
                    jobs -= 1;
                    continue;
                }
                Err(e) => {
                    retired += commit_schedules(&mut store.db, cfg, continuous, &mut pending)?;
                    links_held = 0;
                    failed += 1;
                    eprintln!("Skim fetch deferred: {e}");
                    // Do not hold capacity forever for never-indexed URLs
                    // which have already exhausted several backoff intervals.
                    let tx = store.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                    if continuous && j.failures >= 3 && j.digest.is_none()
                        && tx.execute(
                            concat!("DELETE FROM skim_queue WHERE url=?1
                             AND NOT EXISTS (SELECT 1 FROM docs WHERE ", crate::store::urls::predicate!("?3"), ")
                             AND (SELECT n_queue FROM live_counts WHERE id=1)>=?2"),
                            params![j.url, (cfg.max_queue - cfg.max_queue / 10) as i64,
                                    crate::store::urls::key(&tx, &j.url, false)?],
                        )? > 0
                    {
                        crate::store::commit_auxiliary(tx)?;
                        retired += 1;
                        continue;
                    }
                    let delay = 60_i64 << j.failures.min(10);
                    tx.execute(
                        "UPDATE skim_queue SET due=?1,failures=min(10,failures+1) WHERE url=?2",
                        params![now() + delay, j.url],
                    )?;
                    crate::store::commit_auxiliary(tx)?;
                    continue;
                }
            };
            let (mut etag, mut modified) = (None, None);
            let mut links = Vec::new();
            let mut target = None;
            let mut purge = false;
            let mut retry_render = false;
            let mut changed = None;
            let mut observation = None;
            let mut last_good = j.last_good;
            let mut feed_stamp = None;
            let mut dates = Dates::default();
            let mut expendable = matches!(&change, Change::Remove | Change::Redirect(_));
            let revalidate = matches!(&change, Change::Revalidate);
            match change {
                Change::Same => {
                    changed = Some(false);
                    observation = Some((false, 0));
                    last_good = now();
                    unchanged += 1;
                    dates.published = j.published;
                    feed_stamp = j.feed_stamp.filter(|s| s.len()==17 && s[16]<3)
                        .map(|mut s| { s[16]+=1; s });
                    etag = j.etag;
                    modified = j.modified;
                }
                Change::Remove | Change::Revalidate => purge = true,
                Change::Redirect(url) => { purge = true; target = Some(url); }
                Change::Page(page, tag, date) => {
                    stages.observe(&page);
                    retry_render = matches!(page.status, render::Status::Busy | render::Status::Failed);
                    let keep = batched.is_none() && page.keep_previous(j.digest.is_some());
                    feed_stamp = page.feed_stamp;
                    dates.links = page.link_dates;
                    dates.published = page.published.or(j.published);
                    links = page.links;
                    if keep {
                        // Never replace a previously useful representation with a
                        // loading shell just because the browser is offline or busy.
                        unchanged += 1;
                    } else if batched.is_some() || page.doc.is_some() {
                        let outcome = match batched {
                            Some(value) => value,
                            None => store.put_live(page.doc.context("missing live page")?, continuous)?,
                        };
                        match outcome {
                            Outcome::Indexed => indexed += 1,
                            Outcome::Updated => {
                                updated += 1;
                                if let Some(old) = &j.digest {
                                    changed = Some(store.db.query_row(
                                        concat!("SELECT EXISTS(SELECT 1 FROM docs WHERE ",
                                            crate::store::urls::predicate!("?2"), " AND digest<>?1)"),
                                        params![old, crate::store::urls::key(&store.db, &j.url, false)?],
                                        |r| r.get::<_, bool>(0),
                                    )?);
                                }
                            }
                            Outcome::Duplicate => { duplicates += 1; expendable = true; }
                            Outcome::Blocked => purge = true,
                            Outcome::Full if continuous => { refused += 1; expendable = true; }
                            Outcome::Full => { full = true; break; }
                        }
                        // Learn from definitive content outcomes only. Storage
                        // pressure, policy exclusions and render delays are
                        // unrelated to a URL family's usefulness.
                        if !retry_render {
                            observation = match outcome {
                                Outcome::Indexed => Some((!page.similar, page.response_bytes)),
                                Outcome::Updated => changed.map(|yes| (yes, page.response_bytes)),
                                Outcome::Duplicate => Some((false, page.response_bytes)),
                                Outcome::Full | Outcome::Blocked => None,
                            };
                        }
                        // Only send validators for a representation actually
                        // committed. A rejected update may leave its old body.
                        if matches!(outcome, Outcome::Indexed | Outcome::Updated) {
                            dates.indexed = true;
                            last_good = now();
                            etag = tag;
                            modified = date;
                        }
                    } else {
                        if feed_stamp.is_some() {
                            etag = tag;
                            modified = date;
                            dates.published = None;
                        }
                        purge = true;
                    }
                }
            }
            if purge {
                last_good = 0;
                if store.remove(&j.url)? { removed += 1; }
            }
            let (step, mut delay) = next_refresh(cfg.refresh_hours, j.refresh_step, changed);
            if let (Some(live), Some((useful, bytes))) = (pool.as_deref_mut(), observation) {
                live.model.observe(&j.url, j.digest.is_some(), useful, bytes);
                if let Some(change) = changed.filter(|_| j.last_good > 0) {
                    let elapsed = last_good.saturating_sub(j.last_good);
                    if let Some(seconds) = live.model.interval(&j.url, change, elapsed,
                                                              cfg.refresh_hours, delay, bytes) {
                        stages.learned_revisits += 1;
                        delay = seconds;
                    }
                }
            }
            if feed_stamp.as_deref().is_some_and(|s| s.len()==21) {
                delay = delay.min(300);
            } else if cfg.news_refresh_minutes>0 && (feed_stamp.is_some()
                || dates.published.is_some_and(|t| t>=now()-48*3600)) {
                delay = delay.min(i64::from(cfg.news_refresh_minutes)*60);
            }
            let due = if revalidate { now() }
                else if retry_render {
                    now() + delay.min(900 + i64::from(blake3::hash(j.url.as_bytes()).as_bytes()[0]))
                } else { now() + delay };
            // Parse outside the transaction. New seeds may arrive while
            // fetching, so calculate remaining space under the write lock.
            let choices = if j.depth < cfg.max_depth {
                discoveries(maps.into_iter().chain(links), pool.as_deref().map(|p| &p.model))
            } else { Vec::new() };
            links_held += choices.len();
            pending.push(Schedule {
                url: j.url, depth: j.depth, hops: j.hops, due, step, etag, modified,
                expendable, revalidate, target, choices, last_good, feed_stamp, dates,
            });
            if !continuous || pending.len() >= COMMIT_PAGES || links_held >= MAX_LINKS {
                retired += commit_schedules(&mut store.db, cfg, continuous, &mut pending)?;
                links_held = 0;
            }
        }
        retired += commit_schedules(&mut store.db, cfg, continuous, &mut pending)?;
        if continuous { break; }
    }
    let in_flight = pool.as_ref().map_or(0, |p| p.pending.len());
    let scanning = pool.as_ref().is_some_and(|p| p.scanning(cfg.limit));
    let scheduled = queue_len(&store.db)?;
    Ok(serde_json::json!({
        "jobs": jobs, "in_flight": in_flight, "scanning": scanning,
        "stages": stages, "render_in_flight": pool.as_ref().map_or(0, |p| p.browser.len()),
        "script_cache_hits": net.render.hits(),
        "indexed": indexed, "updated": updated, "duplicates": duplicates,
        "unchanged": unchanged, "removed": removed, "failed": failed, "full": full,
        "scheduled": scheduled, "queue_full": scheduled >= cfg.max_queue,
        "retired": retired, "refused": refused,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_followed_hyperlinks_vote_even_without_further_discovery() -> Result<()> {
        let url = Url::parse("https://example.org/page")?;
        let page = html_page(&url, r#"<head>
          <base href="https://example.org/library/">
          <title> Topic   &amp;   context </title>
          <meta property="og:description" content="alternate">
          <meta name="Description" content="  A concise   summary ">
          <link rel="canonical" href="/canonical">
          <link rel="alternate" href="/feed.xml">
          </head><body><main>Story
          <a href="followed#one">one</a><a href="followed#two">two</a>
          <a rel="external NoFoLLoW" href="/skip">skip</a>
          <a rel="sponsored" href="/ad">ad</a><a rel="ugc" href="/ugc">u</a>
          <a rel="noindex" href="/private">hidden</a>
          <a href="/page">self</a><a href="http://127.0.0.1/">local</a>
          <div hidden><a href="/hidden">hidden</a></div>
          <a href="https://example.net/peer">peer</a>
          </main></body>"#, "SkimBot", Restrictions::default())?;
        let doc = page.doc.unwrap();
        assert_eq!(doc.title, "Topic & context");
        assert_eq!(doc.description, "A concise summary");
        assert_eq!(doc.links, vec!["https://example.org/library/followed", "https://example.net/peer"]);
        assert_eq!(page.links.len(), 4);
        assert!(page.links.iter().any(|u| u.ends_with("/feed.xml")));
        assert!(page.links.iter().any(|u| u.ends_with("/canonical")));
        Ok(())
    }

    #[test]
    fn crawler_specific_and_http_restrictions_cover_link_graph() -> Result<()> {
        let url = Url::parse("https://example.org/")?;
        let text = r#"<meta property="og:title" content="Fallback title">
            <meta property="og:description" content="Fallback summary">
            <a href="/target">Target</a>"#;
        let mut rules = Restrictions::default();
        rules.apply("nofollow");
        let page = html_page(&url, text, "SkimBot", rules)?;
        assert!(page.links.is_empty());
        let doc = page.doc.unwrap();
        assert!(doc.links.is_empty());
        assert_eq!(doc.title, "Fallback title");
        assert_eq!(doc.description, "Fallback summary");
        let excluded = format!("<meta name=skimbot content=noindex>{text}");
        assert!(html_page(&url, &excluded, "SkimBot", Restrictions::default())?.doc.is_none());
        let nofollow = format!("<meta name=robots content=nofollow>{text}");
        let page = html_page(&url, &nofollow, "SkimBot", Restrictions::default())?;
        assert!(page.doc.unwrap().links.is_empty());
        assert!(page.links.is_empty());
        Ok(())
    }

    #[test]
    fn live_gate_collision_releases_a_worker_without_bypassing_the_ip_gate() -> Result<()> {
        let net=Network::default();
        net.live.store(true,Ordering::Relaxed);
        let until=millis()+60_000;
        net.defer("8.8.8.8",until);
        let err=net.reserve("https://other.example","8.8.8.8",2000,None,true).unwrap_err();
        assert!(err.is::<GateBusy>());
        assert_eq!(net.gates.lock().unwrap().deadlines["https://other.example"],until);
        net.reserve("https://ready.example","1.1.1.1",2000,None,true)?;
        Ok(())
    }

    #[test]
    fn metadata_dates_and_canonicals_distinguish_source_and_destination() -> Result<()> {
        let url=Url::parse("https://news.example/report")?;
        let page=html_page(&url,r#"<meta property="article:published_time" content="2023-01-01">
            <link rel="canonical" href="https://other.example/story">
            <main>Report</main>"#,"SkimBot",Restrictions::default())?;
        assert_eq!(page.published,Some(1672531200));
        assert!(page.links.is_empty());
        assert!(priority(&url)>priority(&url.join("/a/b/a/b/a/b")?));
        let ld=html_page(&url,r#"<script type="application/ld+json">
            {"@graph":[{"@type":"NewsArticle","datePublished":"2023-01-01"}]}
            </script><main>Report</main>"#,"SkimBot",Restrictions::default())?;
        assert_eq!(ld.published,page.published);
        Ok(())
    }

    #[test]
    fn discovery_prior_limits_traps_and_preserves_actual_urls() {
        let input = (0..25).map(|i| format!("https://example.org/calendar?day={i}"))
            .chain(["https://example.org/docs/install", "https://example.org/view?id=4&id=9",
                "https://127.0.0.1/private"].into_iter().map(str::to_owned));
        let ranked = discoveries(input, None);
        assert_eq!(ranked.len(), 6);
        assert_eq!(ranked[0].0.path(), "/docs/install");
        assert_eq!(ranked[1].0.query(), Some("id=4&id=9"));
        assert_eq!(ranked.iter().filter(|(_, s)| *s < 20).count(), 4);
    }

    #[test]
    fn live_discovery_interleaves_equal_priority_origins() {
        let input = ["https://a.example/docs/one", "https://a.example/docs/two",
                     "https://b.example/docs/one", "https://b.example/docs/two"];
        let links = discoveries(input.into_iter().map(str::to_owned), Some(&predict::Predictor::default()));
        let urls: Vec<_> = links.iter().map(|(u, _)| u.as_str()).collect();
        assert_eq!(urls, [input[0], input[2], input[1], input[3]]);
    }

    #[test]
    fn live_dispatch_balances_classes_even_with_one_worker() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let s = Store::open(dir.path(), None)?;
        let urls: Vec<_> = (0..6).map(|i| format!("https://s{i}.example/docs")).collect();
        seed_urls(&s.db, &urls, 10)?;
        s.db.execute("UPDATE skim_queue SET due=rowid,last_good=CASE WHEN rowid<=2 THEN 1 ELSE 0 END", [])?;
        let future = now() + 3600;
        s.db.execute("UPDATE skim_queue SET due=? WHERE url=?", params![future, urls[0]])?;
        let mut phase = 0;
        let mut cursor = None;
        for i in [2, 3, 4, 1, 5] {
            let jobs = ready_page(&s.db, 1, &HashSet::new(), &mut cursor, SCAN_ROWS, Some(&mut phase))?;
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].url, urls[i]);
            s.db.execute("DELETE FROM skim_queue WHERE url=?", [&urls[i]])?;
        }
        assert!(ready(&s.db, 10)?.is_empty());
        assert_eq!(queue_len(&s.db)?, 1);
        Ok(())
    }

    #[test]
    fn adaptive_refresh_uses_both_bounds() {
        let base = 168 * 3600;
        assert_eq!(next_refresh(168, 3, None), (0, base));
        assert_eq!(next_refresh(168, 0, Some(false)), (1, base * 2));
        assert_eq!(next_refresh(168, 3, Some(false)), (3, base * 8));
        assert_eq!(next_refresh(168, 1, Some(true)), (0, base));
        assert_eq!(next_refresh(168, -2, Some(true)), (-2, base / 4));
        assert_eq!(next_refresh(1, -1, Some(true)), (-2, 900));
    }

    #[test]
    fn feed_stamp_ignores_only_identical_bodies_and_periodically_rechecks() -> Result<()> {
        let url = Url::parse("https://news.example/rss.xml")?;
        let old = b"<rss><item><link>/story</link></item></rss>";
        let mut page = feed_page(old, &url, None)?;
        assert_eq!(page.links.len(), 1);
        for _ in 0..3 {
            page = feed_page(old, &url, page.feed_stamp.as_deref())?;
            assert!(page.links.is_empty() && page.feed_unchanged);
        }
        assert_eq!(feed_page(old, &url, page.feed_stamp.as_deref())?.links.len(), 1);
        let changed = b"<rss><item><link>/new</link></item></rss>";
        let next = feed_page(changed, &url, page.feed_stamp.as_deref())?;
        assert_eq!(next.links, ["https://news.example/new"]);
        assert!(feed_page(b"<rss>", &url, page.feed_stamp.as_deref()).is_err());
        Ok(())
    }

    #[test]
    fn sitemap_cursor_is_bound_to_the_original_payload() -> Result<()> {
        let url=Url::parse("https://news.example/map.xml")?;
        let body=b"<rss><item><link>/a</link></item><item><link>/b</link></item></rss>";
        let first=feed_window(body,&url,None,1)?;
        assert_eq!(first.links,["https://news.example/a"]);
        assert_eq!(first.feed_stamp.as_ref().unwrap().len(),21);
        let second=feed_window(body,&url,first.feed_stamp.as_deref(),1)?;
        assert_eq!(second.links,["https://news.example/b"]);
        assert_eq!(second.feed_stamp.as_ref().unwrap().len(),17);
        let changed=b"<rss><item><link>/c</link></item></rss>";
        assert_eq!(feed_window(changed,&url,first.feed_stamp.as_deref(),1)?.links,
                   ["https://news.example/c"]);
        Ok(())
    }

    #[test]
    fn incomplete_sitemap_placement_never_suppresses_retry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        let url = Url::parse("https://news.example/map.xml")?;
        let input = b"<urlset><url><loc>https://news.example/press</loc></url></urlset>";
        seed_urls(&store.db, &[url.to_string()], 1)?;
        for capacity in [1, 2] {
            cfg.max_queue = capacity;
            let page = feed_page(input, &url, None)?;
            let mut pending = vec![Schedule {
                url: url.to_string(), depth: 0, hops: 0, due: 1, step: 0, last_good: 0,
                etag: Some("snapshot".into()), modified: None, expendable: false, revalidate: false,
                target: None, feed_stamp: page.feed_stamp, dates: Dates::default(),
                choices: discoveries(page.links.into_iter(), None),
            }];
            commit_schedules(&mut store.db, &cfg, false, &mut pending)?;
            let job = ready(&store.db, 1)?.pop().unwrap();
            assert_eq!(job.feed_stamp.is_some(), capacity == 2);
            assert_eq!(job.etag.is_some(), capacity == 2);
            assert_eq!(queue_len(&store.db)?, capacity);
        }
        drop(store);
        let reopened = Store::open(dir.path(), None)?;
        let job = ready(&reopened.db, 1)?.pop().unwrap();
        assert!(feed_page(input, &url, job.feed_stamp.as_deref())?.feed_unchanged);
        Ok(())
    }

    #[test]
    fn legacy_frontier_migrates_once_and_retains_deadlines() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE skim_queue(url TEXT PRIMARY KEY, origin TEXT, depth INTEGER,
                hops INTEGER, due INTEGER, failures INTEGER, etag TEXT, modified TEXT);
             INSERT INTO skim_queue VALUES('https://example.org/', 'https://example.org',
                 0,0,222,0,'old',NULL);"
        )?;
        init(&db)?;
        let (step, due, tag): (i64, i64, String) = db.query_row(
            "SELECT refresh_step,due,etag FROM skim_queue", [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        assert_eq!((step, due, tag.as_str()), (0, 222, "old"));
        db.execute("UPDATE skim_queue SET refresh_step=2", [])?;
        init(&db)?;
        let persisted: (i64, i64, Option<Vec<u8>>) = db.query_row(
            "SELECT refresh_step,last_good,feed_stamp FROM skim_queue", [],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        assert_eq!(persisted, (2, 0, None));
        Ok(())
    }

    #[test]
    fn refuses_private_special_and_credentialed_targets() {
        for u in [
            "file:///etc/hosts", "ftp://example.org/", "http://localhost/",
            "http://user:secret@example.org/", "http://127.1/", "http://2130706433/",
            "http://0x7f000001/", "http://169.254.169.254/", "https://example.org:8443/",
            "http://[::1]/", "http://[::ffff:10.0.0.1]/", "http://[2002:7f00:1::1]/",
            "http://[fc00::1]/", "http://[fe80::1]/", "http://100.64.0.1/", "http://192.168.2.3/",
        ] {
            assert!(checked(Url::parse(u).unwrap()).is_err(), "{u}");
        }
        assert_eq!(checked(Url::parse("https://example.org:443/docs#top").unwrap())
            .unwrap().as_str(), "https://example.org/docs");
        assert!(public_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn snippets_and_following_are_independent() -> Result<()> {
        let url = Url::parse("https://example.org/")?;
        let page = html_page(&url, r#"<html lang="ar-IQ"><head><title>Title</title></head>
            <body><nav>menu</nav><main>hello <script>script</script><i hidden>secret</i>
            <b data-nosnippet>excluded</b>world</main><a href="/two">next</a>
            <a rel="nofollow" href="/three">other</a></body></html>"#,
            "SkimBot", Restrictions::default())?;
        let doc = page.doc.unwrap();
        assert_eq!(doc.text, "hello world");
        assert_eq!(doc.lang, "ar");
        assert_eq!(page.links, vec!["https://example.org/two"]);
        let page = html_page(&url, "<meta name=robots content=noindex><a href='/next'>go</a>",
            "SkimBot", Restrictions::default())?;
        assert!(page.doc.is_none());
        assert_eq!(page.links.len(), 1);
        let mut tags = Restrictions::default();
        tags.apply("SkimBot: none");
        let page = html_page(&url, "<a href='/next'>go</a>", "SkimBot", tags)?;
        assert!(page.doc.is_none() && page.links.is_empty());
        Ok(())
    }

    #[test]
    fn limits_decoded_input_and_parses_retry_after() {
        assert!(bounded(&b"abcd"[..], 3).is_err());
        assert_eq!(bounded(&b"abc"[..], 3).unwrap(), b"abc");
        assert_eq!(retry_seconds("120"), 120);
        assert_eq!(retry_seconds("n/a"), 60);
        assert_eq!(retry_seconds("Sun, 06 Nov 1994 08:49:37 GMT"), 0);
    }

    #[test]
    fn frontier_survives_reopen_and_obeys_blocks_and_host_gates() -> Result<()> {
        let dir = tempfile::tempdir()?;
        {
            let mut s = Store::open(dir.path(), None)?;
            s.block("https://example.org/banned")?;
            let urls = ["https://example.org/one#frag", "https://example.org/one",
                        "https://example.org/banned", "https://example.org/two",
                        "https://example.net/", "https://example.com/"].map(str::to_owned);
            assert_eq!(seed_urls(&s.db, &urls, 3)?, 3);
            assert_eq!(seed_urls(&s.db, &urls, 3)?, 0);
            assert_eq!(queue_len(&s.db)?, 3);
            assert_eq!(ready(&s.db, 10)?.len(), 2);
            let mut net = Network::default();
            net.defer("https://example.org", millis() + 60_000);
            save_gates(&mut net, &s.db)?;
        }
        let s = Store::open(dir.path(), None)?;
        let jobs = ready(&s.db, 10)?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].url, "https://example.net/");
        Ok(())
    }

    fn session_options() -> Crawl {
        Crawl {
            urls: vec![], limit: 8, workers: 256, delay_ms: 2000,
            user_agent: "SkimBot/0.1".into(), max_queue: 10, refresh_hours: 24, max_depth: 4,
            render_socket: None, render_workers: 1, news_refresh_minutes: 0,
        }
    }

    #[test]
    fn paced_poll_drains_withdrawals_without_admitting_new_origins() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        cfg.workers = 2;
        cfg.urls = vec!["https://a.example/".into(), "https://b.example/".into()];
        let mut session = Session::new(&mut s, &cfg)?;
        // Leave an eligible second origin and one unused worker slot.
        let job = ready(&s.db, 1)?.pop().unwrap();
        session.pool.pending.insert(job.origin.clone());
        assert!(session.pool.report.send((job, Ok((Change::Remove, vec![])))).is_ok());
        assert!(session.has_in_flight());
        let mut drained = session.pool.poll(&session.net, &s.db, 2, false)?;
        assert_eq!(drained.len(), 1);
        assert!(matches!(drained.pop().unwrap().1?, (Change::Remove, _)));
        assert!(!session.has_in_flight());
        assert_eq!(session.pool.workers, 0);
        Ok(())
    }

    #[test]
    fn ready_batch_commits_or_leaves_all_jobs_pending() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        cfg.workers = 8;
        cfg.limit = 8;
        cfg.urls = (0..8).map(|i| format!("https://s{i}.example/story")).collect();
        let mut session = Session::new(&mut s, &cfg)?;
        let submit = |session: &mut Session, db: &Connection| -> Result<()> {
            let jobs = ready(db, 8)?;
            assert_eq!(jobs.len(), 8);
            for job in jobs {
                session.pool.pending.insert(job.origin.clone());
                let doc = Document {
                    url: job.url.clone(), text: format!("Story at {}", job.url),
                    ..Default::default()
                };
                let page = Page { doc: Some(doc), ..Page::default() };
                let fetched = Ok((Change::Page(page, Some("tag".into()), None), vec![]));
                assert!(session.pool.report.send((job, fetched)).is_ok());
            }
            Ok(())
        };
        s.db.execute_batch("CREATE TRIGGER fail_live BEFORE INSERT ON docs
            WHEN (SELECT count(*) FROM docs)=3 BEGIN SELECT RAISE(ABORT,'rollback'); END;")?;
        submit(&mut session, &s.db)?;
        assert!(session.step(&mut s, &cfg).is_err());
        assert_eq!(s.stats()?["documents"], 0);
        assert_eq!(ready(&s.db, 8)?.len(), 8);
        s.db.execute_batch("DROP TRIGGER fail_live;")?;
        submit(&mut session, &s.db)?;
        let step = session.step(&mut s, &cfg)?;
        assert_eq!(step["indexed"], 8);
        assert!(ready(&s.db, 8)?.is_empty());
        s.db.execute("UPDATE skim_queue SET due=1", [])?;
        for job in ready(&s.db, 8)? {
            assert_eq!(job.etag.as_deref(), Some("tag"));
            session.pool.pending.insert(job.origin.clone());
            assert!(session.pool.report.send((job, Ok((Change::Same, vec![])))).is_ok());
        }
        let changes = |db: &Connection| db.query_row(
            "SELECT total_changes()", [], |r| r.get::<_, i64>(0));
        let before = changes(&s.db)?;
        let revisits = session.step(&mut s, &cfg)?;
        assert_eq!(revisits["unchanged"], 8);
        assert_eq!(changes(&s.db)? - before, 8);
        assert_eq!(s.stats()?["documents"], 8);
        assert!(ready(&s.db, 8)?.is_empty());
        s.check()?;
        Ok(())
    }

    #[test]
    fn coalescing_frontier_edits_reduces_wal_frames() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        cfg.max_queue = 64;
        let urls: Vec<_> = (0..32).map(|i| format!("https://s{i}.example/")).collect();
        assert_eq!(seed_urls(&s.db, &urls, cfg.max_queue)?, 32);
        let mut frames = |batch: usize, due: i64| -> Result<i64> {
            s.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
            for chunk in urls.chunks(batch) {
                let mut pending = chunk.iter().map(|url| Schedule {
                    url: url.clone(), depth: 0, hops: 0, due, step: 1,
                    etag: None, modified: None, expendable: false, revalidate: false,
                    target: None, choices: vec![], last_good: 0, feed_stamp: None, dates: Dates::default(),
                }).collect();
                assert_eq!(commit_schedules(&mut s.db, &cfg, true, &mut pending)?, 0);
            }
            Ok(s.db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| r.get(1))?)
        };
        let single = frames(1, now() + 600)?;
        let grouped = frames(COMMIT_PAGES, now() + 1200)?;
        println!("FRONTIER jobs=32 single_frames={single} grouped_frames={grouped}");
        assert!(grouped > 0 && grouped < single);
        Ok(())
    }

    #[test]
    fn learning_breaks_discovery_ties_without_moving_retries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        cfg.workers = 1;
        cfg.limit = 1;
        cfg.urls = (1..=4).map(|i| format!("https://blog.example/story/{i}")).collect();
        let retry = "https://blog.example/story/retry";
        cfg.urls.push(retry.into());
        let mut session = Session::new(&mut s, &cfg)?;
        s.db.execute("UPDATE skim_queue SET due=rowid", [])?;
        let deadline = now() + 86400;
        s.db.execute("UPDATE skim_queue SET due=?1,failures=2 WHERE url=?2", params![deadline, retry])?;
        let wanted = "https://blog.example/story/next";
        let neutral = "https://blog.example/other/next";
        session.pool.fetcher = Arc::new(move |_, job, _| {
            let doc = Document {
                url: job.url.clone(), text: format!("Story at {}", job.url), ..Default::default()
            };
            let links = if job.url.ends_with("/4") {
                vec![neutral.into(), retry.into(), wanted.into()]
            } else { vec![] };
            let page = Page { doc: Some(doc), links, response_bytes: 1024, ..Page::default() };
            Ok((Change::Page(page, None, None), vec![]))
        });
        let end = Instant::now() + Duration::from_secs(5);
        let mut indexed = 0;
        while indexed < 4 && Instant::now() < end {
            indexed += session.step(&mut s, &cfg)?["indexed"].as_u64().unwrap();
        }
        assert_eq!(indexed, 4);
        assert_eq!(priority(&Url::parse(wanted)?), priority(&Url::parse(neutral)?));
        assert_eq!(ready(&s.db, 1)?[0].url, wanted);
        let stayed: (i64, i64) = s.db.query_row("SELECT due,failures FROM skim_queue WHERE url=?",
            [retry], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert_eq!(stayed, (deadline, 2));
        Ok(())
    }

    #[test]
    fn fast_origins_commit_and_refill_before_a_slow_fetch_finishes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        cfg.workers = 2;
        cfg.limit = 2;
        cfg.urls = ["https://a.example/slow", "https://a.example/second",
                    "https://b.example/fast", "https://c.example/refill"]
            .map(str::to_owned).to_vec();
        let mut session = Session::new(&mut s, &cfg)?;
        s.db.execute("UPDATE skim_queue SET due=1", [])?;
        let (release, blocked) = mpsc::channel();
        let blocked = Mutex::new(blocked);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let called = calls.clone();
        session.pool.fetcher = Arc::new(move |_, job, _| {
            called.lock().unwrap().push(job.url.clone());
            if job.url.ends_with("/slow") {
                blocked.lock().unwrap().recv_timeout(Duration::from_secs(10))?;
            }
            let doc = Document {
                url: job.url.clone(), text: format!("Article at {}", job.url),
                ..Default::default()
            };
            Ok((Change::Page(Page { doc: Some(doc), ..Page::default() }, None, None), vec![]))
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut indexed = 0;
        while indexed < 2 && Instant::now() < deadline {
            let step = session.step(&mut s, &cfg)?;
            assert!(step["in_flight"].as_u64().unwrap() <= 2);
            indexed += step["indexed"].as_u64().unwrap();
        }
        assert_eq!(indexed, 2);
        assert_eq!(s.stats()?["documents"], 2);
        assert_eq!(session.pool.workers, 2);
        assert_eq!(session.pool.pending.len(), 1);
        assert!(session.pool.pending.contains("https://a.example"));
        // Another step while both URLs for a.example remain due must not
        // dispatch the same job or that origin's second URL.
        let step = session.step(&mut s, &cfg)?;
        assert_eq!(step["in_flight"], 1);
        assert_eq!(step["jobs"], 0);
        release.send(())?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while indexed < 4 && Instant::now() < deadline {
            indexed += session.step(&mut s, &cfg)?["indexed"].as_u64().unwrap();
        }
        assert_eq!(indexed, 4);
        assert!(session.pool.pending.is_empty());
        let mut urls = calls.lock().unwrap().clone();
        urls.sort();
        assert_eq!(urls, ["https://a.example/second", "https://a.example/slow",
                          "https://b.example/fast", "https://c.example/refill"]);
        Ok(())
    }

    #[test]
    fn scan_resumes_after_dense_busy_tail_and_wraps_for_new_work() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let s = Store::open(dir.path(), None)?;
        let mut urls: Vec<_> = (0..6).map(|i| format!("https://busy.example/{i}")).collect();
        urls.push("https://ready.example/".into());
        seed_urls(&s.db, &urls, 100)?;
        s.db.execute("UPDATE skim_queue SET due=1", [])?;
        let busy = HashSet::from(["https://busy.example".to_owned()]);
        let mut cursor = None;
        for i in 1..=3 {
            assert!(ready_page(&s.db, 2, &busy, &mut cursor, 2, None)?.is_empty());
            assert_eq!(cursor, Some((1, 0, 2 * i)));
        }
        let tail = ready_page(&s.db, 2, &busy, &mut cursor, 2, None)?;
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].origin, "https://ready.example");
        assert!(cursor.is_none());
        assert_eq!(ready(&s.db, 1)?[0].url, urls[0]);
        Ok(())
    }

    #[test]
    fn idle_steps_preserve_session_and_future_deadlines() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        cfg.urls.push("https://example.org/".to_owned());
        let mut session = Session::new(&mut s, &cfg)?;
        let deadline = now() + 86400;
        s.db.execute("UPDATE skim_queue SET due=?,failures=2", [deadline])?;
        session.net.robots.lock().unwrap().insert("https://example.org".to_owned(),
            (deadline, Arc::new(robots::Rules::default())));
        let changes = |db: &Connection| db.query_row(
            "SELECT total_changes()", [], |r| r.get::<_, i64>(0));
        let before = changes(&s.db)?;
        for _ in 0..3 {
            let status = session.step(&mut s, &cfg)?;
            assert_eq!(status["jobs"], 0);
            assert_eq!(status["in_flight"], 0);
            assert_eq!(session.pool.workers, 0);
            assert_eq!(status["scheduled"], 1);
            assert_eq!(status["queue_full"], false);
        }
        assert_eq!(before, changes(&s.db)?);
        assert_eq!(session.net.robots.lock().unwrap().len(), 1);
        assert_eq!(seed_urls(&s.db, &cfg.urls, cfg.max_queue)?, 0);
        let persisted: (i64, i64) = s.db.query_row(
            "SELECT due,failures FROM skim_queue", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert_eq!(persisted, (deadline, 2));
        cfg.workers = 257;
        assert!(session.step(&mut s, &cfg).is_err());
        Ok(())
    }

    #[test]
    fn bootstrap_slots_are_atomic_and_respect_filters() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let other = Store::open(dir.path(), None)?;
        let input = [
            "file:///secret", "http://127.0.0.1/", "https://user:pass@example.org/",
            "https://example.org/path#part", "https://example.org/path", "https://blocked.example.org/",
        ].map(str::to_owned);
        s.block(&input[5])?;
        {
            let tx = s.db.transaction()?;
            assert_eq!(seed_urls(&tx, &input, 1)?, 1);
            assert_eq!(queue_len(&tx)?, 1);
            tx.rollback()?;
        }
        assert_eq!(queue_len(&s.db)?, 0);
        assert_eq!(seed_urls(&other.db, &input, 10)?, 1);
        // A worker prepared this candidate before the concurrent write.
        let candidate = checked(Url::parse("https://example.net/")?)?;
        assert_eq!(insert_url(&s.db, &candidate, 1, 0, 1, 60)?, 0);
        assert_eq!(queue_len(&s.db)?, 1);
        assert_eq!(ready(&s.db, 1)?[0].url, "https://example.org/path");
        Ok(())
    }

    #[test]
    fn waiting_seed_precedes_sitemap_links_without_resetting_a_live_host() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        cfg.max_queue = 2;
        let source = "https://source.example/map.xml";
        let seed = "https://priority.example/";
        seed_urls(&s.db, &[source.into()], 2)?;
        s.db.execute("INSERT INTO site_seeds(key,url) VALUES(randomblob(16),?)", [seed])?;
        let mut pending = vec![Schedule {
            url: source.into(), depth: 0, hops: 0, due: 4000000000, step: -1, last_good: 0,
            etag: None, modified: None, expendable: false, revalidate: false, target: None,
            feed_stamp: Some(vec![0;17]), dates: Dates::default(), choices: vec![(Url::parse("https://source.example/a")?, 40)],
        }];
        assert_eq!(commit_schedules(&mut s.db, &cfg, true, &mut pending)?, 0);
        assert!(!seeds_waiting(&s.db)?);
        assert_eq!(ready(&s.db, 1)?[0].url, seed);
        assert_eq!(s.db.query_row("SELECT due FROM skim_queue WHERE url=? AND feed_stamp IS NULL",
            [source], |r| r.get::<_,i64>(0))?, 4000000000);
        Ok(())
    }

    #[test]
    fn stale_schedule_yields_to_unseen_candidate_at_capacity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let source = "https://news.example.org/docs/old";
        let blocked = "https://news.example.org/docs/withdrawn";
        let next = "https://news.example.org/docs/new";
        let cfg = session_options();
        assert!(may_rotate(source, 1, 2, &cfg));
        assert!(!may_rotate(source, 1, -1, &cfg));
        s.block(blocked)?;
        s.put(Document { url: source.into(), text: "Existing article.".into(), ..Default::default() })?;
        assert_eq!(seed_urls(&s.db, &[source.to_owned()], 1)?, 1);
        let tx = s.db.transaction()?;
        let skip = discoveries([blocked, source].into_iter().map(str::to_owned), None);
        assert_eq!(rotate_schedule(&tx, source, 2, 1, &skip)?, 0);
        let choices = discoveries([next].into_iter().map(str::to_owned), None);
        assert_eq!(rotate_schedule(&tx, source, 2, 1, &choices)?, 1);
        tx.commit()?;
        assert_eq!(queue_len(&s.db)?, 1);
        assert_eq!(ready(&s.db, 1)?[0].url, next);
        assert_eq!(s.stats()?["documents"], 1);
        Ok(())
    }

    #[test]
    fn thin_pages_can_change_without_a_renderer_and_placeholders_cannot_overwrite() -> Result<()> {
        let base = Url::parse("https://news.example/price")?;
        let load = |text: &str| html_page(&base, &format!("<main>{text}</main><script>x()</script>"),
                                             "SkimBot", Restrictions::default());
        for s in ["a", "ش", "語", "🌞"] {
            assert!(thin(&s.repeat(239)));
            assert!(!thin(&s.repeat(240)));
        }
        let mut p = load("Price change 8%")?;
        assert!(p.candidate && !p.keep_previous(true) && !p.keep_previous(false));
        p.status = render::Status::NoGain;
        assert!(!p.keep_previous(true));
        for status in [render::Status::Failed, render::Status::Busy] {
            p.status = status;
            assert!(p.keep_previous(true));
            assert!(!p.keep_previous(false));
        }
        for shell in ["", "Loading...", "Please wait…", "جاري التحميل"] {
            let mut p = load(shell)?;
            assert!(p.keep_previous(true) && p.keep_previous(false));
            p.rules.exclude = true;
            assert!(!p.keep_previous(true));
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires the isolated worker, run by the render workflow"]
    fn real_browser_to_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let mut cfg = session_options();
        cfg.render_socket = Some("/run/sift-render/worker.sock".into());
        cfg.workers = 1;
        cfg.limit = 1;
        cfg.urls = vec!["https://a.example/news".into(), "https://b.example/native".into()];
        let mut session = Session::new(&mut s, &cfg)?;
        s.db.execute("UPDATE skim_queue SET due=CASE WHEN origin='https://a.example' THEN 1 ELSE 2 END", [])?;
        session.pool.fetcher = Arc::new(|_, job, cfg| {
            let base = Url::parse(&job.url)?;
            let html = if job.url.ends_with("news") {
                r#"<main>Loading</main><script>
                  fetch('/denied').catch(() => {
                    document.querySelector('main').innerHTML =
                      'Astrophysics lectures, summer schedule <a href="/next">details</a>';
                  });
                </script>"#
            } else { "<main>Local static content is already available.</main>" };
            let mut page = html_page(&base, html, bot_name(cfg), Restrictions::default())?;
            if page.candidate {
                let policy = robots::Rules::parse("User-agent: *\nDisallow: /denied\n", bot_name(cfg));
                page.render = Some(Box::new(render::Input {
                    html: html.into(), csp: vec![], policy: Arc::new(policy),
                }));
            }
            Ok((Change::Page(page, None, None), vec![]))
        });
        let mut indexed = 0;
        let mut rendered = 0;
        let end = Instant::now() + Duration::from_secs(20);
        while indexed < 2 && Instant::now() < end {
            let step = session.step(&mut s, &cfg)?;
            assert_eq!(step["stages"]["failed"], 0, "{step}");
            if indexed == 0 && step["indexed"] == 1 {
                assert_eq!(step["render_in_flight"], 1, "a single fetch slot must remain available");
            }
            indexed += step["indexed"].as_u64().unwrap();
            rendered += step["stages"]["rendered"].as_u64().unwrap();
        }
        assert_eq!((indexed, rendered), (2, 1));
        assert!(s.db.prepare("SELECT 1 FROM fts WHERE fts MATCH 'astrophysics'")?.exists([])?);
        assert!(!s.db.prepare("SELECT 1 FROM fts WHERE fts MATCH 'loading'")?.exists([])?);
        assert!(s.db.prepare("SELECT 1 FROM skim_queue WHERE url='https://a.example/next'")?.exists([])?);
        println!("RENDER native refill, broker denial, dynamic DOM, link discovery and FTS passed");
        Ok(())
    }

    #[test]
    #[ignore = "diagnostic benchmark, no timing threshold"]
    fn measure_html_stages() -> Result<()> {
        let base = Url::parse("https://news.example/page")?;
        let full = format!("<main>{}</main><script src='/app.js'></script>",
                           "<p>Example article about solar energy. </p>".repeat(40));
        let state = format!(r#"<main>Loading</main><script id="__NEXT_DATA__" type="application/json">
            {{"props":{{"pageProps":{{"article":{{"body":"{}"}}}}}}}}</script>
            <script src="/app.js"></script>"#, "A bright day. ".repeat(120));
        let mut times = [Duration::ZERO; 3];
        for round in 0..6 {
            for k in 0..3 {
                let i = (round + k) % 3;
                let text = if i == 2 { &state } else { &full };
                let start = Instant::now();
                for _ in 0..500 {
                    let page = extract_html(&base, std::hint::black_box(text), "SkimBot",
                                            Restrictions::default(), i != 0)?;
                    assert_eq!(page.structured, i == 2);
                    assert!(!page.candidate && page.doc.is_some());
                    std::hint::black_box(page);
                }
                times[i] += start.elapsed();
            }
        }
        println!("STAGE 3000 each: native={:.0}/s adaptive-on-rich={:.0}/s structured-shell={:.0}/s",
            3000./times[0].as_secs_f64(), 3000./times[1].as_secs_f64(), 3000./times[2].as_secs_f64());
        Ok(())
    }
}
