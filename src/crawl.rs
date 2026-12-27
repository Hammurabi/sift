//! Polite crawling of approved sites only. One request at a time per site.

use crate::{embed::Embedder, html, import::Batch, net, queue::{self, Job, Link, DAY, FEED, HOME, MAP, PAGE}, render::Browser, robots::Rules, sources::Sources, store::{now, Ready, Writer}};
use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use serde::Serialize;
use std::{collections::{BTreeMap, HashMap, VecDeque}, io::Read, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering::Relaxed}, mpsc, Arc, Mutex}, time::{Duration, Instant}};
use url::Url;

pub struct Config {
    pub dir: PathBuf, pub agent: String, pub workers: usize, pub delay: Duration, pub max_bytes: u64, pub min_free: u64, pub limit: usize,
    pub browser: Option<Arc<Browser>>,
    /// Pages from the Wikipedia and OpenAlex loaders, stored between crawl results.
    pub bulk: Option<mpsc::Receiver<Batch>>,
}

#[derive(Default, Clone, Serialize)]
pub struct Progress {
    pub state: String, pub started: i64, pub fetched: u64, pub indexed: u64, pub unchanged: u64, pub duplicates: u64, pub disallowed: u64, pub failed: u64,
    pub failures: BTreeMap<String, u64>, pub sites_paused: usize, pub sites: usize, pub active: usize, pub disk_bytes: u64,
    /// Pages that needed JavaScript and were opened in the browser.
    pub rendered: u64,
    /// Sites whose robots.txt does not allow this crawler.
    pub sites_refused: usize,
    pub browser: String,
    /// What the Wikipedia and OpenAlex loaders are doing, and the pages they added.
    pub bulk: String, pub bulk_added: u64,
}
pub type Shared = Arc<Mutex<Progress>>;

