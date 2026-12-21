//! The curated site list. Categories decide trust, entries decide scope.

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use url::Url;

pub const DEFAULT: &str = include_str!("../sources.json");
/// Trust for published research loaded from OpenAlex.
pub const RESEARCH: u64 = 95;

#[derive(Debug, Clone)]
pub struct Site {
    /// Host without `www.`, plus an optional path prefix.
    pub name: String,
    pub host: String,
    pub path: String,
    pub trust: u64,
    /// 1 daily, 2 weekly, 3 monthly.
    pub priority: u64,
    pub method: String,
    pub max_pages: usize,
    pub lang: String,
}

/// A site of the Stack Exchange network, which publishes its posts as data dumps.
pub fn stack_exchange(host: &str) -> bool {
    matches!(host, "stackoverflow.com" | "superuser.com" | "serverfault.com" | "askubuntu.com" | "mathoverflow.net" | "stackapps.com")
        || host.ends_with(".stackexchange.com") || host.ends_with(".stackoverflow.com")
}

impl Site {
    /// Sites SIFT loads from their own dumps are not fetched page by page.
    /// Other dump and API sites are crawled like any site, within robots.txt.
    pub fn crawlable(&self) -> bool {
        !(matches!(self.method.as_str(), "dump" | "api") && self.loaded())
    }
    /// These have loaders: OpenAlex, Wikipedia, arXiv, PubMed, Stack Exchange and
    /// Project Gutenberg, whose main site bans automated access anyway.
    pub fn loaded(&self) -> bool {
        matches!(self.host.as_str(), "openalex.org" | "wikipedia.org" | "arxiv.org" | "pubmed.ncbi.nlm.nih.gov" | "gutenberg.org")
            || self.host.ends_with(".wikipedia.org") || stack_exchange(&self.host)
    }
    pub fn interval(&self) -> i64 {
        86_400 * match self.priority { 1 => 1, 2 => 7, _ => 30 }
    }
    pub fn home(&self) -> String {
        format!("https://{}{}", self.host, if self.path.is_empty() { "/" } else { &self.path })
    }
}

pub struct Sources {
    pub sites: Vec<Site>,
    by_host: HashMap<String, Vec<usize>>,
}

/// 0 to 100. Sources that check or publish primary facts rank highest.
fn trust(path: &str) -> u64 {
    let has = |s: &str| path.contains(s);
    match path.split('/').next().unwrap_or("") {
        "research_and_science" => if has("science_news") { 90 } else { 100 },
        "law" => 100,
        "government" => if has("directories") { 60 } else if has("press_releases") { 90 } else { 100 },
        "reference" => if has("government") || has("standards") { 100 } else { 90 },
        "news" => 95,
        "everyday_topics" => if has("health") { 100 } else { 60 },
        "arabic_and_kurdish" => if has("health") { 90 } else { 80 },
        "history" | "patents" | "open_data" | "security_and_changelogs" => 85,
        "education" | "books_and_long_texts" => 75,
        "businesses" | "code" => 50,
        "podcasts" | "gaming" => 30,
        "shopping" => if has("reviews") { 60 } else { 25 },
        "small_web_and_blogs" => 15,
        "community" => if has("qa_sites") { 20 } else { 10 },
        _ => 50,
    }
}

