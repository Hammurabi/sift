//! Pages that show their text only after scripts run are opened in headless Chromium.
//!
//! The browser has no network of its own. It is pointed at a proxy that does not
//! exist, and every request it makes is paused and handed to SIFT, which checks
//! robots.txt and the address the same way as for any crawled page, fetches it and
//! gives the answer back. Images, fonts, media and styles are never fetched. Each
//! page opens in a new private profile that is thrown away afterwards.

use crate::crawl::Net;
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed}, mpsc as channel, Arc, Mutex}, time::{Duration, Instant}};
use tokio::sync::{mpsc, oneshot, Semaphore};
use url::Url;

/// Requests and bytes one page may use, and how long it may take.
const REQUESTS: usize = 300;
const BYTES: usize = 32 << 20;
/// Analytics, advertising and error reporting add requests and never add text.
const NOISE: [&str; 32] = ["google-analytics.com", "googletagmanager.com", "googlesyndication.com", "doubleclick.net", "googleadservices.com",
    "facebook.net", "facebook.com", "connect.facebook", "hotjar.com", "segment.com", "segment.io", "sentry.io", "newrelic.com", "nr-data.net",
    "dynatrace.com", "tiqcdn.com", "optimizely.com", "scorecardresearch.com", "chartbeat.com", "quantserve.com", "amazon-adsystem.com",
    "adnxs.com", "criteo.com", "taboola.com", "outbrain.com", "onetrust.com", "cookielaw.org", "clarity.ms", "bing.com", "twitter.com",
    "tiktok.com", "linkedin.com"];

fn noise(u: &str) -> bool {
    Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_owned)).is_some_and(|h| NOISE.iter().any(|n| h == *n || h.ends_with(&format!(".{n}"))))
}
const LONGEST: Duration = Duration::from_secs(10);
/// After the page has loaded, it is read once nothing has happened for this long.
const QUIET: Duration = Duration::from_millis(700);

type Reply = oneshot::Sender<Result<Value, String>>;

