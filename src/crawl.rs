//! Skim. A single SQLite writer commits the results of parallel public-web
//! fetches. A job remains pending until commit; a restart may repeat a GET.
//!
//! New URLs receive a bounded priority head start of 0–30 minutes on the
//! existing due-time index. Older work eventually outranks any new discovery.
//! This never advances a retry, an existing recrawl deadline or an origin gate.
//! A parent contributes at most four low-priority trap candidates per fetch.
//! Stored pages start at the configured refresh interval. Each 304 or identical
//! indexed body doubles the next interval, a changed body halves it. The
//! multiplier stays in [1/4, 8]. With the default, that is 42 hours to 56 days.
//! A new base affects future schedules on completion, not pending deadlines.
//!
//! PageRank receives followed hyperlinks from indexable documents, including
//! those at maximum depth. Discovery also considers navigation hints, feeds
//! and sitemaps. Those sources do not confer a ranking vote.
#[path = "robots.rs"]
mod robots;
#[path = "feed.rs"]
mod feed;

use crate::store::{canonical_url, now, Document, Outcome, Store};
use anyhow::{bail, ensure, Context, Result};
use reqwest::{blocking::{Client, Response}, header, redirect::Policy};
use rusqlite::{params, Connection};
use scraper::{ElementRef, Html, Selector};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    net::{IpAddr, ToSocketAddrs},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::{Host, Position, Url};

const MAX_URL: usize = 2048;
const MAX_HTML: u64 = 2 * 1024 * 1024;
const MAX_XML: u64 = 8 * 1024 * 1024;
const MAX_LINKS: usize = 512;
const MAX_XML_LINKS: usize = 10_000;

#[derive(clap::Args, Debug)]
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
    #[arg(long, default_value_t = 6)]
    pub max_depth: u16,
}

pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS skim_queue(
            url TEXT PRIMARY KEY, origin TEXT NOT NULL, depth INTEGER NOT NULL,
            hops INTEGER NOT NULL, due INTEGER NOT NULL, failures INTEGER NOT NULL DEFAULT 0,
            etag TEXT, modified TEXT, refresh_step INTEGER NOT NULL DEFAULT 0);
         CREATE INDEX IF NOT EXISTS skim_due ON skim_queue(due,depth);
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
struct Network {
    gates: Mutex<HashMap<String, i64>>,
    robots: Mutex<HashMap<String, (i64, Arc<robots::Rules>)>>,
    clients: Mutex<HashMap<(String, std::net::SocketAddr), Client>>,
}

impl Network {
    fn reserve(&self, origin: &str, peer: &str, delay: u64) -> Result<()> {
        loop {
            let wait = {
                let mut map = self.gates.lock().unwrap();
                let t = millis();
                let next = map.get(origin).copied().unwrap_or(0)
                    .max(map.get(peer).copied().unwrap_or(0));
                if next <= t {
                    map.insert(origin.into(), t.saturating_add(delay.min(i64::MAX as u64) as i64));
                    map.insert(peer.into(), t + 1000);
                    return Ok(());
                }
                next - t
            };
            ensure!(wait <= 30_000, "host deferred");
            thread::sleep(Duration::from_millis(wait as u64));
        }
    }

    fn defer(&self, key: &str, until: i64) {
        let mut map = self.gates.lock().unwrap();
        let value = map.entry(key.to_owned()).or_default();
        *value = (*value).max(until);
    }

