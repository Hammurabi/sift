//! Read-only search with loopback defaults and explicit private-network access. Each worker has its own read connection.
//! HTTP is deliberately separate from administration and crawl scheduling.
#[path = "research.rs"]
mod research;
use crate::{
    cache::{Cache, Metrics},
    query::{self, Search},
    store::Store,
};
use anyhow::{anyhow, ensure, Result};
use serde_json::json;
use std::{
    convert::Infallible,
    net::{IpAddr, SocketAddr, TcpListener}, path::Path, rc::Rc, time::Duration,
    sync::{atomic::{AtomicU64, Ordering::Relaxed}, Arc, Mutex}, thread, time::Instant,
};
use http_body_util::{BodyExt, Full};
use hyper::{
    body::{Bytes, Incoming}, header, http::request::Parts, Method,
    server::conn::http1, service::service_fn, Request, Response,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{runtime::Builder, task::LocalSet};

type Reply = Response<Full<Bytes>>;

const HOME: &str = include_str!("index.html");
const MAX_JSON: usize = 64 * 1024;

// Hyper owns HTTP framing, connection reuse and message boundaries. Keep
// the body as a single owned buffer, including UTF-8 JSON and the static UI.
fn send(status: u16, content_type: &'static str, body: impl Into<Bytes>) -> Reply {
    let mut reply = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'");
    if status == 401 {
        reply = reply.header(header::WWW_AUTHENTICATE, "Bearer");
    }
    reply.body(Full::new(body.into())).expect("static response headers")
}

fn target(uri: &str) -> (&str, &str) {
    uri.split_once('?').unwrap_or((uri, ""))
}

async fn route(store: &Store, cache: &Cache, req: &Parts, mut incoming: Incoming) -> Result<String> {
    let mut s = Search::default();
    let bypass = req.headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
        value.to_str().map_or(true, |v| v.split(',').any(|v| {
            let v = v.trim();
            v.eq_ignore_ascii_case("no-cache") || v.eq_ignore_ascii_case("no-store")
                || v.eq_ignore_ascii_case("max-age=0")
        }))
    });
    let body = if req.method == Method::POST {
        let mime = req.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
        ensure!(mime.unwrap_or_default().split(';').next() == Some("application/json"),
                "expected application/json");
        let bytes: usize = req.headers.get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()).ok_or_else(|| anyhow!("Content-Length required"))?.parse()?;
        ensure!(bytes <= MAX_JSON, "request too large");
        let mut body = Vec::with_capacity(bytes);
        while let Some(frame) = incoming.frame().await {
            let frame = frame?;
            if let Some(data) = frame.data_ref() {
                ensure!(data.len() <= bytes-body.len(), "request too large");
                body.extend_from_slice(data);
            }
        }
        ensure!(body.len() == bytes, "incomplete request");
        Some(body)
    } else {
        None
    };
    let (path, params) = target(req.uri.path_and_query().map_or("", |v| v.as_str()));
    if let Some(body) = body {
        if path != "/api/search" {
            return Ok(serde_json::to_string(&research::post(&store.db, cache, bypass, path, &body)?)?);
        }
        s = serde_json::from_slice(&body)?;
    } else {
        for (k, v) in url::form_urlencoded::parse(params.as_bytes()) {
            match k.as_ref() {
                "q" => s.q = v.into_owned(),
                "site" => s.site = v.into_owned(),
                "lang" => s.lang = v.into_owned(),
                "limit" => s.limit = v.parse()?,
                "offset" => s.offset = v.parse()?,
                "category" => s.category = v.into_owned(),
                "arabic" => s.arabic = v.parse()?,
                "evidence" => s.evidence = v.parse()?,
                "evidence_only" => s.evidence_only = v.parse()?,
                "lexical" => s.lexical = v.parse()?,
                "explore" => s.explore = v.parse()?,
                _ => {}
            }
        }
    }
    let result = match path {
        "/api/stats" => {
            let mut stats = store.stats()?;
            stats["query_cache"] = cache.stats();
            if let Some(reader)=&cache.atlas { stats["atlas_reader"]=reader.status(); }
            stats["site_seeds"] = crate::seeds::stats(&store.db)?;
            stats
        }
        "/api/suggest" => json!({
            "suggestions":query::suggest(&store.db, &s.q, if s.limit == 0 { 8 } else { s.limit })?
        }),
        "/health" => json!({"ok":true}),
        "/api/search" => {
            let response = cache.search(&store.db, &s, bypass)?;
            if !bypass && !crate::volume::read_only() { crate::crawl::record_miss(&store.dir, &s, &response); }
            return Ok(response);
        }
        _ => research::get(&store.db, path, s, params)?,
    };
    Ok(serde_json::to_string(&result)?)
}