struct Chrome {
    child: Mutex<std::process::Child>,
    send: Mutex<channel::Sender<Vec<u8>>>,
    waiting: Arc<Mutex<HashMap<u64, Reply>>>,
    sessions: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>>,
    alive: Arc<AtomicBool>,
    next: AtomicU64,
    profile: PathBuf,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        let mut c = self.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

impl Chrome {
    fn start(path: &Path, agent: &str, profile: &Path, sandbox: bool) -> Result<Self> {
        let _ = std::fs::remove_dir_all(profile);
        let mut c = std::process::Command::new(path);
        let headless = if path.to_string_lossy().contains("headless") { "--headless" } else { "--headless=new" };
        c.args([headless, "--remote-debugging-pipe", "--no-first-run", "--no-default-browser-check", "--disable-gpu",
            "--disable-dev-shm-usage", "--disable-extensions", "--disable-sync", "--disable-background-networking",
            "--disable-component-update", "--disable-default-apps", "--disable-domain-reliability", "--disable-breakpad",
            "--disable-features=Translate,MediaRouter,OptimizationHints,AutofillServerCommunication,InterestFeedContentSuggestions,DialMediaRouteProvider",
            "--metrics-recording-only", "--mute-audio", "--hide-scrollbars", "--password-store=basic", "--use-mock-keychain",
            "--blink-settings=imagesEnabled=false", "--window-size=1280,2000",
            // Anything that slips past interception goes to a proxy that is not there, loopback included.
            "--proxy-server=http://127.0.0.1:9", "--proxy-bypass-list=<-loopback>",
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp", "--js-flags=--max-old-space-size=512"]);
        c.arg(format!("--user-data-dir={}", profile.display())).arg(format!("--user-agent={agent}"));
        if !sandbox { c.arg("--no-sandbox"); }
        // SIFT_BROWSER_LOG names a file for Chromium's own messages and each request SIFT answers for it.
        let log = std::env::var_os("SIFT_BROWSER_LOG").and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
        c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null())
            .stderr(log.map_or_else(std::process::Stdio::null, std::process::Stdio::from));
        let (to_r, to_w) = std::io::pipe()?;
        let (from_r, from_w) = std::io::pipe()?;
        #[cfg(unix)]
        {
            use std::os::{fd::AsRawFd, unix::process::CommandExt};
            let (a, b) = (to_r.as_raw_fd(), from_w.as_raw_fd());
            // Chromium reads commands on descriptor 3 and answers on 4.
            unsafe {
                c.pre_exec(move || {
                    let (a, b) = (libc::fcntl(a, libc::F_DUPFD, 10), libc::fcntl(b, libc::F_DUPFD, 10));
                    if a < 0 || b < 0 || libc::dup2(a, 3) < 0 || libc::dup2(b, 4) < 0 { return Err(std::io::Error::last_os_error()); }
                    libc::close(a);
                    libc::close(b);
                    #[cfg(target_os = "linux")]
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    Ok(())
                });
            }
        }
        #[cfg(not(unix))]
        bail!("the browser is only supported on Linux");
        let child = c.spawn().with_context(|| format!("start {}", path.display()))?;
        drop((to_r, from_w));
        let (send, out) = channel::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            use std::io::Write;
            let mut w = to_w;
            for mut m in out { m.push(0); if w.write_all(&m).is_err() { break; } }
        });
        let waiting: Arc<Mutex<HashMap<u64, Reply>>> = Arc::default();
        let sessions: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let (w, s, a) = (waiting.clone(), sessions.clone(), alive.clone());
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut r = std::io::BufReader::with_capacity(1 << 20, from_r);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                if r.read_until(0, &mut buf).unwrap_or(0) == 0 { break; }
                if buf.last() == Some(&0) { buf.pop(); }
                let Ok(v) = serde_json::from_slice::<Value>(&buf) else { continue };
                if let Some(id) = v["id"].as_u64() {
                    let answer = match v.get("error") { Some(e) => Err(e["message"].as_str().unwrap_or("browser error").to_owned()), None => Ok(v["result"].clone()) };
                    if let Some(tx) = w.lock().unwrap().remove(&id) { let _ = tx.send(answer); }
                } else if let Some(sid) = v["sessionId"].as_str() {
                    if let Some(tx) = s.lock().unwrap().get(sid) { let _ = tx.send(v); }
                }
            }
            a.store(false, Relaxed);
            w.lock().unwrap().clear();
            s.lock().unwrap().clear();
        });
        Ok(Self { child: Mutex::new(child), send: Mutex::new(send), waiting, sessions, alive, next: AtomicU64::new(1), profile: profile.to_owned() })
    }

    async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        let id = self.next.fetch_add(1, Relaxed);
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap().insert(id, tx);
        let mut m = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session { m["sessionId"] = s.into(); }
        if !self.alive.load(Relaxed) || self.send.lock().unwrap().send(serde_json::to_vec(&m)?).is_err() { bail!("the browser stopped"); }
        match tokio::time::timeout(Duration::from_secs(20), rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => bail!("{method}: {e}"),
            Ok(Err(_)) => bail!("the browser stopped"),
            Err(_) => { self.waiting.lock().unwrap().remove(&id); bail!("{method} took too long") }
        }
    }

    /// Send without waiting for the answer.
    fn tell(&self, session: &str, method: &str, params: Value) {
        let id = self.next.fetch_add(1, Relaxed);
        let m = json!({"id": id, "method": method, "params": params, "sessionId": session});
        if let Ok(b) = serde_json::to_vec(&m) { let _ = self.send.lock().unwrap().send(b); }
    }
}

pub struct Browser {
    path: PathBuf, agent: String, profile: PathBuf, slots: Semaphore, n: usize, chrome: Mutex<Option<(Arc<Chrome>, Instant)>>, sandbox: bool,
    /// Pages that needed scripts while every tab was in use, and were kept as fetched.
    pub busy: AtomicU64,
    closing: AtomicBool,
}

