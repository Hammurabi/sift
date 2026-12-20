//! Polite crawling of approved sites only. One request at a time per site.

use crate::{embed::Embedder, html, net, robots::Rules, sources::Sources, store::{now, Ready, Writer}};
use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use std::{collections::{BTreeMap, HashMap, VecDeque}, io::Read, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering::Relaxed}, mpsc, Arc, Mutex}, time::{Duration, Instant}};
use url::Url;

const HOME: i64 = 0;
const FEED: i64 = 1;
const MAP: i64 = 2;
const PAGE: i64 = 3;
const DAY: i64 = 86_400;
const AGENT: &str = "SkimBot";

pub struct Config { pub dir: PathBuf, pub agent: String, pub workers: usize, pub delay: Duration, pub max_bytes: u64, pub min_free: u64, pub limit: usize }

#[derive(Default, Clone, Serialize)]
pub struct Progress {
    pub state: String, pub started: i64, pub fetched: u64, pub indexed: u64, pub unchanged: u64, pub duplicates: u64, pub disallowed: u64, pub failed: u64,
    pub failures: BTreeMap<String, u64>, pub sites_paused: usize, pub sites: usize, pub active: usize, pub disk_bytes: u64,
}
pub type Shared = Arc<Mutex<Progress>>;

#[derive(Clone)]
struct Job { id: i64, url: String, site: usize, kind: i64, depth: i64, fails: i64, same: i64, hash: i64, etag: Option<String>, modified: Option<String>, page: Option<i64> }

struct Link { url: String, kind: i64, depth: i64, age: i64 }

