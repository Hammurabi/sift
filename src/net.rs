//! HTTP fetching that can only reach public addresses.

use anyhow::{bail, Result};
use reqwest::{dns::{Addrs, Name, Resolve, Resolving}, header, Client};
use std::{net::{IpAddr, Ipv4Addr, SocketAddr}, sync::Arc, time::Duration};
use url::Url;

pub const LIMIT: usize = 8 << 20;

fn public4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0 || a == 10 || a == 127 || a >= 224 || (a == 100 && (64..128).contains(&b)) || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b)) || (a == 192 && b == 168) || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 198 && (b == 18 || b == 19)) || (a == 198 && b == 51 && c == 100) || (a == 203 && b == 0 && c == 113))
}

pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => public4(v),
        // Only global unicast, without documentation, Teredo, ORCHID or 6to4 ranges.
        IpAddr::V6(v) => { let s = v.segments(); s[0] & 0xe000 == 0x2000 && s[0] != 0x2002 && !(s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8)) }
    }
}

struct Public;
impl Resolve for Public {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let mut all: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if all.is_empty() || !all.iter().all(|a| public(a.ip())) { return Err("not a public address".into()); }
            all.sort_by_key(|a| a.is_ipv6());
            Ok(Box::new(all.into_iter()) as Addrs)
        })
    }
}

/// The bot's name as robots.txt files address it, such as `SkimBot`.
pub fn bot(agent: &str) -> &str {
    let inner = agent.split_once("compatible;").map_or(agent, |x| x.1);
    inner.trim().split(|c: char| c == '/' || c == ';' || c == ')' || c.is_whitespace()).next().unwrap_or("")
}

/// Crawlers that write their name in the common browser form are turned away less often.
/// `SkimBot/0.4 (+https://a.example)` becomes `Mozilla/5.0 (compatible; SkimBot/0.4; +https://a.example)`.
pub fn header(agent: &str) -> String {
    let agent = agent.trim();
    if agent.starts_with("Mozilla/") { return agent.to_owned(); }
    let (name, rest) = agent.split_once(' ').unwrap_or((agent, ""));
    let rest = rest.trim().trim_start_matches('(').trim_end_matches(')').trim();
    if rest.is_empty() { format!("Mozilla/5.0 (compatible; {name})") } else { format!("Mozilla/5.0 (compatible; {name}; {rest})") }
}

pub fn client(agent: &str) -> Result<Client> {
    let mut h = header::HeaderMap::new();
    h.insert(header::ACCEPT_LANGUAGE, header::HeaderValue::from_static("en;q=1.0, *;q=0.8"));
    // Cookies let consent and load-balancer redirects settle instead of looping.
    Ok(Client::builder().user_agent(self::header(agent)).default_headers(h).cookie_store(true).no_proxy().redirect(reqwest::redirect::Policy::none()).dns_resolver(Arc::new(Public))
        .connect_timeout(Duration::from_secs(10)).timeout(Duration::from_secs(30)).pool_idle_timeout(Duration::from_secs(30)).build()?)
}

pub struct Body { pub status: u16, pub kind: String, pub data: Vec<u8>, pub etag: Option<String>, pub modified: Option<String>, pub retry: i64, pub location: Option<Url>, pub noindex: bool }

/// Callers must only pass URLs with a domain name, as `Sources::find` requires.
pub async fn get(c: &Client, u: &Url, etag: Option<&str>, modified: Option<&str>) -> Result<Body> {
    if u.domain().is_none() { bail!("address without a domain name"); }
    let mut req = c.get(u.clone()).header(header::ACCEPT, "text/html,application/xhtml+xml,application/xml;q=0.9,text/plain;q=0.8,*/*;q=0.1");
    if let Some(v) = etag { req = req.header(header::IF_NONE_MATCH, v); }
    if let Some(v) = modified { req = req.header(header::IF_MODIFIED_SINCE, v); }
    let mut res = req.send().await?;
    let h = |k: header::HeaderName| res.headers().get(k).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let mut body = Body { status: res.status().as_u16(), kind: h(header::CONTENT_TYPE).unwrap_or_default(), data: vec![],
        etag: h(header::ETAG), modified: h(header::LAST_MODIFIED),
        retry: h(header::RETRY_AFTER).and_then(|v| v.trim().parse().ok()).unwrap_or(0),
        location: res.status().is_redirection().then(|| h(header::LOCATION).and_then(|v| u.join(&v).ok())).flatten(),
        noindex: res.headers().get_all("x-robots-tag").iter().any(|v| v.to_str().is_ok_and(|s| { let s = s.to_ascii_lowercase(); !s.contains(':') && (s.contains("noindex") || s.contains("none")) })) };
    if body.status != 200 { return Ok(body); }
    while let Some(chunk) = res.chunk().await? {
        if body.data.len() + chunk.len() > LIMIT { bail!("larger than {} MB", LIMIT >> 20); }
        body.data.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A short, countable reason plus the full chain of causes.
pub fn reason(e: &anyhow::Error) -> (&'static str, String) {
    let full = format!("{e:#}");
    let low = full.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let short = if has(&["dns", "lookup", "resolve", "not a public address"]) { "DNS" }
        else if has(&["certificate", "tls", "handshake"]) { "certificate" }
        else if has(&["timed out", "timeout"]) { "timeout" }
        else if has(&["refused", "reset", "unreachable", "connect", "closed"]) { "connection" }
        else if has(&["larger than"]) { "too large" } else { "other" };
    (short, full)
}

#[cfg(test)]
mod tests {
    #[test]
    fn private_addresses_are_refused() {
        for ip in ["127.0.0.1", "10.1.1.1", "192.168.68.63", "169.254.169.254", "100.64.0.1", "::1", "fd00::1", "::ffff:10.0.0.1", "2001:db8::1", "64:ff9b::a00:1", "2002:a00:1::"] {
            assert!(!super::public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "2606:4700::1111", "2001:4860:4860::8888"] { assert!(super::public(ip.parse().unwrap()), "{ip}"); }
    }

    #[test]
    fn agent_names() {
        assert_eq!(super::header("SkimBot/0.4 (+https://a.example)"), "Mozilla/5.0 (compatible; SkimBot/0.4; +https://a.example)");
        assert_eq!(super::header("SkimBot/0.4"), "Mozilla/5.0 (compatible; SkimBot/0.4)");
        for a in ["SkimBot/0.4", "SkimBot/0.4 (+https://a.example)", "Mozilla/5.0 (compatible; SkimBot/0.4; +https://a.example)", "SkimBot"] {
            assert_eq!(super::bot(&super::header(a)), "SkimBot");
            assert_eq!(super::bot(a), "SkimBot");
        }
    }
}
