//! Search page and read-only JSON API.

use crate::{crawl::Shared, index::Mode, store::Reader};
use anyhow::{Context, Result};
use axum::{extract::{Query, State}, http::{header, StatusCode}, response::{IntoResponse, Response}, routing::get, Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::{net::SocketAddr, sync::{Arc, Mutex}, time::{Duration, Instant}};

type Counts = Mutex<Option<(Instant, (i64, i64))>>;
pub struct App { pub reader: Arc<Reader>, pub progress: Shared, pub counts: Counts, pub gate: tokio::sync::Semaphore }

#[derive(Deserialize)]
struct Ask {
    #[serde(default)] q: String,
    limit: Option<usize>,
    offset: Option<usize>,
    #[serde(default)] lang: String,
    #[serde(default)] mode: String,
}

fn fail(code: StatusCode, why: &str) -> Response { (code, Json(json!({"error": why}))).into_response() }

async fn search(State(app): State<Arc<App>>, Query(a): Query<Ask>) -> Response {
    let q = a.q.trim().to_owned();
    if q.is_empty() { return fail(StatusCode::BAD_REQUEST, "add a search with ?q="); }
    if q.chars().count() > 1_000 { return fail(StatusCode::BAD_REQUEST, "the search is longer than 1,000 characters"); }
    let mode = match a.mode.as_str() {
        "" | "hybrid" => Mode::Hybrid, "keywords" => Mode::Keywords, "filter" => Mode::Filter, "vectors" => Mode::Vectors,
        _ => return fail(StatusCode::BAD_REQUEST, "mode is hybrid, keywords, filter or vectors"),
    };
    let Ok(_permit) = app.gate.acquire().await else { return fail(StatusCode::SERVICE_UNAVAILABLE, "stopping") };
    let reader = app.reader.clone();
    let (limit, offset) = (a.limit.unwrap_or(10).clamp(1, 50), a.offset.unwrap_or(0).min(500));
    match tokio::task::spawn_blocking(move || reader.search(&q, limit, offset, &a.lang, mode, true)).await {
        Ok(Ok(r)) => Json(r).into_response(),
        Ok(Err(e)) => { eprintln!("Search failed: {e:#}"); fail(StatusCode::INTERNAL_SERVER_ERROR, "search failed") }
        Err(_) => fail(StatusCode::INTERNAL_SERVER_ERROR, "search failed"),
    }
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

async fn home() -> impl IntoResponse {
    let csp = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CONTENT_SECURITY_POLICY, csp), (header::REFERRER_POLICY, "no-referrer")], include_str!("index.html"))
}

pub async fn serve(bind: SocketAddr, app: Arc<App>, stop: impl std::future::Future<Output = ()> + Send + 'static) -> Result<()> {
    let routes = Router::new().route("/", get(home)).route("/api/search", get(search)).route("/api/stats", get(stats))
        .route("/health", get(|| async { Json(json!({"ok": true})) }))
        .fallback(|| async { fail(StatusCode::NOT_FOUND, "unknown address") }).with_state(app);
    let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("cannot listen on {bind}"))?;
    println!("SIFT is ready at http://{bind}");
    if !bind.ip().is_loopback() { println!("Anyone who can reach this address can search it. Traffic is not encrypted."); }
    axum::serve(listener, routes).with_graceful_shutdown(stop).await?;
    Ok(())
}