/// Direct installs bind a single private address. A bridged container has
/// a separate published endpoint, which must be named explicitly.
#[derive(clap::Args, Debug, Clone, Copy)]
pub struct Access {
    /// Enable trusted LAN access. Requires a private --bind IP or a container mapping.
    #[arg(long, global = true)]
    pub lan: bool,
    /// Container only. Exact published loopback or private IPv4 endpoint.
    #[arg(long, global = true, value_name = "IP:PORT", requires = "lan")]
    pub allow_host: Option<SocketAddr>,
    /// Total memory budget for HTTP result caching across all query workers. 0 disables it.
    #[arg(long, global = true, default_value_t = 8, value_parser = clap::value_parser!(u32).range(0..=256))]
    pub query_cache_mib: u32,
}

impl Default for Access {
    fn default() -> Self {
        Self { lan: false, allow_host: None, query_cache_mib: 8 }
    }
}

fn private(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V4(v4) if v4.is_private())
}

impl Access {
    pub fn validate(self, addr: SocketAddr) -> Result<()> {
        ensure!(addr.port() != 0, "bind to a nonzero port");
        if addr.ip().is_loopback() {
            ensure!(self.allow_host.is_none(), "--allow-host requires --bind 0.0.0.0:PORT");
            return Ok(());
        }
        ensure!(self.lan, "non-loopback HTTP requires --lan and a private address");
        if let Some(host) = self.allow_host {
            ensure!(addr.is_ipv4() && addr.ip().is_unspecified(),
                "--allow-host requires --bind 0.0.0.0:PORT");
            ensure!(host.is_ipv4() && host.port() != 0 &&
                (host.ip().is_loopback() || private(host.ip())),
                "use a loopback or private IPv4 address and nonzero published port");
        } else {
            ensure!(private(addr.ip()),
                "bind a private IPv4 address, or supply --allow-host IP:PORT for a container");
        }
        Ok(())
    }
}

fn hosts(addr: SocketAddr) -> Vec<String> {
    let mut names = vec![addr.to_string()];
    if addr.ip().is_loopback() {
        names.push(format!("localhost:{}", addr.port()));
    }
    if addr.port() == 80 {
        names.push(if addr.is_ipv6() { format!("[{}]", addr.ip()) } else { addr.ip().to_string() });
        if addr.ip().is_loopback() {
            names.push("localhost".to_owned());
        }
    }
    names
}

struct Policy {
    direct: Vec<String>,
    local: Vec<String>,
    lan: bool,
    token: Option<blake3::Hash>,
    rpm: u32,
    window: Mutex<(Instant, u32)>,
    requests: AtomicU64,
    denied: AtomicU64,
    limited: AtomicU64,
    started: Instant,
}

impl Policy {
    fn new(addr: SocketAddr, access: Access) -> Result<Self> {
        access.validate(addr)?;
        let local = if access.allow_host.is_some() {
            hosts(SocketAddr::from(([127, 0, 0, 1], addr.port())))
        } else {
            Vec::new()
        };
        let token = match std::env::var("SIFT_API_KEY") {
            Ok(value) => {
                ensure!((1..=512).contains(&value.len()) && value.bytes().all(|c| c.is_ascii_graphic()),
                    "SIFT_API_KEY requires 1..512 printable ASCII bytes without spaces");
                Some(blake3::hash(value.as_bytes()))
            }
            Err(std::env::VarError::NotPresent) => None,
            Err(_) => return Err(anyhow!("invalid SIFT_API_KEY")),
        };
        let rpm = match std::env::var("SIFT_API_RPM") {
            Ok(value) => value.parse::<u32>()?,
            Err(std::env::VarError::NotPresent) => 0,
            Err(_) => return Err(anyhow!("invalid SIFT_API_RPM")),
        };
        let started = Instant::now();
        Ok(Self {
            direct: hosts(access.allow_host.unwrap_or(addr)),
            local,
            lan: access.lan && !addr.ip().is_loopback(),
            token, rpm, started, window: Mutex::new((started, 0)),
            requests: AtomicU64::new(0),
            denied: AtomicU64::new(0),
            limited: AtomicU64::new(0),
        })
    }