/// Common names of Chromium and Chrome, searched on PATH and in the usual places.
const NAMES: [&str; 7] = ["chromium", "chromium-browser", "google-chrome", "google-chrome-stable", "chrome", "chrome-headless-shell", "headless_shell"];

pub fn find(choice: &str) -> Option<PathBuf> {
    match choice {
        "off" | "none" | "" => return None,
        "auto" => {}
        path => return Some(PathBuf::from(path)),
    }
    let dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let extra = ["/snap/bin", "/usr/lib/chromium", "/opt/google/chrome"].map(PathBuf::from);
    dirs.iter().chain(&extra).flat_map(|d| NAMES.iter().map(move |n| d.join(n))).find(|p| p.is_file())
}

impl Browser {
    /// Start the browser now, so a broken installation shows at once.
    pub fn open(path: PathBuf, agent: &str, slots: usize) -> Result<Self> {
        // Chromium makes the folder. Snap packages can only see their own temporary folder anyway.
        let profile = std::env::temp_dir().join(format!("sift-browser-{}", std::process::id()));
        let mut b = Self { path, agent: agent.to_owned(), profile, slots: Semaphore::new(slots.max(1)), n: slots.max(1), chrome: Mutex::new(None), sandbox: true, busy: AtomicU64::new(0), closing: AtomicBool::new(false) };
        #[cfg(unix)]
        // Chromium refuses its own sandbox when run as root.
        if unsafe { libc::geteuid() } == 0 { b.sandbox = false; }
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let answers = |c: &Chrome| rt.block_on(c.call(None, "Browser.getVersion", json!({}))).map(|v| v["product"].as_str().unwrap_or("").to_owned());
        let mut c = Chrome::start(&b.path, &b.agent, &b.profile, b.sandbox)?;
        if let (Err(e), true) = (answers(&c), b.sandbox) {
            // Containers usually forbid the namespaces the sandbox needs.
            eprintln!("Chromium could not start its sandbox ({e:#}), so it runs without one. Its network still goes only through SIFT");
            drop(c);
            b.sandbox = false;
            c = Chrome::start(&b.path, &b.agent, &b.profile, false)?;
        }
        answers(&c).context("the browser does not answer")?;
        *b.chrome.lock().unwrap() = Some((Arc::new(c), Instant::now()));
        Ok(b)
    }

    pub fn slots(&self) -> usize { self.n }

    /// Stop opening pages, so stopping the crawler does not wait for them.
    pub fn close(&self) { self.closing.store(true, Relaxed); }

    /// The running browser, restarted if it stopped, but at most once a minute.
    fn chrome(&self) -> Result<Arc<Chrome>> {
        let mut c = self.chrome.lock().unwrap();
        if let Some((x, at)) = c.as_ref() {
            if x.alive.load(Relaxed) { return Ok(x.clone()); }
            if at.elapsed() < Duration::from_secs(60) { bail!("the browser stopped"); }
        }
        *c = None;
        let x = Arc::new(Chrome::start(&self.path, &self.agent, &self.profile, self.sandbox)?);
        *c = Some((x.clone(), Instant::now()));
        Ok(x)
    }

    /// The page's HTML after its scripts ran. `html` is the page as already fetched,
    /// so the page itself is not requested twice.
    /// The crawler never waits for a free tab: a site waiting here would hold up
    /// a crawl worker, so pages that come while all tabs are busy stay as fetched.
    pub async fn render(&self, net: &Arc<Net>, u: &Url, html: &str) -> Result<String> {
        if self.closing.load(Relaxed) { bail!("stopping"); }
        let Ok(_slot) = self.slots.try_acquire() else { self.busy.fetch_add(1, Relaxed); bail!("every browser tab is busy") };
        let chrome = self.chrome()?;
        let ctx = chrome.call(None, "Target.createBrowserContext", json!({"disposeOnDetach": true})).await?;
        let ctx = ctx["browserContextId"].as_str().context("no browser context")?.to_owned();
        let out = tokio::time::timeout(LONGEST + Duration::from_secs(5), page(&chrome, &ctx, net, u, html)).await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the page took too long")));
        let _ = chrome.call(None, "Target.disposeBrowserContext", json!({"browserContextId": ctx})).await;
        out
    }
}

