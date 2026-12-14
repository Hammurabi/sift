//! A bounded, lossy *render queue*, independent of the native fetch lanes.
//! A skipped or failed render never discards a known good indexed page.
//! The IPC peer has no authority to fetch URLs or write to the store.
use super::*;

pub(super) const MAX_DOM: usize = 512 * 1024;
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) struct Input {
    pub(super) html: String,
    pub(super) csp: Vec<String>,
    pub(super) policy: Arc<robots::Rules>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Status {
    #[default]
    Off,
    Busy,
    Failed,
    NoGain,
    Rendered,
}

#[derive(Default)]
pub(super) struct State {
    #[cfg(unix)]
    cache: Mutex<broker::Scripts>,
    // Don't repeatedly spend browser slots on unproductive origins.
    history: Mutex<HashMap<String, (u8, Instant)>>,
}

impl State {
    pub(super) fn hits(&self) -> u64 {
        #[cfg(unix)]
        { self.cache.lock().unwrap().hits }
        #[cfg(not(unix))]
        { 0 }
    }

    fn cooling(&self, origin: &str) -> bool {
        self.history.lock().unwrap().get(origin).is_some_and(|(n, t)|
            *n >= 3 && t.elapsed() < Duration::from_secs(600))
    }

    fn record(&self, origin: &str, status: Status) {
        let mut history = self.history.lock().unwrap();
        if status == Status::Rendered {
            history.remove(origin);
        } else if status == Status::NoGain {
            if history.len() >= 2048 { history.clear(); }
            let item = history.entry(origin.to_owned()).or_insert((0, Instant::now()));
            if item.1.elapsed() >= Duration::from_secs(600) { item.0 = 0; }
            *item = (item.0.saturating_add(1), Instant::now());
        }
    }
}

fn extend_unique(into: &mut Vec<String>, extra: Vec<String>) {
    if extra.is_empty() || into.len() >= MAX_LINKS { return; }
    let mut seen: HashSet<_> = into.iter().cloned().collect();
    for link in extra {
        if seen.insert(link.clone()) { into.push(link); }
        if into.len() >= MAX_LINKS { break; }
    }
}

// Reuse all of Skim's link, SEO and exclusion handling. A page cannot
// loosen the response directives by removing robots tags with JavaScript.
fn merge(page: &mut Page, base: &Url, token: &str, html: &str) -> Result<Status> {
    ensure!(html.len() <= MAX_DOM && !html.trim().is_empty(), "invalid rendered document");
    let mut next = extract_html(base, html, token, page.rules, false)?;
    ensure!(next.doc.as_ref().is_none_or(|d| d.text.len() <= MAX_DOM), "oversized result");
    if !next.rules.nofollow {
        extend_unique(&mut next.links, std::mem::take(&mut page.links));
    }
    page.links = std::mem::take(&mut next.links);
    page.rules = next.rules;
    if page.rules.exclude {
        page.doc = None;
        return Ok(Status::Rendered);
    }
    if page.rules.nofollow {
        if let Some(doc) = &mut page.doc { doc.links.clear(); }
    }
    if next.loading_shell() { return Ok(Status::NoGain); }
    let was_shell = page.loading_shell();
    if let Some(mut doc) = next.doc {
        if let Some(before) = page.doc.as_mut() {
            if doc.text.chars().count() <= before.text.chars().count()
                && (page.structured || doc.text == before.text || !was_shell && doc.text.chars().nth(23).is_none())
            {
                extend_unique(&mut before.links, doc.links);
                return Ok(Status::NoGain);
            }
            if doc.title == base.as_str() { doc.title = std::mem::take(&mut before.title); }
            if doc.description.is_empty() { doc.description = std::mem::take(&mut before.description); }
            if doc.lang.is_empty() { doc.lang = std::mem::take(&mut before.lang); }
            extend_unique(&mut doc.links, std::mem::take(&mut before.links));
        }
        page.doc = Some(doc);
        return Ok(Status::Rendered);
    }
    Ok(Status::NoGain)
}

fn finish(item: &mut Completion, net: &Network, cfg: &Crawl) {
    let (job, Ok((Change::Page(page, ..), _))) = item else { return };
    let Some(input) = page.render.take() else { return };
    if net.render.cooling(&job.origin) {
        page.status = Status::Busy;
        return;
    }
    let attempt = || -> Result<Status> {
        let url = checked(Url::parse(&job.url)?)?;
        let html = exchange(net, cfg, &url, &input)?;
        merge(page, &url, bot_name(cfg), &html)
    };
    page.status = std::panic::catch_unwind(std::panic::AssertUnwindSafe(attempt))
        .ok().and_then(Result::ok).unwrap_or(Status::Failed);
    net.render.record(&job.origin, page.status);
}

fn candidate(item: &Completion) -> bool {
    matches!(&item.1, Ok((Change::Page(p, ..), _)) if p.render.is_some())
}

fn defer(item: &mut Completion) {
    if let Ok((Change::Page(p, ..), _)) = &mut item.1 {
        p.render = None;
        p.status = Status::Busy;
    }
}

#[derive(Default)]
pub(super) struct Queue {
    submit: Option<mpsc::SyncSender<Completion>>,
    origins: HashSet<String>,
}

impl Queue {
    pub(super) fn len(&self) -> usize { self.origins.len() }

    fn start(&mut self, net: &Arc<Network>, cfg: &Arc<Crawl>, report: &mpsc::SyncSender<Completion>) {
        let (tx, rx) = mpsc::sync_channel::<Completion>(cfg.render_workers * 2);
        let inbox = Arc::new(Mutex::new(rx));
        for i in 0..cfg.render_workers {
            let (net, cfg) = (net.clone(), cfg.clone());
            let (inbox, report) = (inbox.clone(), report.clone());
            let worker = thread::Builder::new().name(format!("skim-render-{i}")).spawn(move || loop {
                let received = inbox.lock().unwrap().recv();
                let Ok(mut item) = received else { break };
                if net.stopping.load(Ordering::Relaxed) { break; }
                finish(&mut item, &net, &cfg);
                if report.send(item).is_err() { break; }
            });
            if worker.is_err() { break; }
        }
        self.submit = Some(tx);
    }

    pub(super) fn route(&mut self, done: Vec<Completion>, net: &Arc<Network>,
                        cfg: &Arc<Crawl>, report: &mpsc::SyncSender<Completion>) -> Vec<Completion> {
        let mut ready = Vec::with_capacity(done.len());
        for mut item in done {
            if self.origins.remove(&item.0.origin) || !candidate(&item) {
                ready.push(item);
                continue;
            }
            if self.len() < cfg.render_workers * 2 && !net.render.cooling(&item.0.origin) {
                if self.submit.is_none() { self.start(net, cfg, report); }
                let origin = item.0.origin.clone();
                match self.submit.as_ref().unwrap().try_send(item) {
                    Ok(()) => { self.origins.insert(origin); continue; }
                    Err(mpsc::TrySendError::Full(v) | mpsc::TrySendError::Disconnected(v)) => item = v,
                }
            }
            defer(&mut item);
            ready.push(item);
        }
        ready
    }
}

// The explicit, count-limited command must finish its selected jobs. It uses
// the same concurrency cap, with no live queue competing for the database.
pub(super) fn batch(items: &mut [Completion], net: &Network, cfg: &Crawl) {
    let mut work = items.iter_mut().filter(|v| candidate(v));
    while let Some(first) = work.next() {
        if let Some(second) = (cfg.render_workers == 2).then(|| work.next()).flatten() {
            thread::scope(|s| {
                s.spawn(|| finish(second, net, cfg));
                finish(first, net, cfg);
            });
        } else {
            finish(first, net, cfg);
        }
    }
}

#[cfg(not(unix))]
fn exchange(_: &Network, _: &Crawl, _: &Url, _: &Input) -> Result<String> {
    bail!("renderer needs Unix sockets")
}

#[cfg(unix)]
use broker::exchange;

#[cfg(unix)]
mod broker {
    use super::*;
    use serde::{Deserialize, Serialize};
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::{io::{BufRead, BufReader, Write}, os::unix::net::UnixStream, path::Path};

    const MAX_LINE: usize = 4 * 1024 * 1024;
    const MAX_ASSET: usize = 512 * 1024;
    const MAX_TOTAL: usize = 2 * 1024 * 1024;
    const MAX_REQUESTS: usize = 8;
    const CACHE_BYTES: usize = 8 * 1024 * 1024;

    #[derive(Default)]
    pub(super) struct Scripts {
        items: HashMap<String, (Instant, Arc<str>)>,
        bytes: usize,
        pub(super) hits: u64,
    }

    impl Scripts {
        fn get(&mut self, key: &str) -> Option<Arc<str>> {
            let (expiry, script) = self.items.get(key)?;
            if *expiry <= Instant::now() { return None; }
            self.hits += 1;
            Some(Arc::clone(script))
        }

        fn insert(&mut self, key: &str, text: Arc<str>, ttl: u64) {
            let now = Instant::now();
            if self.bytes + text.len() > CACHE_BYTES || self.items.len() >= 128 {
                self.items.retain(|_, (expiry, _)| *expiry > now);
                self.bytes = self.items.values().map(|(_, s)| s.len()).sum();
            }
            while self.bytes + text.len() > CACHE_BYTES || self.items.len() >= 128 {
                let Some(victim) = self.items.iter().min_by_key(|(_, (end, _))| *end)
                    .map(|(url, _)| url.clone()) else { break };
                self.bytes -= self.items.remove(&victim).unwrap().1.len();
            }
            self.bytes += text.len();
            if let Some((_, old)) = self.items.insert(key.to_string(),
                    (now + Duration::from_secs(ttl.min(600)), text)) {
                self.bytes -= old.len();
            }
        }
    }

    fn lifetime(headers: &header::HeaderMap) -> Option<u64> {
        if headers.contains_key("set-cookie") || headers.contains_key("vary") { return None; }
        let mut public = false;
        let mut ttl = None;
        for directive in headers.get_all("cache-control").iter() {
            for part in directive.to_str().ok()?.split(',') {
                let v = part.trim().to_ascii_lowercase();
                match v.split('=').next()?.trim() {
                    "public" => public = true,
                    "no-cache" | "no-store" | "private" => return None,
                    "max-age" if ttl.is_none() => ttl = Some(v.strip_prefix("max-age=")?.parse::<u64>().ok()?),
                    "max-age" => return None,
                    _ => {}
                }
            }
        }
        let age = match headers.get("age") {
            Some(s) => s.to_str().ok()?.parse::<u64>().ok()?,
            None => 0,
        };
        let ttl = ttl?.saturating_sub(age);
        (public && ttl > 0).then_some(ttl)
    }

    fn resource_url(base: &Url, raw: &str, policy: &robots::Rules) -> Result<Url> {
        ensure!(raw.len() <= MAX_URL, "long requested URL");
        let u = checked(Url::parse(raw)?)?;
        ensure!(u.origin() == base.origin() && u != *base, "wrong origin or self-reference");
        ensure!(policy.allows(&u[Position::BeforePath..]), "resource blocked by robots");
        Ok(u)
    }

    fn resource(net: &Network, cfg: &Crawl, u: &Url, policy: &robots::Rules,
                script: bool, left: usize, end: Instant) -> Result<Arc<str>> {
        if script {
            if let Some(s) = net.render.cache.lock().unwrap().get(u.as_str()) {
                ensure!(s.len() <= left, "budget");
                return Ok(s);
            }
        }
        // The page never supplies headers, cookies, a method or a body.
        // Every request goes through the same DNS pin and politeness gates.
        let response = net.request(u, cfg, policy.delay_ms, None, Some(end))?;
        let h = response.headers();
        ensure!(response.status() == 200 && !h.contains_key("content-disposition")
            && !h.contains_key("x-robots-tag") && h.get_all("content-type").iter().count() == 1,
            "unusable resource");
        let mime = value(&response, "content-type").split(';').next().unwrap_or("")
            .trim().to_ascii_lowercase();
        let allowed = if script {
            matches!(mime.as_str(), "application/javascript" | "text/javascript" |
                "application/ecmascript" | "text/ecmascript")
        } else {
            mime == "application/json" || mime.starts_with("application/") && mime.ends_with("+json")
        };
        ensure!(allowed, "resource media type");
        let ttl = if script { lifetime(h) } else { None };
        let body: Arc<str> = String::from_utf8(bounded(response, left.min(MAX_ASSET) as u64)?)?.into();
        if let Some(ttl) = ttl {
            net.render.cache.lock().unwrap().insert(u.as_str(), body.clone(), ttl);
        }
        Ok(body)
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
    enum Message {
        Get { url: String, kind: Kind },
        Done { html: String },
        Error,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Kind { Script, Fetch, Xhr }

    #[derive(Serialize)]
    struct JobRequest<'a> {
        url: &'a str,
        html: &'a str,
        csp: &'a [String],
        user_agent: &'a str,
    }

    fn remaining(end: Instant) -> Result<Duration> {
        let left = end.saturating_duration_since(Instant::now());
        ensure!(!left.is_zero(), "render timeout");
        Ok(left)
    }

    fn write(stream: &UnixStream, end: Instant, mut line: Vec<u8>) -> Result<()> {
        line.push(b'\n');
        ensure!(line.len() <= MAX_LINE, "oversized request");
        let mut s = stream;
        let mut data = line.as_slice();
        while !data.is_empty() {
            stream.set_write_timeout(Some(remaining(end)?))?;
            let n = s.write(data)?;
            ensure!(n > 0, "render socket closed");
            data = &data[n..];
        }
        Ok(())
    }

    fn read(reader: &mut BufReader<UnixStream>, end: Instant) -> Result<Message> {
        let mut line = Vec::new();
        loop {
            reader.get_ref().set_read_timeout(Some(remaining(end)?))?;
            let content = reader.fill_buf()?;
            ensure!(!content.is_empty(), "render socket closed");
            let newline = content.iter().position(|&b| b == b'\n');
            let len = newline.map_or(content.len(), |n| n + 1);
            ensure!(line.len() + len <= MAX_LINE, "oversized IPC response");
            line.extend_from_slice(&content[..len]);
            reader.consume(len);
            if newline.is_some() { return Ok(serde_json::from_slice(&line)?); }
        }
    }

    fn connect(path: &Path) -> Result<UnixStream> {
        let addr = SockAddr::unix(path)?;
        let start = Instant::now();
        loop {
            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            match socket.connect_timeout(&addr, Duration::from_millis(200)) {
                Ok(()) => return Ok(socket.into()),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused)
                    && start.elapsed() < Duration::from_millis(900) =>
                    thread::sleep(Duration::from_millis(100)),
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(super) fn exchange(net: &Network, cfg: &Crawl, base: &Url, input: &Input) -> Result<String> {
        let path = cfg.render_socket.as_ref().context("no renderer")?;
        let end = Instant::now() + Duration::from_secs(13);
        let mut reader = BufReader::new(connect(path)?);
        write(reader.get_ref(), end, serde_json::to_vec(&JobRequest {
            url: base.as_str(), html: &input.html, csp: &input.csp, user_agent: &cfg.user_agent,
        })?)?;
        let mut budget = MAX_TOTAL;
        let mut seen = HashSet::new();
        for i in 0..=MAX_REQUESTS {
            ensure!(!net.stopping.load(Ordering::Relaxed), "stopping");
            match read(&mut reader, end)? {
                Message::Done {html} => {
                    ensure!(html.len() <= MAX_DOM, "oversized rendered page");
                    return Ok(html);
                }
                Message::Error => bail!("browser unavailable"),
                Message::Get { url, kind } => {
                    ensure!(i < MAX_REQUESTS, "too many resources");
                    let script = matches!(kind, Kind::Script);
                    let payload = resource_url(base, &url, &input.policy).and_then(|u| {
                        ensure!(budget > 0 && seen.insert((u.clone(), script)), "resource budget");
                        resource(net, cfg, &u, &input.policy, script, budget, end)
                    });
                    let reply = if let Ok(body) = payload {
                        budget -= body.len();
                        let mime = if script { "application/javascript" } else { "application/json" };
                        serde_json::to_vec(&serde_json::json!({"body":&*body,"mime":mime}))?
                    } else { b"{}".to_vec() };
                    write(reader.get_ref(), end, reply)?;
                }
            }
        }
        bail!("missing final message")
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use header::{HeaderMap, HeaderValue};

        #[test]
        fn broker_limits_destinations_even_if_the_browser_asks() -> Result<()> {
            let base = Url::parse("https://news.example/story")?;
            let rules = robots::Rules::parse("User-agent: *\nDisallow: /secret\n", "SkimBot");
            let allowed = |s: &str| resource_url(&base, s, &rules).is_ok();
            assert!(allowed("https://news.example/js/app.js"));
            for url in ["http://news.example/js", "https://unrelated.example/js", "file:///tmp/example",
                "https://127.0.0.1/", "https://news.example/secret", "https://news.example/story#self",
                "https://news.example:8888/a", "https://user@news.example/api"] {
                assert!(!allowed(url), "{url}");
            }
            let (mut sender, reader) = UnixStream::pair()?;
            sender.write_all(b"{\"type\":\"get\",\"url\":\"https://news.example/js\",\"kind\":\"post\"}\n")?;
            assert!(read(&mut BufReader::new(reader), Instant::now()+Duration::from_secs(1)).is_err());
            Ok(())
        }

        #[test]
        fn only_explicitly_public_scripts_with_remaining_freshness() {
            let mut h = HeaderMap::new();
            for raw in ["public", "no-store, public, max-age=8", "private, max-age=15", "max-age=3"] {
                h.insert("cache-control", HeaderValue::from_static(raw));
                assert_eq!(lifetime(&h), None);
            }
            h.insert("cache-control", HeaderValue::from_static("public, max-age=25"));
            h.insert("age", HeaderValue::from_static("5"));
            assert_eq!(lifetime(&h), Some(20));
            h.insert("vary", HeaderValue::from_static("Origin"));
            assert_eq!(lifetime(&h), None);
            let mut cache = Scripts::default();
            let script: Arc<str> = "test".into();
            for n in 0..160 { cache.insert(&n.to_string(), script.clone(), 60); }
            assert_eq!(cache.items.len(), 128);
            assert_eq!(cache.bytes, 128 * 4);
            cache.insert("script", script, 60);
            assert_eq!(cache.get("script").as_deref(), Some("test"));
            assert_eq!(cache.hits, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_new_links_without_loosening_publisher_rules() -> Result<()> {
        let base = Url::parse("https://news.example/home")?;
        let token = "SkimBot";
        let mut p = html_page(&base, "<a href='/a'>Loading</a><script>run()</script>",
                              token, Restrictions::default())?;
        assert!(p.candidate);
        let html = "<main>Important details about Mars from today. <a href='/b'>New</a></main>";
        assert_eq!(merge(&mut p, &base, token, html)?, Status::Rendered);
        assert_eq!(p.doc.as_ref().unwrap().links.len(), 2);
        assert_eq!(p.links.len(), 2);
        merge(&mut p, &base, token, "<meta name='robots' content='nofollow'><a href='/c'>body</a>")?;
        assert!(p.links.is_empty() && p.doc.as_ref().unwrap().links.is_empty());
        merge(&mut p, &base, token, html)?;
        assert!(p.links.is_empty() && p.doc.as_ref().unwrap().links.is_empty());
        merge(&mut p, &base, token, "<meta name='robots' content='noindex'><main>secret</main>")?;
        assert!(p.doc.is_none());
        Ok(())
    }

    #[test]
    fn structured_data_is_a_fallback_and_robots_always_win() -> Result<()> {
        let base = Url::parse("https://news.example/home")?;
        let load = |s: &str| html_page(&base, s, "SkimBot", Restrictions::default());
        let state = format!(r#"<script type="application/ld+json">{{"articleBody":"{}"}}</script>
            <script src="main.js"></script>"#, "hidden text ".repeat(40));
        let rich = load(&format!("<main>{}</main>{state}", "visible text ".repeat(23)))?;
        assert!(!rich.structured && !rich.candidate && rich.doc.unwrap().text.starts_with("visible"));
        let shell = load(&format!("<main>Loading</main>{state}"))?;
        assert!(shell.structured && !shell.candidate && shell.doc.unwrap().text.starts_with("hidden"));
        let excluded = load(&format!("<meta name='robots' content='noindex'>{state}"))?;
        assert!(excluded.doc.is_none() && !excluded.candidate && !excluded.structured);
        let mut page = load("<meta name='robots' content='nofollow'><script>run()</script>")?;
        merge(&mut page, &base, "SkimBot", "<a href='/vote'>A new story</a>")?;
        assert!(page.links.is_empty() && page.doc.unwrap().links.is_empty());
        Ok(())
    }

    #[test]
    fn cool_down_origins_after_repeated_empty_renders() {
        let s = State::default();
        for _ in 0..3 { s.record("one", Status::NoGain); }
        assert!(s.cooling("one") && !s.cooling("two"));
        s.record("one", Status::Rendered);
        assert!(!s.cooling("one"));
    }
}