enum Outcome {
    Page(Box<Ready>, Vec<Link>),
    /// Entry points, and pages that may not be indexed themselves.
    Links(Vec<Link>),
    Same,
    Gone,
    Disallowed,
    /// robots.txt keeps this crawler away from the whole site.
    Refused,
    Wait(i64, String),
    Failed(&'static str, String),
    /// The whole site is unreachable or refusing us.
    SiteFailed(&'static str, String),
}
struct Done { site: usize, job: Job, outcome: Outcome, etag: Option<String>, modified: Option<String>, delay: Duration }

pub struct Net {
    pub client: reqwest::Client, sources: Arc<Sources>, model: Arc<Embedder>, robots: Mutex<HashMap<String, (i64, Arc<Rules>)>>,
    agent: String, bot: String, delay: Duration, browser: Option<Arc<Browser>>,
    /// Text each site repeats on most of its pages, by site.
    repeats: Mutex<HashMap<usize, html::Repeats>>,
}

/// A page built in the browser, or one whose text is mostly empty without scripts.
fn needs_script(html: &str, page: &html::Page) -> bool {
    let text: usize = page.passages.iter().skip(1).map(|p| p.text.len()).sum();
    if text >= 1_500 { return false; }
    let low = html[..html.len().min(300_000)].to_ascii_lowercase();
    let scripts = low.matches("<script").count();
    let app = ["id=\"root\"", "id=\"app\"", "id=\"__next\"", "id=\"__nuxt\"", "ng-version", "data-reactroot", "enable javascript", "requires javascript", "javascript is disabled", "javascript to run"]
        .iter().any(|m| low.contains(m));
    scripts >= 1 && (app || text < 300 || (page.links.len() < 10 && scripts >= 3))
}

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
    /// Whether robots.txt allows this address, for requests made by scripts in the browser.
    pub async fn allowed(&self, u: &Url) -> bool {
        self.rules(u).await.is_ok_and(|r| r.allows(&u[url::Position::BeforePath..url::Position::AfterQuery]))
    }

    async fn rules(&self, u: &Url) -> Result<Arc<Rules>, Outcome> {
        let origin = u.origin().ascii_serialization();
        if let Some((until, r)) = self.robots.lock().unwrap().get(&origin) { if *until > now() { return Ok(r.clone()); } }
        let mut at = u.join("/robots.txt").map_err(|e| Outcome::Failed("other", e.to_string()))?;
        let mut rules = Rules::default();
        for _ in 0..5 {
            let b = net::get(&self.client, &at, None, None).await.map_err(|e| { let (a, b) = net::reason(&e); Outcome::SiteFailed(a, b) })?;
            match b.status {
                // A web page here parses to no rules, which allows crawling.
                200 => { rules = Rules::parse(&String::from_utf8_lossy(&b.data[..b.data.len().min(512 << 10)]), &self.bot); break; }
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

    async fn run(self: Arc<Self>, site: usize, job: Job) -> Done {
        let mut done = Done { site, outcome: Outcome::Gone, etag: None, modified: None, delay: self.delay, job };
        done.outcome = match self.fetch(site, &done.job).await {
            Ok((outcome, etag, modified, delay)) => { (done.etag, done.modified, done.delay) = (etag, modified, delay); outcome }
            Err(o) => o,
        };
        done
    }

    #[allow(clippy::type_complexity)]
    async fn fetch(self: &Arc<Self>, site: usize, job: &Job) -> Result<(Outcome, Option<String>, Option<String>, Duration), Outcome> {
        let mut u = Url::parse(&job.url).map_err(|e| Outcome::Failed("other", e.to_string()))?;
        for hop in 0..6 {
            if hop > 0 { tokio::time::sleep(self.delay).await; }
            if self.sources.find(&u).is_none_or(|i| !self.sources.sites[i].crawlable()) { return Ok((Outcome::Links(vec![]), None, None, self.delay)); }
            let rules = self.rules(&u).await?;
            let delay = self.delay.max(Duration::from_millis(rules.delay_ms.min(30_000)));
            let path = &u[url::Position::BeforePath..url::Position::AfterQuery];
            if !rules.allows(path) {
                let home = self.sources.find(&u).map(|i| self.sources.sites[i].home()).and_then(|h| Url::parse(&h).ok());
                // Only a site whose own home page is off limits is skipped as a whole.
                let closed = hop == 0 && home.is_some_and(|h| h.origin() == u.origin() && !rules.allows(h.path()));
                return Ok((if closed { Outcome::Refused } else { Outcome::Disallowed }, None, None, delay));
            }
            let b = match net::get(&self.client, &u, job.etag.as_deref(), job.modified.as_deref()).await {
                Ok(b) => b,
                Err(e) => { let (a, b) = net::reason(&e); return Err(if matches!(a, "too large" | "other") { Outcome::Failed(a, b) } else { Outcome::SiteFailed(a, b) }) }
            };
            match b.status {
                200 => {
                    let sitemaps = if job.kind == HOME { rules.sitemaps.clone() } else { vec![] };
                    let (etag, modified, kind, noindex) = (b.etag.clone(), b.modified.clone(), b.kind.clone(), b.noindex);
                    let text = text(b).map_err(|e| Outcome::Failed("other", e))?;
                    let read = |text: String, rendered: bool| {
                        let (net, job, u, kind, sitemaps) = (self.clone(), job.clone(), u.clone(), kind.clone(), sitemaps.clone());
                        async move {
                            tokio::task::spawn_blocking(move || net.read(site, &job, u, &text, &kind, noindex, sitemaps, rendered)).await
                                .unwrap_or_else(|e| (Outcome::Failed("other", e.to_string()), false))
                        }
                    };
                    let (mut outcome, script) = read(text.clone(), false).await;
                    if let (true, Some(b)) = (script, &self.browser) {
                        // A page the browser cannot build is still kept as it came.
                        if let Ok(html) = b.render(self, &u, &text).await {
                            let (built, _) = read(html, true).await;
                            if matches!(built, Outcome::Page(..)) || !matches!(outcome, Outcome::Page(..)) { outcome = built; }
                        }
                    }
                    return Ok((outcome, etag, modified, delay));
                }
                304 => return Ok((Outcome::Same, job.etag.clone(), job.modified.clone(), delay)),
                404 | 410 => return Ok((Outcome::Gone, None, None, delay)),
                429 | 503 => return Err(Outcome::Wait(b.retry, format!("answered {}", b.status))),
                // 202 and 406 are what bot walls usually answer. The site is paused, not fought.
                401 | 403 | 202 | 406 | 451 => return Err(Outcome::SiteFailed("blocked", format!("answered {}", b.status))),
                s => match b.location { Some(l) => u = tidy(l), None => return Err(Outcome::Failed("server error", format!("answered {s}"))) },
            }
        }
        Err(Outcome::Failed("other", "too many redirects".into()))
    }

    /// The outcome, and whether the page seems to need scripts to show its text.
    #[allow(clippy::too_many_arguments)]
    fn read(&self, at: usize, job: &Job, u: Url, text: &str, kind: &str, noindex: bool, sitemaps: Vec<String>, rendered: bool) -> (Outcome, bool) {
        let site = &self.sources.sites[at];
        let ours = |x: &Url| self.sources.find(x).filter(|&i| self.sources.sites[i].crawlable());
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
            return (Outcome::Links(links), false);
        }
        let kind = kind.to_ascii_lowercase();
        if !(kind.is_empty() || kind.contains("html") || kind.contains("text/plain")) { return (Outcome::Links(vec![]), false); }
        let mut page = html::read_any(&u, text, &kind);
        let script = !rendered && kind.contains("html") && needs_script(text, &page);
        let mut links: Vec<Link> = Vec::new();
        if job.kind == HOME {
            links.extend(page.feeds.iter().filter(|x| ours(x).is_some()).map(|x| Link { url: x.to_string(), kind: FEED, depth: 1, age: 0 }));
            let maps: Vec<_> = sitemaps.iter().filter_map(|s| Url::parse(s).ok()).filter(|x| ours(x) == Some(at)).collect();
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
        // Footers and notices the site repeats everywhere, once the site is known well enough to tell.
        self.repeats.lock().unwrap().entry(at).or_default().sift(u.as_str(), &mut page.passages);
        let size: usize = page.passages.iter().skip(1).map(|p| p.text.len()).sum();
        if page.noindex || noindex || size < 200 { return (Outcome::Links(links), script); }
        // Trust a canonical address unless it collapses everything onto the home page.
        let url = page.canonical.filter(|c| ours(c) == ours(&u) && (c.path() != "/" || u.path() == "/")).map(tidy).unwrap_or(u);
        let lang = if page.lang.is_empty() { site.lang.clone() } else { page.lang };
        let mut ready = Ready::new(&self.model, url.into(), page.title, site.name.clone(), lang, page.published, site.trust, page.passages);
        ready.rendered = rendered;
        (Outcome::Page(Box::new(ready), links), script)
    }
}

/// The body as text, unpacking gzip files such as compressed sitemaps.
fn text(b: net::Body) -> Result<String, String> {
    let mut data = b.data;
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        if GzDecoder::new(&data[..]).take(50 << 20).read_to_end(&mut out).is_err() { return Err("damaged gzip".into()); }
        data = out;
    }
    Ok(html::decode(&data, &b.kind))
}

#[derive(Default)]
struct Lane { id: i64, busy: bool, next: Option<Instant>, fails: u32, ready: VecDeque<Job>, empty_until: Option<Instant>, queued: usize, refused: bool }

/// Show what the crawler reads from one page, with and without its JavaScript.
pub async fn show(agent: &str, sources: Arc<Sources>, model: Arc<Embedder>, browser: Option<Arc<Browser>>, url: &str) -> Result<()> {
    let net = Arc::new(Net { client: net::client(agent)?, sources: sources.clone(), model, robots: Mutex::default(),
        agent: net::header(agent), bot: net::bot(agent).to_owned(), delay: Duration::from_secs(1), browser: browser.clone(), repeats: Mutex::default() });
    let u = Url::parse(url).context("not a web address")?;
    match sources.find(&u) { Some(i) => println!("site       {} (trust {})", sources.sites[i].name, sources.sites[i].trust), None => println!("site       not on the site list, so the crawler would not fetch it") }
    let allowed = net.allowed(&u).await;
    println!("robots.txt {}", if allowed { format!("allows {}", net.bot) } else { format!("does not allow {}, so the crawler would skip it", net.bot) });
    let began = Instant::now();
    let b = net::get(&net.client, &u, None, None).await?;
    println!("answer     {} in {} ms, {} bytes", b.status, began.elapsed().as_millis(), b.data.len());
    if b.status != 200 { return Ok(()); }
    let kind = b.kind.clone();
    let html = text(b).map_err(|e| anyhow::anyhow!(e))?;
    let page = html::read_any(&u, &html, &kind);
    let size = |p: &html::Page| p.passages.iter().skip(1).map(|x| x.text.len()).sum::<usize>();
    println!("as fetched {} passages, {} bytes of text, {} links", page.passages.len(), size(&page), page.links.len());
    let mut best = page;
    if kind.contains("html") && needs_script(&html, &best) {
        match &browser {
            None => println!("JavaScript the page seems to need it, but no browser is running"),
            Some(b) => {
                let began = Instant::now();
                match b.render(&net, &u, &html).await {
                    Ok(built) => {
                        let p = html::parse(&u, &built);
                        println!("JavaScript {} passages, {} bytes of text, {} links, in {} ms", p.passages.len(), size(&p), p.links.len(), began.elapsed().as_millis());
                        if size(&p) > size(&best) || p.links.len() > best.links.len() { best = p; }
                    }
                    Err(e) => println!("JavaScript failed: {e:#}"),
                }
            }
        }
    } else { println!("JavaScript not needed"); }
    println!("title      {}", html::finish(&best.title, html::Kind::Title));
    for p in best.passages.iter().skip(1).take(5) { println!("  [{}] {}", html::Kind::name(p.kind as u64), html::finish(&p.text, p.kind).chars().take(160).collect::<String>()); }
    Ok(())
}

pub(crate) fn size_of(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map(|d| d.flatten().map(|e| match e.metadata() { Ok(m) if m.is_dir() => size_of(&e.path()), Ok(m) => m.len(), _ => 0 }).sum()).unwrap_or(0)
}

pub fn run(cfg: Config, sources: Arc<Sources>, model: Arc<Embedder>, mut w: Writer, rt: tokio::runtime::Handle, progress: Shared, stop: Arc<AtomicBool>) -> Result<()> {
    let net = Arc::new(Net { client: net::client(&cfg.agent)?, sources: sources.clone(), model, robots: Mutex::default(),
        agent: net::header(&cfg.agent), bot: net::bot(&cfg.agent).to_owned(), delay: cfg.delay, browser: cfg.browser.clone(), repeats: Mutex::default() });
    eprintln!("Crawling as {}, with {} sites at a time", net.agent, cfg.workers);
    progress.lock().unwrap().browser = match &cfg.browser { Some(b) => format!("{} pages at a time", b.slots()), None => "off".into() };
    // Pages from the loaders wait here, a few at a time, so crawling never stalls behind them.
    let mut bulk: VecDeque<Ready> = VecDeque::new();
    let mut mark: Option<(String, usize, bool, String)> = None;
    // What each loader is doing, by source, for the status line.
    let mut loading: std::collections::BTreeMap<String, String> = Default::default();
    let mut lanes: Vec<Lane> = sources.sites.iter().map(|_| Lane::default()).collect();
    let queued: HashMap<i64, usize> = queue::queued(&w.db)?.into_iter().collect();
    for (lane, s) in lanes.iter_mut().zip(&sources.sites).filter(|x| x.1.crawlable()) {
        lane.id = w.site(&s.name, s.trust)?;
        lane.queued = queued.get(&lane.id).copied().unwrap_or(0);
        let feeds = s.feeds.iter().filter(|f| Url::parse(f).ok().and_then(|u| sources.find(&u)).is_some_and(|i| sources.sites[i].name == s.name));
        let links: Vec<Link> = [Link { url: s.home(), kind: HOME, depth: 0, age: 0 }].into_iter().chain(feeds.map(|f| Link { url: f.clone(), kind: FEED, depth: 1, age: 0 })).collect();
        queue::add(&w.db, lane.id, links.iter(), links.len())?;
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
        if let (true, Some(b)) = (stopping, &cfg.browser) { b.close(); }
        if stopping && active == 0 { break; }
        if !stopping && !paused {
            let t = Instant::now();
            for (i, site) in sources.sites.iter().enumerate() {
                if active >= cfg.workers || finished + active >= cfg.limit { break; }
                let lane = &mut lanes[i];
                if lane.busy || !site.crawlable() || lane.next.is_some_and(|n| n > t) || lane.empty_until.is_some_and(|n| n > t) { continue; }
                if lane.ready.is_empty() { lane.ready = queue::due(&w.db, lane.id, 50, |p| w.url(p))?.into(); }
                let Some(job) = lane.ready.pop_front() else { lane.empty_until = Some(t + Duration::from_secs(20)); continue };
                lane.busy = true;
                active += 1;
                let (net, tx) = (net.clone(), tx.clone());
                rt.spawn(async move { let d = net.run(i, job).await; let _ = tx.send(d); });
            }
        }
        if !paused && !stopping {
            if bulk.is_empty() {
                if let Some((name, lines, done, _)) = mark.take().filter(|m| !m.0.is_empty()) { crate::import::mark(&w.db, &name, lines, done)?; }
                if let Some(b) = cfg.bulk.as_ref().and_then(|r| r.try_recv().ok()) { bulk = b.pages.into(); mark = Some((b.name, b.lines, b.done, b.about)); }
            }
            for r in bulk.drain(..bulk.len().min(64)) { if w.put(r)?.is_some() { progress.lock().unwrap().bulk_added += 1; } }
            if let Some(m) = mark.as_ref().filter(|m| !m.3.is_empty()) {
                let source = m.3.split(',').next().unwrap_or("").to_owned();
                if loading.get(&source) != Some(&m.3) {
                    loading.insert(source, m.3.clone());
                    progress.lock().unwrap().bulk = loading.values().cloned().collect::<Vec<_>>().join("; ");
                }
            }
        }
        let mut batch: Vec<Done> = rx.recv_timeout(Duration::from_millis(if bulk.is_empty() { 50 } else { 1 })).into_iter().collect();
        batch.extend(rx.try_iter().take(256));
        for d in batch {
            active -= 1;
            finished += 1;
            let i = d.site;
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
            p.sites_refused = lanes.iter().filter(|l| l.refused).count();
            if told.elapsed() > Duration::from_secs(30) {
                let why = p.failures.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(", ");
                let mut also = String::new();
                if p.rendered > 0 { also += &format!(", {} built with JavaScript", p.rendered); }
                if let Some(b) = &cfg.browser { let n = b.busy.load(Relaxed); if n > 0 { also += &format!(" ({n} more while the browser was busy)"); } }
                if p.sites_paused > 0 { also += &format!(", {} sites paused", p.sites_paused); }
                if p.sites_refused > 0 { also += &format!(", {} sites refuse crawlers", p.sites_refused); }
                if p.bulk_added > 0 || !p.bulk.is_empty() { also += &format!(", {} loaded ({})", p.bulk_added, p.bulk); }
                eprintln!("{} fetched, {} indexed, {} failed{}{also}", p.fetched, p.indexed, p.failed, if why.is_empty() { String::new() } else { format!(" ({why})") });
                for (site, _, full) in last.drain(..) { eprintln!("  {site}: {full}"); }
                told = Instant::now();
            }
        }
    }
    // Loaded pages that were not stored yet are read again on the next start.
    progress.lock().unwrap().state = "stopped".into();
    w.finish()
}

fn settle(w: &mut Writer, sources: &Sources, lanes: &mut [Lane], d: Done, progress: &Shared, last: &mut VecDeque<(String, &'static str, String)>) -> Result<()> {
    let site = &sources.sites[d.site];
    let entry = match (d.job.kind, site.priority) {
        (FEED, 1) => 3_600,
        (PAGE, _) => site.interval().max(7 * DAY),
        _ => site.interval(),
    };
    let mut p = progress.lock().unwrap();
    p.fetched += 1;
    let ok = !matches!(d.outcome, Outcome::Wait(..) | Outcome::Failed(..) | Outcome::SiteFailed(..));
    if ok { lanes[d.site].fails = 0; }
    if !matches!(d.outcome, Outcome::Refused | Outcome::Wait(..) | Outcome::SiteFailed(..)) { lanes[d.site].refused = false; }
    if let Outcome::Page(r, _) = &d.outcome { if r.rendered { p.rendered += 1; } }
    let mut job = d.job;
    // (next visit, page id, visits without a change)
    let (next, page, same) = match d.outcome {
        Outcome::Page(ready, links) => {
            let changed = match job.page { Some(old) => w.hash(old)? != Some(ready.hash), None => true };
            let page = if changed {
                let inside = ready.url == job.url;
                match w.put(*ready)? { Some(id) => { p.indexed += 1; job.inside = inside; Some(id as i64) } None => { p.duplicates += 1; None } }
            } else { p.unchanged += 1; job.page };
            add(w, sources, lanes, links)?;
            let same = if changed { 0 } else { job.same + 1 };
            (entry << same.min(4), page, same)
        }
        Outcome::Links(links) => { add(w, sources, lanes, links)?; (entry, None, 0) }
        Outcome::Same => { p.unchanged += 1; (entry << (job.same + 1).min(4), job.page, job.same + 1) }
        Outcome::Refused => {
            p.disallowed += 1;
            let lane = &mut lanes[d.site];
            if !lane.refused { eprintln!("  {}: robots.txt does not allow this crawler, so the site is skipped. It is checked again daily", site.name); }
            lane.refused = true;
            // robots.txt is read again a day later, when its cached copy expires.
            lane.next = Some(Instant::now() + Duration::from_secs(DAY as u64));
            lane.ready.clear();
            (DAY, job.page, job.same)
        }
        Outcome::Gone | Outcome::Disallowed => {
            if matches!(d.outcome, Outcome::Disallowed) { p.disallowed += 1; } else { *p.failures.entry("not found".into()).or_default() += 1; p.failed += 1; }
            (90 * DAY, None, 0)
        }
        Outcome::Wait(secs, why) => {
            *p.failures.entry("slow down".into()).or_default() += 1;
            p.failed += 1;
            let lane = &mut lanes[d.site];
            lane.fails += 1;
            let wait = secs.clamp(60 << lane.fails.min(6), DAY);
            lane.next = Some(Instant::now() + Duration::from_secs(wait as u64));
            note(last, &site.name, "slow down", why);
            lane.ready.push_front(job);
            return Ok(());
        }
        Outcome::SiteFailed(short, why) => {
            *p.failures.entry(short.into()).or_default() += 1;
            p.failed += 1;
            let lane = &mut lanes[d.site];
            lane.fails += 1;
            // One bad page can look like a bad site, so the first pauses are short.
            let wait = (30_i64 << lane.fails.min(12)).min(DAY);
            lane.next = Some(Instant::now() + Duration::from_secs(wait as u64));
            note(last, &site.name, short, format!("{why}, {}", job.url));
            // Some sites answer only with www, which the source list leaves out, and some
            // send an incomplete certificate chain but also serve plain HTTP.
            if job.kind == HOME && job.fails == 0 {
                let other = if short == "certificate" && job.url.starts_with("https://") { Some(job.url.replacen("https://", "http://", 1)) }
                    else if !job.url.contains("://www.") && matches!(short, "DNS" | "connection" | "certificate" | "timeout") { Some(job.url.replacen("://", "://www.", 1)) }
                    else { None };
                if let Some(url) = other {
                    queue::add(&w.db, lane.id, [Link { url, kind: HOME, depth: 0, age: 0 }].iter(), 1)?;
                    lane.next = Some(Instant::now() + Duration::from_secs(5));
                }
            }
            (if job.kind == PAGE { DAY << job.fails.min(5) } else { wait }, job.page, job.same)
        }
        Outcome::Failed(short, why) => {
            *p.failures.entry(short.into()).or_default() += 1;
            p.failed += 1;
            note(last, &site.name, short, format!("{why}, {}", job.url));
            (DAY << job.fails.min(5), job.page, job.same)
        }
    };
    drop(p);
    job.fails = if ok { 0 } else { job.fails + 1 };
    let lost = job.fails >= 6 && job.kind == PAGE;
    let (next, page) = if lost { (90 * DAY, None) } else { (next, page) };
    w.refer(job.page, page)?;
    if ok { (job.etag, job.modified) = (d.etag, d.modified); }
    (job.page, job.same, job.inside) = (page, same, job.inside && page.is_some());
    // Validators are only useful while we still hold the content they describe.
    if page.is_none() && !matches!(job.kind, FEED | MAP) { (job.etag, job.modified) = (None, None); }
    queue::done(&w.db, &job, now() + next)
}

fn note(last: &mut VecDeque<(String, &'static str, String)>, site: &str, short: &'static str, full: String) {
    // One example per site and cause is enough to act on.
    if last.len() < 8 && !last.iter().any(|x| x.0 == site) { last.push_back((site.to_owned(), short, full)); }
}

fn add(w: &mut Writer, sources: &Sources, lanes: &mut [Lane], links: Vec<Link>) -> Result<()> {
    let mut by_site: HashMap<usize, [Vec<Link>; 2]> = HashMap::new();
    for l in links {
        let Some(i) = Url::parse(&l.url).ok().and_then(|u| sources.find(&u)) else { continue };
        by_site.entry(i).or_default()[(l.kind == PAGE) as usize].push(l);
    }
    for (i, [entries, pages]) in by_site {
        let lane = &mut lanes[i];
        let room = sources.sites[i].max_pages.saturating_sub(lane.queued);
        let new = queue::add(&w.db, lane.id, entries.iter(), usize::MAX)?;
        let found = queue::add(&w.db, lane.id, pages.iter(), room).context("queue links")?;
        lane.queued += found;
        if new + found > 0 { lane.empty_until = None; }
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