    fn get(&self, u: &Url, cfg: &Crawl, delay: u64, job: Option<&Job>) -> Result<Response> {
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
        let mut req = client.get(u.clone()).header(header::ACCEPT,
            "text/html, application/xhtml+xml, text/plain, application/xml, text/xml, application/rss+xml, application/atom+xml");
        if let Some(j) = job {
            if let Some(val) = &j.etag {
                req = req.header(header::IF_NONE_MATCH, val.as_str());
            } else if let Some(val) = &j.modified {
                req = req.header(header::IF_MODIFIED_SINCE, val.as_str());
            }
        }
        let origin = u.origin().ascii_serialization();
        let ip = addr.ip().to_string();
        self.reserve(&origin, &ip, delay.max(cfg.delay_ms))?;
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

#[derive(Default)]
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

fn html_page(base: &Url, text: &str, token: &str, mut rules: Restrictions) -> Result<Page> {
    // scraper is a DOM parser, so bound both decoded bytes and markup density.
    ensure!(text.bytes().filter(|b| *b == b'<').count() <= 45_000, "excess markup");
    let html = Html::parse_document(text);
    let select = |s: &str| Selector::parse(s).expect("static selector");
    let mut description = String::new();
    let mut alt_title = String::new();
    let mut alt_description = String::new();
    for el in html.select(&select("meta[content]")) {
        let name = el.value().attr("name").unwrap_or("").trim();
        let property = el.value().attr("property").unwrap_or("").trim();
        let value = el.value().attr("content").unwrap_or("");
        if name.eq_ignore_ascii_case("robots") || name.eq_ignore_ascii_case(token) {
            rules.apply(value);
        } else if name.eq_ignore_ascii_case("description") && description.is_empty() {
            description = metadata(value, 1024);
        } else if property.eq_ignore_ascii_case("og:title") && alt_title.is_empty() {
            alt_title = metadata(value, 512);
        } else if property.eq_ignore_ascii_case("og:description") && alt_description.is_empty() {
            alt_description = metadata(value, 1024);
        }
    }
    if description.is_empty() { description = alt_description; }
    let mut page = Page::default();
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
                if u != *base && seen.insert(u.clone()) {
                    if !hint && !rules.exclude { outgoing.push(u.to_string()); }
                    page.links.push(u.into());
                }
            }
            if page.links.len() >= MAX_LINKS { break; }
        }
    }
    if rules.exclude { return Ok(page); }

    let title = html.select(&select("head title")).next()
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
    if !body.is_empty() {
        page.doc = Some(Document { url: base.to_string(), title, text: body, description, lang,
            links: outgoing, timestamp: now(), ..Default::default() });
    }
    Ok(page)
}

fn parse_body(u: &Url, res: Response, bot: &str, rules: Restrictions) -> Result<Page> {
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
        return Ok(Page { doc: None, links: feed::discover(std::str::from_utf8(&body)?, u)? });
    }
    if !matches!(mime.as_str(), "text/html" | "application/xhtml+xml" | "text/plain") {
        return Ok(Page::default());
    }
    let body = bounded(res, MAX_HTML)?;
    let text = String::from_utf8_lossy(&body);
    ensure!(text.len() as u64 <= MAX_HTML, "converted body too large");
    if mime == "text/plain" {
        return Ok(Page { doc: (!rules.exclude && !text.trim().is_empty()).then(|| Document {
            url: u.to_string(), title: u.to_string(), text: text.into_owned(),
            timestamp: now(), ..Default::default()
        }), links: vec![] });
    }
    let page = html_page(u, &text, bot, rules)?;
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
    url: String,
    depth: u16,
    hops: u8,
    failures: u8,
    etag: Option<String>,
    modified: Option<String>,
    digest: Option<Vec<u8>>,
    refresh_step: i64,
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
            let page = match parse_body(&u, res, bot_name(cfg), rules) {
                Err(_) if exclude => return Ok((Change::Remove, maps)),
                result => result?,
            };
            Change::Page(page, tag, modified)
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
    let mut pairs = 0;
    for (k, v) in u.query_pairs() {
        pairs += 1;
        let k = k.to_ascii_lowercase();
        if matches!(k.as_str(), "sort" | "sid" | "session" | "sessionid" | "filter" | "calendar"
            | "fbclid" | "gclid") || k.starts_with("utm_")
            || (k == "page" && v.parse::<u64>().unwrap_or(0) > 100)
        { points -= 30; break; }
    }
    if pairs > 3 { points -= 20; }
    points.clamp(0, 60)
}

