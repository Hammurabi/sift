//! The curated site list. Categories decide trust, entries decide scope.

use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use url::Url;

pub const DEFAULT: &str = include_str!("../sources.json");
/// Vulnerability and threat sources: advisories, alerts and research.
pub const THREATS: &str = include_str!("../seeds/thread_sources.json");
/// Shops, makers and marketplaces, one per line.
pub const COMMERCE: &str = include_str!("../seeds/commerce.csv");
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
    /// Feeds named in the list, read along with those the home page links to.
    pub feeds: Vec<String>,
    /// Top-level categories the lists put it in, for search filters.
    pub categories: Vec<String>,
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

/// 0 to 100 from the kind of source: primary, edited, expert, general, commercial.
fn tier(t: &str) -> Option<u64> {
    Some(match t { "A" => 100, "B" => 90, "C" => 75, "D" => 45, "E" => 25, _ => return None })
}

/// Where a source sits can lower its tier: forum posts and blogs are not
/// edited the way news is, whatever the site.
fn ceiling(path: &str) -> Option<u64> {
    let t = trust(path);
    matches!(path.split('/').next(), Some("community" | "small_web_and_blogs" | "podcasts" | "gaming" | "shopping")).then_some(t)
}

/// 0 to 100 by category, for entries without a tier.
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
    /// The site list built into SIFT: the main list, threat sources and shops.
    pub fn bundled() -> Result<Self> {
        let (mut all, mut blocked) = (HashMap::new(), HashSet::new());
        add_json(&mut all, &mut blocked, DEFAULT, None)?;
        add_json(&mut all, &mut blocked, THREATS, Some("security"))?;
        add_csv(&mut all, COMMERCE)?;
        Ok(Self::build(all, &blocked))
    }

    /// One or more lists: JSON in either layout, or CSV with a `domain` column.
    pub fn read(texts: &[(bool, String)]) -> Result<Self> {
        let (mut all, mut blocked) = (HashMap::new(), HashSet::new());
        for (csv, t) in texts { if *csv { add_csv(&mut all, t)? } else { add_json(&mut all, &mut blocked, t, None)? } }
        Ok(Self::build(all, &blocked))
    }

    /// A host that any list marks as live malicious addresses is never read, whatever another list says.
    fn build(all: HashMap<String, Site>, blocked: &HashSet<String>) -> Self {
        let mut sites: Vec<_> = all.into_values().filter(|s| !blocked.contains(&s.name) && !blocked.contains(&s.host)).collect();
        sites.sort_by(|a, b| (b.trust, a.priority, &a.name).cmp(&(a.trust, b.priority, &b.name)));
        let mut by_host: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, s) in sites.iter().enumerate() { by_host.entry(s.host.clone()).or_default().push(i); }
        Self { sites, by_host }
    }

    /// The site with this name in the page table.
    pub fn named(&self, name: &str) -> Option<usize> {
        self.by_host.get(name.split('/').next()?)?.iter().copied().find(|&i| self.sites[i].name == name)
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

/// A site may appear in several lists and categories. Keep its best standing.
fn merge(all: &mut HashMap<String, Site>, site: Site) {
    all.entry(site.name.clone()).and_modify(|old| {
        old.trust = old.trust.max(site.trust);
        old.priority = old.priority.min(site.priority);
        if !old.crawlable() && site.crawlable() {
            old.method = site.method.clone();
            old.max_pages = site.max_pages;
        }
        for f in &site.feeds { if !old.feeds.contains(f) { old.feeds.push(f.clone()); } }
        if old.lang.is_empty() { old.lang = site.lang.clone(); }
        for c in &site.categories { if !old.categories.contains(c) { old.categories.push(c.clone()); } }
    }).or_insert(site);
}

/// Host and path prefix of an address, or of a bare domain.
fn scope(at: &str) -> Option<(String, String)> {
    let at = at.trim();
    let u = Url::parse(&if at.contains("://") { at.to_owned() } else { format!("https://{at}") }).ok()?;
    Some((bare(u.host_str()?).to_owned(), u.path().trim_end_matches('/').to_owned()))
}

/// Hosts where every account has its own pages. An entry here covers only its
/// `url` and below, so one repository does not bring in the whole host.
const SHARED_HOSTS: [&str; 12] = ["github.com", "gitlab.com", "codeberg.org", "bitbucket.org", "medium.com", "sourceforge.net", "youtube.com", "x.com", "reddit.com", "linkedin.com", "facebook.com", "t.me"];

/// Every object with a `domain` under `categories`. `top` names the category of
/// every entry, for lists that are one subject throughout.
fn add_json(all: &mut HashMap<String, Site>, blocked: &mut HashSet<String>, text: &str, top: Option<&str>) -> Result<()> {
    let root: Value = serde_json::from_str(text).context("sources file is not valid JSON")?;
    let mut stack = vec![(String::new(), root.get("categories").context("sources file has no categories")?)];
    while let Some((path, v)) = stack.pop() {
        match v {
            Value::Array(a) => stack.extend(a.iter().map(|x| (path.clone(), x))),
            Value::Object(o) => {
                let text = |k: &str, or: &str| o.get(k).and_then(Value::as_str).unwrap_or(or).to_owned();
                // Lists of live malicious addresses are for blocking, never for reading or showing,
                // and sources behind a key or account cannot be read anyway.
                let domain = o.get("domain").and_then(Value::as_str);
                let shared = domain.and_then(scope).is_some_and(|(h, _)| SHARED_HOSTS.contains(&h.as_str()));
                let place = if shared { o.get("url").and_then(Value::as_str).or(domain) } else { domain };
                let malicious = o.get("handling").and_then(Value::as_str) == Some("signal_only")
                    || o.get("note").and_then(Value::as_str).is_some_and(|n| n.to_lowercase().contains("do not index"));
                if malicious { if let Some((h, d)) = place.and_then(scope) { blocked.insert(format!("{h}{d}")); } }
                if let (Some(place), false) = (place, malicious || o.contains_key("auth")) {
                    let Some((host, dir)) = scope(place) else { continue };
                    let by_tier = o.get("tier").and_then(Value::as_str).and_then(tier);
                    let trust = o.get("trust").and_then(Value::as_u64).or_else(|| by_tier.map(|t| ceiling(&path).map_or(t, |c| c.min(t)))).unwrap_or_else(|| trust(&path));
                    let poll = o.get("poll_minutes").and_then(Value::as_u64);
                    let feed = o.get("feed").and_then(Value::as_str).filter(|_| matches!(o.get("feed_format").and_then(Value::as_str), Some("rss" | "atom")));
                    let lang = text("lang", "");
                    let site = Site {
                        name: format!("{host}{dir}"),
                        // A single repository or profile holds far fewer useful pages than a whole site.
                        max_pages: o.get("max_pages").and_then(Value::as_u64).map_or(if dir.is_empty() { 50_000 } else { 2_000 }, |m| m as usize),
                        host, path: dir,
                        trust: trust.min(100),
                        priority: o.get("priority").and_then(Value::as_u64).or_else(|| poll.map(|m| if m <= 1440 { 1 } else if m <= 10_080 { 2 } else { 3 })).unwrap_or(3),
                        method: text("crawl_method", if feed.is_some() { "rss" } else { "html" }),
                        lang: if lang == "multi" { String::new() } else { lang },
                        feeds: feed.map(str::to_owned).into_iter().collect(),
                        categories: vec![top.unwrap_or_else(|| path.split('/').next().unwrap_or("")).to_owned()].into_iter().filter(|c| !c.is_empty()).collect(),
                    };
                    merge(all, site);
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
    Ok(())
}

/// Shops and makers: commercial, read monthly and only in part. Rows marked doubtful are left out.
fn add_csv(all: &mut HashMap<String, Site>, text: &str) -> Result<()> {
    let mut lines = text.lines();
    let head: Vec<&str> = lines.next().context("empty sources file")?.split(',').map(str::trim).collect();
    let col = |n: &str| head.iter().position(|h| *h == n);
    let domain = col("domain").context("sources file has no domain column")?;
    let doubtful = col("doubtful");
    for l in lines {
        let c: Vec<&str> = l.split(',').map(str::trim).collect();
        if doubtful.is_some_and(|d| c.get(d) == Some(&"yes")) { continue; }
        let Some((host, path)) = c.get(domain).and_then(|d| scope(d)) else { continue };
        merge(all, Site { name: format!("{host}{path}"), host, path, trust: tier("E").unwrap(), priority: 3, method: "html".into(), max_pages: 2_000, lang: String::new(), feeds: vec![], categories: vec!["shopping".into()] });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn at(s: &Sources, u: &str) -> Option<String> {
        s.find(&Url::parse(u).unwrap()).map(|i| s.sites[i].name.clone())
    }

    #[test]
    fn bundled_list_and_scope() {
        let s = Sources::bundled().unwrap();
        assert!(s.sites.len() > 10_000);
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
        assert_eq!(of("sciencedaily.com").trust, 45);
        assert!(of("reddit.com").trust <= 20);
        // Threat sources: one repository, not all of the code host; malicious address lists and keyed feeds left out.
        assert_eq!(at(&s, "https://github.com/CVEProject/cvelistV5/blob/main/x.json").as_deref(), Some("github.com/CVEProject/cvelistV5"));
        assert_eq!(at(&s, "https://github.com/someone/else").as_deref(), Some("github.com"));
        assert_eq!(at(&s, "https://www.reddit.com/r/netsec/comments/x").as_deref(), Some("reddit.com/r/netsec"));
        assert_eq!(at(&s, "https://www.zerodayinitiative.com/rss/published/").as_deref(), Some("zerodayinitiative.com"));
        assert!(of("jvn.jp").feeds.iter().any(|f| f.ends_with("/rss/jvn.rdf")));
        assert_eq!(at(&s, "https://urlhaus.abuse.ch/"), None);
        assert_eq!(at(&s, "https://bazaar.abuse.ch/browse/"), None);
        assert!(s.sites.iter().all(|x| !x.host.ends_with("abuse.ch") || x.host == "abuse.ch"));
        // Shops are commercial and read in part; doubtful ones are left out.
        assert_eq!((of("globe.al").trust, of("globe.al").max_pages), (25, 2_000));
        assert_eq!(at(&s, "https://mirlir.com/"), None);
        assert_eq!(of("usembassy.gov").trust, 100);
        assert_eq!(at(&s, "https://iq.usembassy.gov/news/").as_deref(), Some("iq.usembassy.gov"));
        assert!(of("ign.com").trust < of("rtings.com").trust && of("amazon.com").trust < of("ign.com").trust);
        assert!(of("reuters.com").categories.iter().any(|c| c == "news"));
        assert!(of("jvn.jp").categories.iter().any(|c| c == "security"));
        assert_eq!(of("globe.al").categories, ["shopping"]);
        assert!(s.sites.iter().all(|x| x.categories.iter().all(|c| !c.is_empty() && !c.contains('/'))));
    }
}
