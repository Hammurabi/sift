//! Read-only loopback service. Each worker has its own read connection.
//! HTTP is deliberately separate from administration and crawl scheduling.
use crate::{
    query::{self, Search},
    store::Store,
};
use anyhow::{anyhow, ensure, Result};
use serde_json::{json, Value};
use std::{io::Write, net::SocketAddr, path::Path, sync::Arc, thread};
use tiny_http::{Header, Method, Request, Response, Server};

const HOME: &str = include_str!("index.html");
const MAX_JSON: usize = 64 * 1024;

fn header(req: &Request, name: &'static str) -> Option<String> {
    req.headers()
        .iter()
        .find(|h| h.field.equiv(name))
        .map(|h| h.value.to_string())
}

fn send(req: Request, status: u16, content_type: &str, body: String) {
    let mut frame = Vec::with_capacity(body.len() + 768);
    let mut resp = Response::from_data(body.into_bytes()).with_status_code(status);
    for (k,v) in [
        ("Content-Type",content_type),("Cache-Control","no-store"),
        ("Referrer-Policy","no-referrer"),("X-Content-Type-Options","nosniff"),
        ("Content-Security-Policy","default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"),
    ] {
        resp.add_header(Header::from_bytes(k.as_bytes(),v.as_bytes()).unwrap());
    }
    // Encode the complete response before writing to the socket. This keeps
    // headers and small results in one write on persistent connections.
    if resp.raw_print(&mut frame, req.http_version().clone(), req.headers(),
                      req.method() == &Method::Head, None).is_ok() {
        let mut writer = req.into_writer();
        let _ = writer.write_all(&frame).and_then(|_| writer.flush());
    }
}

fn route(store: &Store, req: &mut Request, path: &str, params: &str) -> Result<Value> {
    let mut s = Search::default();
    if req.method() == &Method::Post {
        ensure!(
            header(req, "Content-Type")
                .unwrap_or_default()
                .split(';')
                .next()
                == Some("application/json"),
            "expected application/json"
        );
        let bytes = req
            .body_length()
            .ok_or_else(|| anyhow!("Content-Length required"))?;
        ensure!(bytes <= MAX_JSON, "request too large");
        let mut body = vec![0; bytes];
        req.as_reader().read_exact(&mut body)?;
        s = serde_json::from_slice(&body)?;
    } else {
        for (k, v) in url::form_urlencoded::parse(params.as_bytes()) {
            match k.as_ref() {
                "q" => s.q = v.into_owned(),
                "site" => s.site = v.into_owned(),
                "lang" => s.lang = v.into_owned(),
                "limit" => s.limit = v.parse()?,
                "offset" => s.offset = v.parse()?,
                "lexical" => s.lexical = v.parse()?,
                "explore" => s.explore = v.parse()?,
                _ => {}
            }
        }
    }
    match path {
        "/api/stats" => store.stats(),
        "/api/suggest" => Ok(
            json!({"suggestions":query::suggest(&store.db,&s.q,if s.limit==0 {8}else{s.limit})?}),
        ),
        "/health" => Ok(json!({"ok":true})),
        _ => query::search(&store.db, &s),
    }
}

fn handle(store: &Store, mut req: Request, hosts: &[String]) {
    const JSON: &str = "application/json; charset=utf-8";
    let allowed =
        header(&req, "Host").is_some_and(|v| hosts.iter().any(|s| s.eq_ignore_ascii_case(&v)));
    let local_origin =
        header(&req, "Origin").is_none_or(|o| hosts.iter().any(|s| o == format!("http://{s}")));
    if !allowed || !local_origin || header(&req, "Sec-Fetch-Site").as_deref() == Some("cross-site")
    {
        return send(
            req,
            403,
            JSON,
            json!({"error":"local requests only"}).to_string(),
        );
    }
    if req.url().len() > 8192 {
        return send(
            req,
            414,
            JSON,
            json!({"error":"request too long"}).to_string(),
        );
    }
    let uri = req.url().to_owned();
    let (path, params) = uri.split_once('?').unwrap_or((&uri, ""));
    if path == "/" && req.method() == &Method::Get {
        return send(req, 200, "text/html; charset=utf-8", HOME.to_string());
    }
    if !matches!(
        path,
        "/api/search" | "/api/stats" | "/api/suggest" | "/health"
    ) {
        return send(
            req,
            404,
            JSON,
            json!({"error":"unknown endpoint"}).to_string(),
        );
    }
    if req.method() != &Method::Get && !(req.method() == &Method::Post && path == "/api/search") {
        return send(
            req,
            405,
            JSON,
            json!({"error":"method not allowed"}).to_string(),
        );
    }
    match route(store, &mut req, path, params) {
        Ok(value) => send(req, 200, JSON, value.to_string()),
        Err(err) => send(req, 400, JSON, json!({"error":err.to_string()}).to_string()),
    }
}

pub fn serve(dir: &Path, addr: SocketAddr, workers: usize) -> Result<()> {
    for j in listen(dir, addr, workers)? {
        j.join().map_err(|_| anyhow!("HTTP worker exited"))?;
    }
    Ok(())
}

/// Bind synchronously, before any background collector can start.
pub fn listen(dir: &Path, addr: SocketAddr, workers: usize) -> Result<Vec<thread::JoinHandle<()>>> {
    ensure!(
        addr.ip().is_loopback() && addr.port() > 0,
        "bind to a loopback IP and a nonzero port"
    );
    ensure!((1..=32).contains(&workers), "use 1 to 32 HTTP workers");
    let readers = (0..workers)
        .map(|_| Store::reader(dir))
        .collect::<Result<Vec<_>>>()?;
    let server = Arc::new(Server::http(addr).map_err(|e| anyhow!("{e}"))?);
    eprintln!("SIFT / http://{addr} / {workers} workers");
    let hosts = vec![addr.to_string(), format!("localhost:{}", addr.port())];
    let mut joins = Vec::new();
    for store in readers {
        let server = server.clone();
        let hosts = hosts.clone();
        joins.push(thread::spawn(move || {
            for request in server.incoming_requests() {
                handle(&store, request, &hosts);
            }
        }));
    }
    Ok(joins)
}