fn discoveries(links: impl Iterator<Item = String>) -> Vec<(Url, i64)> {
    let mut ranked: Vec<_> = links.filter_map(|raw| {
        let u = checked(Url::parse(&raw).ok()?).ok()?;
        let score = priority(&u);
        // Stable sampling prevents the first calendar links monopolizing the
        // exploration slots and is reproducible across restarts.
        let sample = if score < 20 { *blake3::hash(raw.as_bytes()).as_bytes() } else { [0; 32] };
        Some((std::cmp::Reverse(score), sample, u))
    }).collect();
    ranked.sort_by_key(|v| (v.0, v.1));
    let mut probes = 0;
    ranked.into_iter().filter_map(|(std::cmp::Reverse(score), _, u)| {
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

fn queue_len(db: &Connection) -> Result<usize> {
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

// On a full frontier, rotate an unproductive schedule only when its
// replacement is both unseen and eligible. Keep the indexed page and all
// unrelated deadlines. The caller already holds the SQLite write lock.
fn rotate_schedule(db: &Connection, source: &str, depth: u16, max_queue: usize,
                   choices: &[(Url, i64)]) -> Result<usize> {
    let mut eligible = db.prepare_cached(
        "SELECT NOT EXISTS (SELECT 1 FROM blocked WHERE url=?1)
            AND NOT EXISTS (SELECT 1 FROM skim_queue WHERE url=?1)
            AND NOT EXISTS (SELECT 1 FROM docs WHERE url=?1)"
    )?;
    for (u, score) in choices.iter().take(32) {
        if *score < 25 || !eligible.query_row([u.as_str()], |r| r.get::<_, bool>(0))? {
            continue;
        }
        if db.execute("DELETE FROM skim_queue WHERE url=?1", [source])? == 0 {
            break;
        }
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

fn ready(db: &Connection, n: usize) -> Result<Vec<Job>> {
    let mut query = db.prepare_cached(
        "SELECT q.url,q.depth,q.hops,q.failures,q.etag,q.modified,q.origin,
             (SELECT d.digest FROM docs d WHERE d.url=q.url),q.refresh_step
         FROM skim_queue q LEFT JOIN skim_gate h ON h.k=q.origin
         WHERE q.due<=?1 AND coalesce(h.until_ms,0)<=?2
         ORDER BY q.due,q.depth"
    )?;
    let mut rows = query.query(params![now(), millis()])?;
    let mut origins = HashSet::new();
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        if !origins.insert(row.get::<_, String>(6)?) { continue; }
        // Re-fetch the full body after index eviction, even if the server
        // still considers the last representation current.
        let digest: Option<Vec<u8>> = row.get(7)?;
        let exists = digest.is_some();
        out.push(Job {
            url: row.get(0)?, depth: row.get(1)?, hops: row.get(2)?, failures: row.get(3)?,
            etag: if exists { row.get(4)? } else { None },
            modified: if exists { row.get(5)? } else { None },
            digest, refresh_step: row.get(8)?,
        });
        if out.len() >= n { break; }
    }
    Ok(out)
}

fn restore_gates(db: &Connection) -> Result<Network> {
    let mut network = Network::default();
    db.execute("DELETE FROM skim_gate WHERE until_ms<=?1", [millis()])?;
    let mut stmt = db.prepare("SELECT k,until_ms FROM skim_gate")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        network.gates.get_mut().unwrap().insert(row.get(0)?, row.get(1)?);
    }
    Ok(network)
}

fn save_gates(net: &mut Network, db: &Connection) -> Result<()> {
    let tx = db.unchecked_transaction()?;
    let t = millis();
    tx.execute("DELETE FROM skim_gate WHERE until_ms<=?1", [t])?;
    let gates = net.gates.get_mut().unwrap();
    gates.retain(|_, until| *until > t);
    {
        let mut upsert = tx.prepare_cached(
            "INSERT INTO skim_gate VALUES (?1,?2) ON CONFLICT(k) DO UPDATE
             SET until_ms=excluded.until_ms WHERE excluded.until_ms > skim_gate.until_ms"
        )?;
        for (k, until) in gates.iter() {
            upsert.execute(params![k, until])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn validate(cfg: &Crawl) -> Result<()> {
    ensure!((1..=256).contains(&cfg.workers), "workers must be 1..=256");
    ensure!((1000..=30000).contains(&cfg.delay_ms), "delay-ms must be 1000..=30000");
    ensure!(cfg.refresh_hours > 0 && cfg.max_queue > 0, "refresh-hours and max-queue must be positive");
    ensure!(i64::try_from(cfg.max_queue).is_ok(), "max-queue too large");
    ensure!(!bot_name(cfg).is_empty() && bot_name(cfg).bytes()
        .all(|c| c.is_ascii_alphabetic() || c == b'_' || c == b'-')
        && header::HeaderValue::from_str(&cfg.user_agent).is_ok(), "invalid crawler identity");
    Ok(())
}

/// A persistent session owns its robots policies, address-pinned connection
/// cache and host/IP gates. A crawler identity change requires a fresh session.
pub struct Session {
    net: Network,
    user_agent: String,
    dir: std::path::PathBuf,
}

impl Session {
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
        tx.commit()?;
        Ok(Self { net, user_agent: cfg.user_agent.clone(), dir: store.dir.clone() })
    }

    /// Process ready work up to the current limit. The caller handles idle
    /// waiting, status reporting and scheduling the next iteration.
    pub fn step(&mut self, store: &mut Store, cfg: &Crawl) -> Result<serde_json::Value> {
        validate(cfg)?;
        ensure!(self.user_agent == cfg.user_agent && self.dir == store.dir,
            "crawler session changed identity or data directory");
        process(&mut self.net, store, cfg, true)
    }
}

/// Run one bounded foreground crawl. Brief gaps between origins are allowed
/// here so a single-domain invocation can follow multiple pages.
pub fn run(store: &mut Store, cfg: &Crawl) -> Result<serde_json::Value> {
    let mut session = Session::new(store, cfg)?;
    process(&mut session.net, store, cfg, false)
}

fn process(net: &mut Network, store: &mut Store, cfg: &Crawl, continuous: bool)
    -> Result<serde_json::Value>
{
    let (mut jobs, mut indexed, mut updated, mut duplicates, mut unchanged, mut removed, mut failed)
        = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
    let (mut retired, mut refused) = (0usize, 0usize);
    let mut full = false;
    while jobs < cfg.limit && !full {
        let batch = ready(&store.db, cfg.workers.min(cfg.limit - jobs))?;
        if batch.is_empty() {
            if continuous { break; }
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
        let network: &Network = net;
        let results = thread::scope(|scope| {
            let handles: Vec<_> = batch.iter()
                .map(|j| thread::Builder::new().spawn_scoped(scope, move || fetch(network, j, cfg)))
                .collect();
            handles.into_iter().map(|h| match h {
                Ok(h) => h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("fetch panic"))),
                Err(e) => Err(anyhow::anyhow!("worker unavailable: {e}")),
            }).collect::<Vec<_>>()
        });
        save_gates(net, &store.db)?;
        jobs += batch.len();
        for (j, result) in batch.into_iter().zip(results) {
            let (change, maps) = match result {
                Ok(result) => result,
                Err(e) => {
                    failed += 1;
                    eprintln!("Skim fetch deferred: {e}");
                    // Do not hold capacity forever for never-indexed URLs
                    // which have already exhausted several backoff intervals.
                    if continuous && j.failures >= 3 && j.digest.is_none()
                        && store.db.execute(
                            "DELETE FROM skim_queue WHERE url=?1
                             AND NOT EXISTS (SELECT 1 FROM docs WHERE url=?1)
                             AND (SELECT n_queue FROM live_counts WHERE id=1)>=?2",
                            params![j.url, (cfg.max_queue - cfg.max_queue / 10) as i64],
                        )? > 0
                    {
                        retired += 1;
                        continue;
                    }
                    let delay = 60_i64 << j.failures.min(10);
                    store.db.execute(
                        "UPDATE skim_queue SET due=?1,failures=min(10,failures+1) WHERE url=?2",
                        params![now() + delay, j.url],
                    )?;
                    continue;
                }
            };
            let (mut etag, mut modified) = (None, None);
            let mut links = Vec::new();
            let mut target = None;
            let mut purge = false;
            let mut changed = None;
            let mut expendable = matches!(&change, Change::Remove | Change::Redirect(_));
            let revalidate = matches!(&change, Change::Revalidate);
            match change {
                Change::Same => {
                    changed = Some(false);
                    unchanged += 1;
                    etag = j.etag;
                    modified = j.modified;
                }
                Change::Remove | Change::Revalidate => purge = true,
                Change::Redirect(url) => { purge = true; target = Some(url); }
                Change::Page(page, tag, date) => {
                    links = page.links;
                    if let Some(doc) = page.doc {
                        let outcome = if continuous {
                            store.admit_batch(vec![doc])?[0]
                        } else {
                            store.put(doc)?
                        };
                        match outcome {
                            Outcome::Indexed => indexed += 1,
                            Outcome::Updated => {
                                updated += 1;
                                if let Some(old) = &j.digest {
                                    changed = Some(store.db.query_row(
                                        "SELECT digest<>?1 FROM docs WHERE url=?2",
                                        params![old, j.url], |r| r.get::<_, bool>(0),
                                    )?);
                                }
                            }
                            Outcome::Duplicate => { duplicates += 1; expendable = true; }
                            Outcome::Blocked => purge = true,
                            Outcome::Full if continuous => { refused += 1; expendable = true; }
                            Outcome::Full => { full = true; break; }
                        }
                        // Only send validators for a representation actually
                        // committed. A rejected update may leave its old body.
                        if matches!(outcome, Outcome::Indexed | Outcome::Updated) {
                            etag = tag;
                            modified = date;
                        }
                    } else { purge = true; }
                }
            }
            if purge && store.remove(&j.url)? { removed += 1; }
            let (step, delay) = next_refresh(cfg.refresh_hours, j.refresh_step, changed);
            let due = if revalidate { now() } else { now() + delay };
            // Parse outside the transaction. New seeds may arrive while
            // fetching, so calculate remaining space under the write lock.
            let choices = if j.depth < cfg.max_depth {
                discoveries(maps.into_iter().chain(links))
            } else { Vec::new() };
            let tx = store.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let scheduled = tx.execute(
                "UPDATE skim_queue SET due=?1,etag=?2,modified=?3,failures=0,refresh_step=?4 WHERE url=?5",
                params![due, etag, modified, step, j.url],
            )?;
            if scheduled == 0 { tx.commit()?; continue; }
            let count = queue_len(&tx)?;
            let mut room = cfg.max_queue.saturating_sub(count);
            if continuous && expendable && count >= cfg.max_queue - cfg.max_queue / 10 {
                retired += tx.execute("DELETE FROM skim_queue WHERE url=?1", [&j.url])?;
                room = cfg.max_queue.saturating_sub(queue_len(&tx)?);
            }
            if let Some(url) = target {
                let u = checked(Url::parse(&url)?)?;
                room -= insert_url(&tx, &u, j.depth, j.hops + 1, cfg.max_queue, 60)?;
            }
            // A selected schedule may yield its slot to new content without
            // losing the indexed document or changing another URL's retry.
            if continuous && count == cfg.max_queue && room == 0 && !expendable
                && !choices.is_empty() && !revalidate && may_rotate(&j.url, j.depth, step, cfg)
            {
                retired += rotate_schedule(&tx, &j.url, j.depth + 1, cfg.max_queue, &choices)?;
            }
            for (u, score) in choices {
                if room == 0 { break; }
                room -= insert_url(&tx, &u, j.depth + 1, 0, cfg.max_queue, score)?;
            }
            tx.commit()?;
        }
    }
    let scheduled = queue_len(&store.db)?;
    Ok(serde_json::json!({
        "jobs": jobs, "indexed": indexed, "updated": updated, "duplicates": duplicates,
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
    fn discovery_prior_limits_traps_and_preserves_actual_urls() {
        let input = (0..25).map(|i| format!("https://example.org/calendar?day={i}"))
            .chain(["https://example.org/docs/install", "https://example.org/view?id=4&id=9",
                "https://127.0.0.1/private"].into_iter().map(str::to_owned));
        let ranked = discoveries(input);
        assert_eq!(ranked.len(), 6);
        assert_eq!(ranked[0].0.path(), "/docs/install");
        assert_eq!(ranked[1].0.query(), Some("id=4&id=9"));
        assert_eq!(ranked.iter().filter(|(_, s)| *s < 20).count(), 4);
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
        let persisted: i64 = db.query_row("SELECT refresh_step FROM skim_queue", [], |r| r.get(0))?;
        assert_eq!(persisted, 2);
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
        }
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
        let skip = discoveries([blocked, source].into_iter().map(str::to_owned));
        assert_eq!(rotate_schedule(&tx, source, 2, 1, &skip)?, 0);
        let choices = discoveries([next].into_iter().map(str::to_owned));
        assert_eq!(rotate_schedule(&tx, source, 2, 1, &choices)?, 1);
        tx.commit()?;
        assert_eq!(queue_len(&s.db)?, 1);
        assert_eq!(ready(&s.db, 1)?[0].url, next);
        assert_eq!(s.stats()?["documents"], 1);
        Ok(())
    }
}