struct Use { requests: AtomicUsize, bytes: AtomicUsize, open: AtomicUsize, last: Mutex<Instant> }

async fn page(chrome: &Arc<Chrome>, ctx: &str, net: &Arc<Net>, u: &Url, html: &str) -> Result<String> {
    let began = Instant::now();
    let t = chrome.call(None, "Target.createTarget", json!({"url": "about:blank", "browserContextId": ctx})).await?;
    let target = t["targetId"].as_str().context("no target")?.to_owned();
    let a = chrome.call(None, "Target.attachToTarget", json!({"targetId": target, "flatten": true})).await?;
    let session = a["sessionId"].as_str().context("no session")?.to_owned();
    let (tx, mut rx) = mpsc::unbounded_channel();
    chrome.sessions.lock().unwrap().insert(session.clone(), tx);
    let s = Some(session.as_str());
    let result = async {
        chrome.call(s, "Fetch.enable", json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]})).await?;
        chrome.call(s, "Page.enable", json!({})).await?;
        let debug = std::env::var_os("SIFT_BROWSER_LOG").is_some();
        if debug { chrome.call(s, "Runtime.enable", json!({})).await?; }
        chrome.tell(&session, "Page.navigate", json!({"url": u.as_str()}));
        let used = Arc::new(Use { requests: AtomicUsize::new(0), bytes: AtomicUsize::new(0), open: AtomicUsize::new(0), last: Mutex::new(Instant::now()) });
        let (mut loaded, mut main) = (None::<Instant>, Some(html.to_owned()));
        loop {
            let now = Instant::now();
            let quiet = used.open.load(Relaxed) == 0 && used.last.lock().unwrap().elapsed() >= QUIET;
            if now - began > LONGEST || loaded.is_some_and(|l| quiet || now - l > Duration::from_secs(3)) { break; }
            let Ok(ev) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await else { continue };
            let Some(ev) = ev else { bail!("the browser stopped") };
            *used.last.lock().unwrap() = Instant::now();
            match ev["method"].as_str().unwrap_or("") {
                "Page.loadEventFired" => loaded = Some(Instant::now()),
                "Runtime.exceptionThrown" if debug => eprintln!("  browser error {}", ev["params"]["exceptionDetails"]["exception"]["description"].as_str().unwrap_or("").lines().next().unwrap_or("")),
                "Runtime.consoleAPICalled" if debug => eprintln!("  browser console {}", ev["params"]["args"][0]["value"].to_string().chars().take(200).collect::<String>()),
                "Page.javascriptDialogOpening" => chrome.tell(&session, "Page.handleJavaScriptDialog", json!({"accept": false})),
                "Fetch.requestPaused" => {
                    let p = &ev["params"];
                    let id = p["requestId"].as_str().unwrap_or("").to_owned();
                    let kind = p["resourceType"].as_str().unwrap_or("");
                    let want = p["request"]["url"].as_str().unwrap_or("");
                    // The first document is the page itself, which was already fetched.
                    if kind == "Document" && main.is_some() && Url::parse(want).is_ok_and(|w| w.host_str() == u.host_str()) {
                        let body = base64::engine::general_purpose::STANDARD.encode(main.take().unwrap_or_default());
                        chrome.tell(&session, "Fetch.fulfillRequest", json!({"requestId": id, "responseCode": 200,
                            "responseHeaders": [{"name": "Content-Type", "value": "text/html; charset=utf-8"}], "body": body}));
                    } else if kind == "Stylesheet" {
                        // Pages that wait for their styles would stop if these failed, and none are needed for text.
                        chrome.tell(&session, "Fetch.fulfillRequest", json!({"requestId": id, "responseCode": 200,
                            "responseHeaders": [{"name": "Content-Type", "value": "text/css"}], "body": ""}));
                    } else if !noise(want) && (matches!(kind, "Script" | "XHR" | "Fetch") || kind == "Other" && Url::parse(want).is_ok_and(|w| w.host_str() == u.host_str()))
                        && used.requests.fetch_add(1, Relaxed) < REQUESTS && used.bytes.load(Relaxed) < BYTES {
                        used.open.fetch_add(1, Relaxed);
                        let (chrome, net, used, session, req, page) = (chrome.clone(), net.clone(), used.clone(), session.clone(), p["request"].clone(), u.clone());
                        tokio::spawn(async move {
                            let got = fetch(&net, &page, &req, &used).await;
                            if std::env::var_os("SIFT_BROWSER_LOG").is_some() {
                                eprintln!("  browser {} {}", req["url"].as_str().unwrap_or(""), match &got { Ok(a) => a.0.to_string(), Err(e) => e.to_string() });
                            }
                            match got {
                                Ok(answer) => chrome.tell(&session, "Fetch.fulfillRequest", json!({"requestId": id, "responseCode": answer.0, "responseHeaders": answer.1, "body": answer.2})),
                                Err(_) => chrome.tell(&session, "Fetch.failRequest", json!({"requestId": id, "errorReason": "Failed"})),
                            }
                            used.open.fetch_sub(1, Relaxed);
                            *used.last.lock().unwrap() = Instant::now();
                        });
                    } else {
                        if std::env::var_os("SIFT_BROWSER_LOG").is_some() { eprintln!("  browser {want} blocked ({kind})"); }
                        chrome.tell(&session, "Fetch.failRequest", json!({"requestId": id, "errorReason": "BlockedByClient"}));
                    }
                }
                _ => {}
            }
        }
        let v = chrome.call(s, "Runtime.evaluate", json!({"expression": "document.documentElement.outerHTML", "returnByValue": true})).await?;
        Ok(v["result"]["value"].as_str().context("the page has no document")?.to_owned())
    }.await;
    chrome.sessions.lock().unwrap().remove(&session);
    result
}