impl Sources {
    pub fn parse(text: &str) -> Result<Self> {
        let root: Value = serde_json::from_str(text).context("sources file is not valid JSON")?;
        let mut sites: HashMap<String, Site> = HashMap::new();
        let mut stack = vec![(String::new(), root.get("categories").context("sources file has no categories")?)];
        while let Some((path, v)) = stack.pop() {
            match v {
                Value::Array(a) => stack.extend(a.iter().map(|x| (path.clone(), x))),
                Value::Object(o) => {
                    if let Some(d) = o.get("domain").and_then(Value::as_str) {
                        let Ok(u) = Url::parse(&format!("https://{}", d.trim())) else { continue };
                        let Some(host) = u.host_str() else { continue };
                        let host = bare(host).to_owned();
                        let dir = u.path().trim_end_matches('/').to_owned();
                        let text = |k: &str, or: &str| o.get(k).and_then(Value::as_str).unwrap_or(or).to_owned();
                        let site = Site {
                            name: format!("{host}{dir}"), host, path: dir,
                            trust: o.get("trust").and_then(Value::as_u64).unwrap_or_else(|| trust(&path)).min(100),
                            priority: o.get("priority").and_then(Value::as_u64).unwrap_or(3),
                            method: text("crawl_method", "html"),
                            max_pages: o.get("max_pages").and_then(Value::as_u64).unwrap_or(50_000) as usize,
                            lang: text("lang", ""),
                        };
                        // A site may appear in several categories. Keep its best standing.
                        sites.entry(site.name.clone()).and_modify(|old| {
                            old.trust = old.trust.max(site.trust);
                            old.priority = old.priority.min(site.priority);
                            if !old.crawlable() && site.crawlable() {
                                old.method = site.method.clone();
                                old.max_pages = site.max_pages;
                            }
                        }).or_insert(site);
                    }
                    for (k, x) in o {
                        if x.is_object() || x.is_array() {
                            stack.push((if path.is_empty() { k.clone() } else { format!("{path}/{k}") }, x));
                        }
                    }
                }
                _ => {}
            }
        }
        let mut sites: Vec<_> = sites.into_values().collect();
        sites.sort_by(|a, b| (b.trust, a.priority, &a.name).cmp(&(a.trust, b.priority, &b.name)));
        let mut by_host: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, s) in sites.iter().enumerate() { by_host.entry(s.host.clone()).or_default().push(i); }
        Ok(Self { sites, by_host })
    }

    /// The most specific approved site containing this URL.
    pub fn find(&self, u: &Url) -> Option<usize> {
        if !matches!(u.scheme(), "http" | "https") || u.port().is_some() { return None; }
        let mut host = bare(u.domain()?);
        loop {
            if let Some(list) = self.by_host.get(host) {
                let best = list.iter().copied().filter(|&i| {
                    u.path().strip_prefix(self.sites[i].path.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || self.sites[i].path.is_empty())
                }).max_by_key(|&i| self.sites[i].path.len());
                if best.is_some() { return best; }
            }
            host = host.split_once('.')?.1;
        }
    }
}

pub fn bare(host: &str) -> &str { host.strip_prefix("www.").unwrap_or(host) }

#[cfg(test)]
mod tests {
    use super::*;
    fn at(s: &Sources, u: &str) -> Option<String> {
        s.find(&Url::parse(u).unwrap()).map(|i| s.sites[i].name.clone())
    }

    #[test]
    fn bundled_list_and_scope() {
        let s = Sources::parse(DEFAULT).unwrap();
        assert!(s.sites.len() > 800);
        assert_eq!(at(&s, "https://www.nature.com/articles/x").as_deref(), Some("nature.com"));
        assert_eq!(at(&s, "https://www.bbc.com/arabic/articles/x").as_deref(), Some("bbc.com/arabic"));
        assert_ne!(at(&s, "https://www.bbc.com/arabicx").as_deref(), Some("bbc.com/arabic"));
        assert_eq!(at(&s, "https://notnature.com/"), None);
        assert_eq!(at(&s, "https://nature.com.evil.example/"), None);
        assert_eq!(at(&s, "http://127.0.0.1/"), None);
        assert_eq!(at(&s, "https://nature.com:8443/"), None);
        let of = |n: &str| s.sites.iter().find(|x| x.name == n).unwrap();
        assert_eq!(of("who.int").trust, 100);
        assert!(of("reuters.com").trust > of("paulgraham.com").trust);
        assert!(!of("arxiv.org").crawlable() && !of("gutenberg.org").crawlable() && !of("math.stackexchange.com").crawlable());
        assert!(of("biorxiv.org").crawlable() && of("europepmc.org").crawlable());
        assert!(!of("openalex.org").crawlable());
        assert!(!of("ar.wikipedia.org").crawlable());
        assert_eq!(of("sciencedaily.com").trust, 90);
        assert_eq!(of("usembassy.gov").trust, 100);
        assert_eq!(at(&s, "https://iq.usembassy.gov/news/").as_deref(), Some("iq.usembassy.gov"));
        assert!(of("ign.com").trust < of("rtings.com").trust && of("amazon.com").trust < of("ign.com").trust);
    }
}