enum Outcome {
    Page(Box<Ready>, Vec<Link>),
    /// Entry points, and pages that may not be indexed themselves.
    Links(Vec<Link>),
    Same,
    Gone,
    Disallowed,
    Wait(i64, String),
    Failed(&'static str, String),
    /// The whole site is unreachable or refusing us.
    SiteFailed(&'static str, String),
}
struct Done { job: Job, outcome: Outcome, etag: Option<String>, modified: Option<String>, delay: Duration }

struct Net { client: reqwest::Client, sources: Arc<Sources>, model: Arc<Embedder>, robots: Mutex<HashMap<String, (i64, Arc<Rules>)>>, agent: String, delay: Duration }

/// One spelling per page, without tracking parameters.
fn tidy(mut u: Url) -> Url {
    u.set_fragment(None);
    if let Some(q) = u.query() {
        let keep: Vec<_> = q.split('&').filter(|p| { let k = p.split('=').next().unwrap_or(""); !(k.is_empty() || k.starts_with("utm_") || matches!(k, "fbclid" | "gclid" | "ref" | "sessionid" | "PHPSESSID" | "share" | "replytocom")) }).collect();
        let q = keep.join("&");
        u.set_query((!q.is_empty()).then_some(q.as_str()));
    }
    u
}

fn looks_like_page(u: &Url) -> bool {
    let last = u.path().rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    let ext = last.rsplit_once('.').map_or("", |x| x.1);
    u.query().is_none_or(|q| q.len() < 120) && !matches!(ext, "jpg" | "jpeg" | "png" | "gif" | "webp" | "svg" | "ico" | "css" | "js" | "json" | "pdf" | "zip" | "gz" | "tar" | "rar" | "7z" | "exe" | "dmg" | "mp3" | "mp4" | "m4a" | "avi" | "mov" | "webm" | "wav" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "epub" | "woff" | "woff2" | "ttf" | "csv")
        && !["/login", "/signin", "/signup", "/register", "/cart", "/checkout", "/search", "/wp-admin", "/cdn-cgi"].iter().any(|p| u.path().to_ascii_lowercase().contains(p))
}

impl Net {
    async fn rules(&self, u: &Url) -> Result<Arc<Rules>, Outcome> {
        let origin = u.origin().ascii_serialization();
        if let Some((until, r)) = self.robots.lock().unwrap().get(&origin) { if *until > now() { return Ok(r.clone()); } }
        let mut at = u.join("/robots.txt").map_err(|e| Outcome::Failed("other", e.to_string()))?;
        let mut rules = Rules::default();
        for _ in 0..5 {
            let b = net::get(&self.client, &at, None, None).await.map_err(|e| { let (a, b) = net::reason(&e); Outcome::SiteFailed(a, b) })?;
            match b.status {
                // A web page here parses to no rules, which allows crawling.
                200 => { rules = Rules::parse(&String::from_utf8_lossy(&b.data[..b.data.len().min(512 << 10)]), AGENT); break; }
                429 | 503 => return Err(Outcome::Wait(b.retry, format!("robots.txt answered {}", b.status))),
                500.. => return Err(Outcome::SiteFailed("server error", format!("robots.txt answered {}", b.status))),
                _ => match b.location { Some(l) if matches!(l.scheme(), "http" | "https") => at = l, _ => break },
            }
        }
        let rules = Arc::new(rules);
        let mut cache = self.robots.lock().unwrap();
        if cache.len() > 20_000 { cache.clear(); }
        cache.insert(origin, (now() + DAY, rules.clone()));
        Ok(rules)
    }

    async fn run(self: Arc<Self>, job: Job) -> Done {
        let mut done = Done { outcome: Outcome::Gone, etag: None, modified: None, delay: self.delay, job };
        done.outcome = match self.fetch(&done.job).await {
            Ok((outcome, etag, modified, delay)) => { (done.etag, done.modified, done.delay) = (etag, modified, delay); outcome }
            Err(o) => o,
        };
        done
    }

    #[allow(clippy::type_complexity)]
    async fn fetch(self: &Arc<Self>, job: &Job) -> Result<(Outcome, Option<String>, Option<String>, Duration), Outcome> {
        let mut u = Url::parse(&job.url).map_err(|e| Outcome::Failed("other", e.to_string()))?;
        for hop in 0..6 {
            if hop > 0 { tokio::time::sleep(self.delay).await; }
            if self.sources.find(&u).is_none_or(|i| !self.sources.sites[i].crawlable()) { return Ok((Outcome::Links(vec![]), None, None, self.delay)); }
            let rules = self.rules(&u).await?;
            let delay = self.delay.max(Duration::from_millis(rules.delay_ms.min(30_000)));
            let path = &u[url::Position::BeforePath..url::Position::AfterQuery];
            if !rules.allows(path) { return Ok((Outcome::Disallowed, None, None, delay)); }
            let b = match net::get(&self.client, &u, job.etag.as_deref(), job.modified.as_deref()).await {
                Ok(b) => b,
                Err(e) => { let (a, b) = net::reason(&e); return Err(if matches!(a, "too large" | "other") { Outcome::Failed(a, b) } else { Outcome::SiteFailed(a, b) }) }
            };
            match b.status {
                200 => {
                    let (net, job, sitemaps) = (self.clone(), job.clone(), if job.kind == HOME { rules.sitemaps.clone() } else { vec![] });
                    let (etag, modified) = (b.etag.clone(), b.modified.clone());
                    let outcome = tokio::task::spawn_blocking(move || net.read(&job, u, b, sitemaps)).await
                        .unwrap_or_else(|e| Outcome::Failed("other", e.to_string()));
                    return Ok((outcome, etag, modified, delay));
                }
                304 => return Ok((Outcome::Same, job.etag.clone(), job.modified.clone(), delay)),
                404 | 410 => return Ok((Outcome::Gone, None, None, delay)),
                429 | 503 => return Err(Outcome::Wait(b.retry, format!("answered {}", b.status))),
                401 | 403 => return Err(Outcome::SiteFailed("blocked", format!("answered {}", b.status))),
                202 | 406 => return Err(Outcome::Failed("blocked", format!("answered {}", b.status))),
                s => match b.location { Some(l) => u = tidy(l), None => return Err(Outcome::Failed("server error", format!("answered {s}"))) },
            }
        }
        Err(Outcome::Failed("other", "too many redirects".into()))
    }

    fn read(&self, job: &Job, u: Url, b: net::Body, sitemaps: Vec<String>) -> Outcome {
        let site = &self.sources.sites[job.site];
        let ours = |x: &Url| self.sources.find(x).filter(|&i| self.sources.sites[i].crawlable());
        let mut data = b.data;
        if data.starts_with(&[0x1f, 0x8b]) {
            let mut out = Vec::new();
            if GzDecoder::new(&data[..]).take(50 << 20).read_to_end(&mut out).is_err() { return Outcome::Failed("other", "damaged gzip".into()); }
            data = out;
        }
        let text = html::decode(&data, &b.kind);
        if job.kind == FEED || job.kind == MAP {
            let index = text.contains("<sitemapindex");
            let mut list = html::entries(&text);
            list.sort_by(|a, b| b.1.cmp(&a.1));
            let news_only = site.method == "rss";
            let links = list.into_iter().take(50_000).enumerate().filter_map(|(age, (raw, _))| {
                let x = tidy(Url::parse(&raw).ok()?);
                ours(&x)?;
                if index { return (age < 200 && job.depth < 3 && (!news_only || x.path().contains("news"))).then(|| Link { url: x.into(), kind: MAP, depth: job.depth + 1, age: age as i64 }); }
                looks_like_page(&x).then(|| Link { url: x.into(), kind: PAGE, depth: 1, age: age as i64 })
            }).collect();
            return Outcome::Links(links);
        }
        let kind = b.kind.to_ascii_lowercase();
        if !(kind.is_empty() || kind.contains("html") || kind.contains("text/plain")) { return Outcome::Links(vec![]); }
        let page = html::parse(&u, &text);
        let mut links: Vec<Link> = Vec::new();
        if job.kind == HOME {
            links.extend(page.feeds.iter().filter(|x| ours(x).is_some()).map(|x| Link { url: x.to_string(), kind: FEED, depth: 1, age: 0 }));
            let maps: Vec<_> = sitemaps.iter().filter_map(|s| Url::parse(s).ok()).filter(|x| ours(x) == Some(job.site)).collect();
            let wanted: Vec<_> = maps.iter().filter(|x| site.method != "rss" || x.as_str().contains("news")).collect();
            links.extend(wanted.iter().take(50).map(|x| Link { url: x.to_string(), kind: MAP, depth: 1, age: 0 }));
            if wanted.is_empty() && site.method == "sitemap" && site.path.is_empty() {
                if let Ok(x) = u.join("/sitemap.xml") { links.push(Link { url: x.into(), kind: MAP, depth: 1, age: 0 }); }
            }
        }
        if job.depth < 6 {
            links.extend(page.links.iter().cloned().map(tidy).filter(|x| ours(x).is_some() && looks_like_page(x))
                .map(|x| Link { url: x.into(), kind: PAGE, depth: job.depth + 1, age: 0 }));
        }
        let size: usize = page.passages.iter().skip(1).map(|p| p.text.len()).sum();
        if page.noindex || b.noindex || size < 200 { return Outcome::Links(links); }
        // Trust a canonical address unless it collapses everything onto the home page.
        let url = page.canonical.filter(|c| ours(c) == ours(&u) && (c.path() != "/" || u.path() == "/")).map(tidy).unwrap_or(u);
        let lang = if page.lang.is_empty() { site.lang.clone() } else { page.lang };
        let ready = Ready::new(&self.model, url.into(), page.title, site.name.clone(), lang, page.published, site.trust, page.passages);
        Outcome::Page(Box::new(ready), links)
    }
}

#[derive(Default)]
struct Lane { busy: bool, next: Option<Instant>, fails: u32, ready: VecDeque<Job>, empty_until: Option<Instant>, queued: usize }

fn size_of(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map(|d| d.flatten().map(|e| match e.metadata() { Ok(m) if m.is_dir() => size_of(&e.path()), Ok(m) => m.len(), _ => 0 }).sum()).unwrap_or(0)
}

pub fn run(cfg: Config, sources: Arc<Sources>, model: Arc<Embedder>, mut w: Writer, rt: tokio::runtime::Handle, progress: Shared, stop: Arc<AtomicBool>) -> Result<()> {
    let net = Arc::new(Net { client: net::client(&cfg.agent)?, sources: sources.clone(), model, robots: Mutex::default(), agent: cfg.agent.clone(), delay: cfg.delay });
    eprintln!("Crawling as {}", net.agent);
    let mut lanes: Vec<Lane> = sources.sites.iter().map(|_| Lane::default()).collect();
    let names: HashMap<&str, usize> = sources.sites.iter().enumerate().map(|(i, s)| (s.name.as_str(), i)).collect();
    {
        let mut q = w.db.prepare("SELECT site,count(*) FROM queue WHERE kind=3 GROUP BY site")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?)))?;
        for row in rows { let (s, n) = row?; if let Some(&i) = names.get(s.as_str()) { lanes[i].queued = n; } }
    }
    for s in sources.sites.iter().filter(|s| s.crawlable()) {
        w.db.execute("INSERT OR IGNORE INTO queue(url,site,kind,depth,due) VALUES(?,?,0,0,0)", params![s.home(), s.name])?;
    }
    w.commit()?;
    {
        let mut p = progress.lock().unwrap();
        (p.state, p.started, p.sites) = ("running".into(), now(), sources.sites.iter().filter(|s| s.crawlable()).count());
        p.disk_bytes = size_of(&cfg.dir);
    }
    let (tx, rx) = mpsc::channel::<Done>();
    let (mut active, mut finished) = (0usize, 0usize);
    let (mut saved, mut told, mut paused) = (Instant::now(), Instant::now(), false);
    let mut last: VecDeque<(String, &'static str, String)> = VecDeque::new();
    loop {
        let stopping = stop.load(Relaxed) || finished + active >= cfg.limit;
        if stopping && active == 0 { break; }
        if !stopping && !paused {
            let t = Instant::now();
            for (i, site) in sources.sites.iter().enumerate() {
                if active >= cfg.workers || finished + active >= cfg.limit { break; }
                let lane = &mut lanes[i];
                if lane.busy || !site.crawlable() || lane.next.is_some_and(|n| n > t) || lane.empty_until.is_some_and(|n| n > t) { continue; }
                if lane.ready.is_empty() { lane.ready = due(&w, &site.name, i)?; }
                let Some(job) = lane.ready.pop_front() else { lane.empty_until = Some(t + Duration::from_secs(20)); continue };
                lane.busy = true;
                active += 1;
                let (net, tx) = (net.clone(), tx.clone());
                rt.spawn(async move { let d = net.run(job).await; let _ = tx.send(d); });
            }
        }
        let mut batch: Vec<Done> = rx.recv_timeout(Duration::from_millis(50)).into_iter().collect();
        batch.extend(rx.try_iter().take(256));
        for d in batch {
            active -= 1;
            finished += 1;
            let i = d.job.site;
            lanes[i].busy = false;
            lanes[i].next = Some(Instant::now() + d.delay);
            settle(&mut w, &sources, &mut lanes, d, &progress, &mut last)?;
        }
        if saved.elapsed() > Duration::from_secs(30) || w.pending >= 5_000 {
            w.commit()?;
            let disk = size_of(&cfg.dir);
            let free = fs4::available_space(&cfg.dir).unwrap_or(u64::MAX);
            let full = disk >= cfg.max_bytes || free < cfg.min_free;
            if full != paused { eprintln!("{}", if full { "Crawling paused: the storage limit or minimum free space was reached" } else { "Crawling resumed" }); }
            paused = full;
            let mut p = progress.lock().unwrap();
            (p.disk_bytes, p.state) = (disk, if full { "paused, storage full" } else { "running" }.into());
            saved = Instant::now();
        }
        {
            let t = Instant::now();
            let mut p = progress.lock().unwrap();
            p.active = active;
            p.sites_paused = lanes.iter().filter(|l| l.fails > 0 && l.next.is_some_and(|n| n > t)).count();
            if told.elapsed() > Duration::from_secs(30) {
                let why = p.failures.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(", ");
                eprintln!("{} fetched, {} indexed, {} failed{}{}", p.fetched, p.indexed, p.failed, if why.is_empty() { String::new() } else { format!(" ({why})") },
                    if p.sites_paused > 0 { format!(", {} sites paused", p.sites_paused) } else { String::new() });
                for (site, _, full) in last.drain(..) { eprintln!("  {site}: {full}"); }
                told = Instant::now();
            }
        }
    }
    progress.lock().unwrap().state = "stopped".into();
    w.finish()
}