/// One request a page's script makes: allowed by robots.txt, to a public address,
/// and POST only to the page's own site.
async fn fetch(net: &Net, page: &Url, req: &Value, used: &Use) -> Result<(u16, Value, String)> {
    let u = Url::parse(req["url"].as_str().unwrap_or(""))?;
    if !matches!(u.scheme(), "http" | "https") || u.domain().is_none() || u.port().is_some() { bail!("not a web address"); }
    // A slow robots.txt elsewhere must not hold the page up.
    if !tokio::time::timeout(Duration::from_secs(3), net.allowed(&u)).await.unwrap_or(false) { bail!("robots.txt does not allow this"); }
    let method = req["method"].as_str().unwrap_or("GET");
    let same = |a: &Url, b: &Url| a.domain().map(crate::sources::bare) == b.domain().map(crate::sources::bare);
    let mut r = match method {
        "GET" => net.client.get(u.clone()),
        "POST" if same(&u, page) => net.client.post(u.clone()).body(req["postData"].as_str().unwrap_or("").to_owned()),
        _ => bail!("method not allowed"),
    };
    if let Some(h) = req["headers"].as_object() {
        for (k, v) in h {
            let low = k.to_ascii_lowercase();
            if matches!(low.as_str(), "accept" | "content-type" | "referer") || low.starts_with("x-") {
                if let Some(v) = v.as_str() { r = r.header(k.as_str(), v); }
            }
        }
    }
    let mut res = r.timeout(Duration::from_secs(10)).send().await?;
    let status = res.status().as_u16();
    let headers: Vec<Value> = res.headers().iter()
        .filter(|(k, _)| !matches!(k.as_str(), "content-encoding" | "content-length" | "transfer-encoding" | "set-cookie" | "connection"))
        .filter_map(|(k, v)| Some(json!({"name": k.as_str(), "value": v.to_str().ok()?}))).collect();
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > 8 << 20 || used.bytes.fetch_add(chunk.len(), Relaxed) > BYTES { bail!("too large"); }
    }
    Ok((status, Value::Array(headers), base64::engine::general_purpose::STANDARD.encode(body)))
}