    fn authorize(&self, req: &Parts) -> bool {
        let Some(token) = self.token else { return true };
        let mut headers = req.headers.get_all(header::AUTHORIZATION).iter();
        let Some(auth) = headers.next().and_then(|v| v.to_str().ok()) else { return false };
        headers.next().is_none() && auth.split_once(' ').is_some_and(|(kind, key)| {
            kind.eq_ignore_ascii_case("Bearer") && blake3::hash(key.as_bytes()) == token
        })
    }

    fn admit(&self) -> bool {
        if self.rpm == 0 { return true; }
        let mut window = self.window.lock().unwrap();
        if window.0.elapsed().as_secs() >= 60 { *window = (Instant::now(), 0); }
        if window.1 >= self.rpm { return false; }
        window.1 += 1;
        true
    }

    // Only trust the TCP peer. In bridge mode the host can appear as the
    // bridge gateway, so restrict the published interface at Docker as well.
    fn accepts(&self, peer: IpAddr, host: &str, origin: Option<&str>) -> bool {
        let local = peer.is_loopback();
        if !local && !(self.lan && private(peer)) {
            return false;
        }
        let matches = |s: &String| s.eq_ignore_ascii_case(host);
        if !self.direct.iter().any(matches) && !(local && self.local.iter().any(matches)) {
            return false;
        }
        origin.is_none_or(|o| o.strip_prefix("http://").is_some_and(|v| v.eq_ignore_ascii_case(host)))
    }

    fn allows(&self, peer: IpAddr, req: &Parts) -> bool {
        // Accept only origin-form targets and unambiguous host/origin values.
        if req.uri.authority().is_some() || req.uri.scheme().is_some() { return false; }
        let mut hosts = req.headers.get_all(header::HOST).iter();
        let Some(host) = hosts.next().and_then(|v| v.to_str().ok()) else { return false };
        let mut origins = req.headers.get_all(header::ORIGIN).iter();
        let Ok(origin) = origins.next().map(|v| v.to_str()).transpose() else { return false };
        if hosts.next().is_some() || origins.next().is_some() { return false; }
        if req.headers.get_all("sec-fetch-site").iter().any(|v| {
            v.as_bytes().eq_ignore_ascii_case(b"cross-site")
        }) { return false; }
        self.accepts(peer, host, origin)
    }
}

async fn handle(store: &Store, cache: &Cache, request: Request<Incoming>, policy: &Policy,
                peer: IpAddr) -> Reply {
    const JSON: &str = "application/json; charset=utf-8";
    let (req, body) = request.into_parts();
    if !policy.allows(peer, &req) {
        return send(403, JSON, json!({"error":"untrusted peer, host or origin"}).to_string());
    }
    let uri = req.uri.path_and_query().map_or("", |v| v.as_str());
    if uri.len() > 8192 {
        return send(
            414,
            JSON,
            json!({"error":"request too long"}).to_string(),
        );
    }
    let (path, _) = target(uri);
    if path == "/" && req.method == Method::GET {
        return send(200, "text/html; charset=utf-8", HOME);
    }
    let read = matches!(path, "/api/search" | "/api/stats" | "/api/suggest" | "/health"
        | "/api/document" | "/api/news" | "/api/trending" | "/api/changes" | "/api/metrics");
    let post = matches!(path, "/api/search" | "/api/context" | "/api/research"
        | "/api/batch" | "/api/similar" | "/api/verify" | "/api/explain");
    if !read && !post {
        return send(
            404,
            JSON,
            json!({"error":"unknown endpoint"}).to_string(),
        );
    }
    if !(read && req.method == Method::GET || post && req.method == Method::POST) {
        return send(
            405,
            JSON,
            json!({"error":"method not allowed"}).to_string(),
        );
    }
    if path != "/health" {
        policy.requests.fetch_add(1, Relaxed);
        if !policy.authorize(&req) {
            policy.denied.fetch_add(1, Relaxed);
            return send(401, JSON, json!({"error":"bearer key required"}).to_string());
        }
        if !policy.admit() {
            policy.limited.fetch_add(1, Relaxed);
            return send(429, JSON, json!({"error":"API rate limit reached"}).to_string());
        }
    }
    if path == "/api/metrics" {
        return send(200, JSON, json!({
            "uptime_s":policy.started.elapsed().as_secs(),
            "requests":policy.requests.load(Relaxed),
            "unauthorized":policy.denied.load(Relaxed),
            "rate_limited":policy.limited.load(Relaxed),
            "rpm_limit":policy.rpm, "query_cache":cache.stats(),
        }).to_string());
    }
    match route(store, cache, &req, body).await {
        Ok(value) => send(200, JSON, value),
        Err(err) => send(400, JSON, json!({"error":err.to_string()}).to_string()),
    }
}