fn due(w: &Writer, site: &str, i: usize) -> Result<VecDeque<Job>> {
    // Entry points first: they lead to new pages.
    let mut q = w.db.prepare_cached("SELECT id,url,kind,depth,fails,same,hash,etag,modified,page FROM queue WHERE site=?1 AND kind=?2 AND due<=?3 ORDER BY due LIMIT 50")?;
    let mut out = VecDeque::new();
    for kind in [HOME, FEED, MAP, PAGE] {
        let rows = q.query_map(params![site, kind, now()], |r| Ok(Job { id: r.get(0)?, url: r.get(1)?, site: i, kind: r.get(2)?, depth: r.get(3)?, fails: r.get(4)?, same: r.get(5)?, hash: r.get(6)?, etag: r.get(7)?, modified: r.get(8)?, page: r.get(9)? }))?;
        for r in rows { out.push_back(r?); }
        if out.len() >= 50 { break; }
    }
    Ok(out)
}

fn settle(w: &mut Writer, sources: &Sources, lanes: &mut [Lane], d: Done, progress: &Shared, last: &mut VecDeque<(String, &'static str, String)>) -> Result<()> {
    let site = &sources.sites[d.job.site];
    let entry = match (d.job.kind, site.priority) {
        (FEED, 1) => 3_600,
        (PAGE, _) => site.interval().max(7 * DAY),
        _ => site.interval(),
    };
    let mut p = progress.lock().unwrap();
    p.fetched += 1;
    let ok = !matches!(d.outcome, Outcome::Wait(..) | Outcome::Failed(..) | Outcome::SiteFailed(..));
    if ok { lanes[d.job.site].fails = 0; }
    // (next visit, hash, page id)
    let (next, hash, page, same) = match d.outcome {
        Outcome::Page(ready, links) => {
            let changed = ready.hash != d.job.hash || d.job.page.is_none();
            let page = if changed {
                match w.put(&ready)? { Some(id) => { p.indexed += 1; Some(id as i64) } None => { p.duplicates += 1; None } }
            } else { p.unchanged += 1; d.job.page };
            if let (Some(old), true) = (d.job.page, page != d.job.page) { release(w, old, d.job.id)?; }
            add(w, sources, lanes, links)?;
            let same = if changed { 0 } else { d.job.same + 1 };
            (entry << same.min(4), ready.hash, page, same)
        }
        Outcome::Links(links) => { add(w, sources, lanes, links)?; if let Some(old) = d.job.page { release(w, old, d.job.id)?; } (entry, 0, None, 0) }
        Outcome::Same => { p.unchanged += 1; (entry << (d.job.same + 1).min(4), d.job.hash, d.job.page, d.job.same + 1) }
        Outcome::Gone | Outcome::Disallowed => {
            if matches!(d.outcome, Outcome::Disallowed) { p.disallowed += 1; } else { *p.failures.entry("not found".into()).or_default() += 1; p.failed += 1; }
            if let Some(old) = d.job.page { release(w, old, d.job.id)?; }
            (90 * DAY, 0, None, 0)
        }
        Outcome::Wait(secs, why) => {
            *p.failures.entry("slow down".into()).or_default() += 1;
            p.failed += 1;
            let lane = &mut lanes[d.job.site];
            lane.fails += 1;
            let wait = secs.clamp(60 << lane.fails.min(6), DAY);
            lane.next = Some(Instant::now() + Duration::from_secs(wait as u64));
            note(last, &site.name, "slow down", why);
            lane.ready.push_front(d.job);
            return Ok(());
        }
        Outcome::SiteFailed(short, why) => {
            *p.failures.entry(short.into()).or_default() += 1;
            p.failed += 1;
            let lane = &mut lanes[d.job.site];
            lane.fails += 1;
            // One bad page can look like a bad site, so the first pauses are short.
            let wait = (30_i64 << lane.fails.min(12)).min(DAY);
            lane.next = Some(Instant::now() + Duration::from_secs(wait as u64));
            note(last, &site.name, short, format!("{why}, {}", d.job.url));
            // Some sites answer only with www, which the source list leaves out.
            if d.job.kind == HOME && d.job.fails == 0 && !d.job.url.starts_with("https://www.") && matches!(short, "DNS" | "connection" | "certificate" | "timeout") {
                w.db.execute("INSERT OR IGNORE INTO queue(url,site,kind,depth,due) VALUES(?,?,0,0,0)", params![d.job.url.replacen("https://", "https://www.", 1), site.name])?;
                lane.next = Some(Instant::now() + Duration::from_secs(5));
            }
            (if d.job.kind == PAGE { DAY << d.job.fails.min(5) } else { wait }, d.job.hash, d.job.page, d.job.same)
        }
        Outcome::Failed(short, why) => {
            *p.failures.entry(short.into()).or_default() += 1;
            p.failed += 1;
            note(last, &site.name, short, format!("{why}, {}", d.job.url));
            (DAY << d.job.fails.min(5), d.job.hash, d.job.page, d.job.same)
        }
    };
    drop(p);
    let fails = if ok { 0 } else { d.job.fails + 1 };
    if fails >= 6 && d.job.kind == PAGE {
        if let Some(old) = d.job.page { release(w, old, d.job.id)?; }
        w.db.execute("UPDATE queue SET due=?,fails=?,page=NULL,hash=0 WHERE id=?", params![now() + 90 * DAY, fails, d.job.id])?;
        return Ok(());
    }
    let (etag, modified) = if ok { (d.etag, d.modified) } else { (d.job.etag, d.job.modified) };
    // Validators are only useful while we still hold the content they describe.
    let keep = page.is_some() || matches!(d.job.kind, FEED | MAP);
    w.db.prepare_cached("UPDATE queue SET due=?,hash=?,page=?,same=?,fails=?,etag=?,modified=? WHERE id=?")?
        .execute(params![now() + next, hash, page, same, fails, etag.filter(|_| keep), modified.filter(|_| keep), d.job.id])?;
    Ok(())
}

/// Remove a page unless another address still leads to it.
fn release(w: &mut Writer, page: i64, except: i64) -> Result<()> {
    let used: Option<i64> = w.db.prepare_cached("SELECT id FROM queue WHERE page=? AND id<>? LIMIT 1")?.query_row([page, except], |r| r.get(0)).optional()?;
    if used.is_none() { w.remove(page)?; }
    Ok(())
}

fn note(last: &mut VecDeque<(String, &'static str, String)>, site: &str, short: &'static str, full: String) {
    // One example per site and cause is enough to act on.
    if last.len() < 8 && !last.iter().any(|x| x.0 == site) { last.push_back((site.to_owned(), short, full)); }
}

fn add(w: &mut Writer, sources: &Sources, lanes: &mut [Lane], links: Vec<Link>) -> Result<()> {
    let t = now();
    let mut q = w.db.prepare_cached("INSERT OR IGNORE INTO queue(url,site,kind,depth,due) VALUES(?,?,?,?,?)")?;
    for l in links {
        let Some(i) = Url::parse(&l.url).ok().and_then(|u| sources.find(&u)) else { continue };
        if l.kind == PAGE && lanes[i].queued >= sources.sites[i].max_pages { continue; }
        // Newest first. Pages found in feeds and sitemaps precede deeper links.
        let due = t - DAY * 365 + l.depth * DAY + l.age;
        let new = q.execute(params![l.url, sources.sites[i].name, l.kind, l.depth, due]).context("queue a link")? > 0;
        if new && l.kind == PAGE { lanes[i].queued += 1; }
        if new { lanes[i].empty_until = None; }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn urls_are_tidied() {
        let t = |s: &str| tidy(Url::parse(s).unwrap()).to_string();
        assert_eq!(t("https://a.org/x?utm_source=1&id=2#top"), "https://a.org/x?id=2");
        assert_eq!(t("https://a.org/x?fbclid=1"), "https://a.org/x");
        assert!(!looks_like_page(&Url::parse("https://a.org/x.PDF").unwrap()));
        assert!(looks_like_page(&Url::parse("https://a.org/research.html").unwrap()));
        assert_eq!(crate::sources::bare("www.a.org"), "a.org");
    }
}