pub fn serve(dir: &Path, addr: SocketAddr, workers: usize) -> Result<()> {
    serve_with_access(dir, addr, workers, Access::default())
}

pub fn serve_with_access(dir: &Path, addr: SocketAddr, workers: usize, access: Access) -> Result<()> {
    for j in listen_with_access(dir, addr, workers, access)? {
        j.join().map_err(|_| anyhow!("HTTP worker exited"))?;
    }
    Ok(())
}

/// Bind synchronously, before any background collector can start.
pub fn listen(dir: &Path, addr: SocketAddr, workers: usize) -> Result<Vec<thread::JoinHandle<()>>> {
    listen_with_access(dir, addr, workers, Access::default())
}

// A Windows socket must have one owner for completion notifications.
// Distribute accepted streams to bounded per-worker queues before the
// socket enters a runtime. A single-CPU host benefits from the same
// arrangement: only one acceptor wakes up for an incoming request.
enum Pending {
    Queue(tokio::sync::mpsc::Receiver<(std::net::TcpStream, SocketAddr)>),
    Direct(tokio::net::TcpListener),
}

fn distribute(socket: TcpListener, senders: Vec<tokio::sync::mpsc::Sender<(std::net::TcpStream, SocketAddr)>>) {
    let mut next = 0;
    'accept: loop {
        let Ok((stream, peer)) = socket.accept() else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if stream.set_nonblocking(true).is_err() { continue; }
        let mut pending = (stream, peer);
        for _ in 0..senders.len() {
            let target = &senders[next];
            next = (next+1) % senders.len();
            match target.try_send(pending) {
                Ok(()) => continue 'accept,
                Err(err) => pending = err.into_inner(),
            }
        }
        // Apply backpressure when every worker is busy.
        let Some(tx) = senders.iter().cycle().skip(next).take(senders.len())
            .find(|sender| !sender.is_closed()) else { break };
        let _ = tx.blocking_send(pending);
    }
}

async fn receive(listener: Pending, store: Rc<Store>, cache: Arc<Cache>, policy: Arc<Policy>) {
    match listener {
        Pending::Queue(mut queue) => {
            while let Some((stream, peer)) = queue.recv().await {
                if let Ok(stream) = tokio::net::TcpStream::from_std(stream) {
                    connection(stream, peer, &store, &cache, &policy);
                }
            }
        }
        Pending::Direct(listener) => loop {
            match listener.accept().await {
                Ok((stream, peer)) => connection(stream, peer, &store, &cache, &policy),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        },
    }
}

fn connection(stream: tokio::net::TcpStream, peer: SocketAddr, store: &Rc<Store>,
              cache: &Arc<Cache>, policy: &Arc<Policy>) {
    let _ = stream.set_nodelay(true);
    let policy = policy.clone();
    let cache = cache.clone();
    let store = store.clone();
    tokio::task::spawn_local(async move {
        let service = service_fn(|request| async {
            Ok::<_, Infallible>(handle(&store, &cache, request, &policy, peer.ip()).await)
        });
        let _ = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(30))
            .serve_connection(TokioIo::new(stream), service).await;
    });
}

pub fn listen_with_access(
    dir: &Path, addr: SocketAddr, workers: usize, access: Access,
) -> Result<Vec<thread::JoinHandle<()>>> {
    let policy = Arc::new(Policy::new(addr, access)?);
    ensure!((1..=32).contains(&workers), "use 1 to 32 HTTP workers");
    let readers = (0..workers)
        .map(|_| Store::reader(dir))
        .collect::<Result<Vec<_>>>()?;
    let socket = TcpListener::bind(addr)?;
    let queued = cfg!(windows) ||
        (workers > 1 && thread::available_parallelism().is_ok_and(|n| n.get() == 1));
    if !queued { socket.set_nonblocking(true)?; }
    eprintln!("SIFT / http://{} / {workers} workers", policy.direct[0]);
    if policy.lan && !access.allow_host.unwrap_or(addr).ip().is_loopback() {
        eprintln!("LAN search uses plain HTTP. Use a trusted network only.");
    }
    let metrics = Metrics::new(access.query_cache_mib.min(crate::memory::http_mib()));
    let mut cache = Cache::new(metrics);
    cache.atlas = crate::live::Reader::follow(&readers[0])?;
    let cache = Arc::new(cache);
    let mut joins = Vec::new();
    // A connection stays on the accepting worker with its SQLite reader.
    // Idle keep-alive sockets yield to the other connections on that worker.
    let mut senders = Vec::with_capacity(workers);
    let mut prepared = Vec::with_capacity(workers);
    for store in readers {
        let runtime = Builder::new_current_thread().enable_io().enable_time().build()?;
        let listener = if queued {
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            senders.push(tx);
            Pending::Queue(rx)
        } else {
            let _guard = runtime.enter();
            Pending::Direct(tokio::net::TcpListener::from_std(socket.try_clone()?)?)
        };
        prepared.push((runtime, listener, store));
    }
    for (runtime, listener, store) in prepared {
        let policy = policy.clone();
        let cache = cache.clone();
        joins.push(thread::spawn(move || {
            LocalSet::new().block_on(&runtime, receive(listener, Rc::new(store), cache, policy));
        }));
    }
    if queued { joins.push(thread::spawn(move || distribute(socket, senders))); }
    Ok(joins)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_target_keeps_query_bytes_until_form_decoding() {
        assert_eq!(target("/health"), ("/health", ""));
        assert_eq!(target("/api/search?"), ("/api/search", ""));
        assert_eq!(target("/api/search?q=lake?%3F+bay&lexical=true"),
                   ("/api/search", "q=lake?%3F+bay&lexical=true"));
    }

    #[test]
    fn ambiguous_request_headers_are_refused() -> Result<()> {
        let addr: SocketAddr = "127.0.0.1:8787".parse()?;
        let mut policy = Policy::new(addr, Access::default())?;
        policy.token = Some(blake3::hash(b"test"));
        let (mut parts,_) = Request::builder().uri("/api/search?q=a")
            .header(header::HOST, "127.0.0.1:8787")
            .header(header::ORIGIN, "http://127.0.0.1:8787")
            .header(header::AUTHORIZATION, "Bearer test").body(())?.into_parts();
        assert!(policy.allows(addr.ip(), &parts) && policy.authorize(&parts));
        parts.headers.append(header::AUTHORIZATION, "Bearer test".parse()?);
        assert!(!policy.authorize(&parts));
        parts.headers.append(header::ORIGIN, "http://127.0.0.1:8787".parse()?);
        assert!(!policy.allows(addr.ip(), &parts));
        parts.headers.remove(header::ORIGIN);
        parts.headers.append(header::HOST, "127.0.0.1:8787".parse()?);
        assert!(!policy.allows(addr.ip(), &parts));
        Ok(())
    }

    #[test]
    fn private_bind_requires_opt_in_and_ignores_other_hosts() -> Result<()> {
        let addr = "192.168.1.20:8787".parse()?;
        assert!(Access::default().validate(addr).is_err());
        let access = Access { lan: true, ..Access::default() };
        let p = Policy::new(addr, access)?;
        let peer = "10.10.0.4".parse()?;
        let host = "192.168.1.20:8787";
        assert!(p.accepts(peer, host, Some("http://192.168.1.20:8787")));
        assert!(!p.accepts(peer, "192.168.1.21:8787", None));
        assert!(!p.accepts(peer, host, Some("http://localhost:8787")));
        assert!(!p.accepts("203.0.113.10".parse()?, host, None));
        for ip in ["0.0.0.0:8787", "8.8.8.8:80", "[::]:8787", "10.1.2.3:0"] {
            assert!(access.validate(ip.parse()?).is_err());
        }
        Ok(())
    }

    #[test]
    fn mapped_port_and_container_health_are_distinct() -> Result<()> {
        let access = Access { lan: true, allow_host: Some("172.16.0.3:80".parse()?), ..Access::default() };
        let p = Policy::new("0.0.0.0:8787".parse()?, access)?;
        let peer = "172.31.0.8".parse()?;
        assert!(p.accepts(peer, "172.16.0.3", Some("http://172.16.0.3")));
        assert!(!p.accepts(peer, "172.16.0.3:8787", None));
        assert!(!p.accepts(peer, "127.0.0.1:8787", None));
        assert!(p.accepts("127.0.0.1".parse()?, "127.0.0.1:8787", None));
        Ok(())
    }
}
