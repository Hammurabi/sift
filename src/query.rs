//! What a search asks for: the words, and the filters written into it or sent beside it.
//!
//! `site:who.int -site:reddit.com "exact words" -excluded +required lang:ar after:2024 category:news`

use crate::words::words;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Sort { #[default] Relevance, Newest, Oldest }

impl Sort {
    pub fn parse(v: &str) -> Result<Self, String> {
        Ok(match v.trim().to_ascii_lowercase().as_str() {
            "" | "relevance" | "best" => Self::Relevance,
            "newest" | "date" | "new" => Self::Newest,
            "oldest" | "old" => Self::Oldest,
            _ => return Err("sort is relevance, newest or oldest".into()),
        })
    }
    pub fn name(self) -> &'static str { match self { Self::Relevance => "relevance", Self::Newest => "newest", Self::Oldest => "oldest" } }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ask {
    /// Words and quoted phrases for the index, without the operators.
    pub text: String,
    /// Words every result must hold, and words none may hold. Each entry is one word or phrase.
    pub must: Vec<String>,
    pub not: Vec<String>,
    /// Hosts, with an optional path: `who.int`, `github.com/rust-lang`.
    pub sites: Vec<String>,
    pub not_sites: Vec<String>,
    pub langs: Vec<String>,
    pub categories: Vec<String>,
    /// Dates as YYYY-MM-DD. `after` includes its day, `before` does not.
    pub after: Option<String>,
    pub before: Option<String>,
    pub min_trust: u64,
    pub in_title: Vec<String>,
    pub in_url: Vec<String>,
    pub sort: Sort,
}

impl Ask {
    /// Read a search box query. Unknown `word:value` pairs, such as times or addresses, stay words.
    pub fn parse(q: &str) -> Result<Self, String> {
        let mut a = Self::default();
        let mut text: Vec<String> = Vec::new();
        for (sign, key, value, quoted) in tokens(q) {
            let v = value.trim();
            if let Some(k) = key.as_deref() {
                let none = || format!("{k}: needs a value");
                match (sign, k) {
                    (_, _) if v.is_empty() => return Err(none()),
                    ('-', "site") => a.not_sites.push(site(v)?),
                    (_, "site") => a.sites.push(site(v)?),
                    (_, "lang") => a.langs.extend(list(v)),
                    (_, "category" | "cat") => a.categories.extend(list(v)),
                    (_, "after" | "since") => a.after = Some(later(a.after.take(), date(v)?)),
                    (_, "before" | "until") => a.before = Some(earlier(a.before.take(), date(v)?)),
                    (_, "trust") => a.min_trust = a.min_trust.max(trust(v)?),
                    (_, "intitle") => { a.in_title.push(v.to_owned()); text.push(v.to_owned()); }
                    (_, "inurl") => a.in_url.push(v.to_lowercase()),
                    (_, "sort") => a.sort = Sort::parse(v)?,
                    _ => unreachable!(),
                }
                continue;
            }
            match sign {
                '-' => a.not.push(v.to_owned()),
                '+' => { a.must.push(v.to_owned()); text.push(if quoted { format!("\"{v}\"") } else { v.to_owned() }); }
                _ => text.push(if quoted { format!("\"{v}\"") } else { v.to_owned() }),
            }
        }
        a.text = text.join(" ");
        Ok(a)
    }

    /// Filters beyond the words themselves, which change what can match.
    pub fn filtered(&self) -> bool {
        !(self.must.is_empty() && self.not.is_empty() && self.sites.is_empty() && self.not_sites.is_empty() && self.langs.is_empty()
            && self.categories.is_empty() && self.after.is_none() && self.before.is_none() && self.min_trust == 0 && self.in_title.is_empty() && self.in_url.is_empty())
    }

    /// The words the index can look for.
    pub fn searchable(&self) -> bool { !words(&self.text).is_empty() }
}

const KEYS: [&str; 12] = ["site", "lang", "category", "cat", "after", "since", "before", "until", "trust", "intitle", "inurl", "sort"];

/// Sign, operator, value and whether the value was quoted.
fn tokens(q: &str) -> Vec<(char, Option<String>, String, bool)> {
    let c: Vec<char> = q.chars().collect();
    let (mut i, mut out) = (0, Vec::new());
    let quoted = |i: &mut usize| -> String {
        *i += 1;
        let from = *i;
        while *i < c.len() && c[*i] != '"' { *i += 1; }
        let v: String = c[from..*i].iter().collect();
        *i += 1;
        v
    };
    while i < c.len() {
        if c[i].is_whitespace() { i += 1; continue; }
        // A sign counts only before a letter or a quote, so "-5 °C" stays a word.
        let mut sign = ' ';
        if (c[i] == '-' || c[i] == '+') && c.get(i + 1).is_some_and(|n| n.is_alphabetic() || *n == '"') { sign = c[i]; i += 1; }
        if c[i] == '"' {
            let v = quoted(&mut i);
            if !v.trim().is_empty() { out.push((sign, None, v, true)); }
            continue;
        }
        let from = i;
        while i < c.len() && !c[i].is_whitespace() && c[i] != ':' { i += 1; }
        let key: String = c[from..i].iter().collect::<String>().to_lowercase();
        if i < c.len() && c[i] == ':' && KEYS.contains(&key.as_str()) && (sign != '+') {
            i += 1;
            let v = if c.get(i) == Some(&'"') { quoted(&mut i) } else {
                let at = i;
                while i < c.len() && !c[i].is_whitespace() { i += 1; }
                c[at..i].iter().collect()
            };
            // `-lang:` and the like mean nothing, so they are read as plain filters.
            out.push((if key == "site" { sign } else { ' ' }, Some(key), v, false));
            continue;
        }
        while i < c.len() && !c[i].is_whitespace() { i += 1; }
        let word: String = c[from..i].iter().collect();
        if sign != ' ' && word.is_empty() { continue; }
        out.push((sign, None, word, false));
    }
    out
}

fn list(v: &str) -> impl Iterator<Item = String> + '_ {
    v.split(',').map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty())
}

/// `https://www.WHO.int/news/` becomes `who.int/news`.
pub fn site(v: &str) -> Result<String, String> {
    let v = v.trim();
    let v = v.split_once("://").map_or(v, |x| x.1);
    let (host, path) = v.split_once('/').map_or((v, ""), |(h, p)| (h, p));
    let host = host.to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if host.is_empty() || !host.contains('.') || !host.chars().all(|c| c.is_alphanumeric() || c == '.' || c == '-') {
        return Err(format!("site: {v} is not a site name, use one such as who.int"));
    }
    let path = path.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
    Ok(if path.is_empty() { host.to_owned() } else { format!("{host}/{path}") })
}

fn trust(v: &str) -> Result<u64, String> {
    v.trim_start_matches(['>', '=']).parse::<u64>().ok().filter(|n| *n <= 100).ok_or_else(|| "trust: use a number from 0 to 100".into())
}

fn later(a: Option<String>, b: String) -> String { a.map_or(b.clone(), |a| a.max(b)) }
fn earlier(a: Option<String>, b: String) -> String { a.map_or(b.clone(), |a| a.min(b)) }

/// A date such as 2024, 2024-05, 2024-05-01 or 2024/5/1, or a time back from today: 7d, 2w, 6m, 1y.
pub fn date(v: &str) -> Result<String, String> {
    let v = v.trim().to_ascii_lowercase();
    let bad = || format!("{v} is not a date, use one such as 2024-05-01, 2024, or 30d for the last 30 days");
    if let Some(unit) = v.chars().last().filter(|c| "dwmy".contains(*c)) {
        let n: i64 = v[..v.len() - 1].parse().map_err(|_| bad())?;
        let days = n.checked_mul(match unit { 'd' => 1, 'w' => 7, 'm' => 30, _ => 365 }).filter(|d| (0..=365_000).contains(d)).ok_or_else(bad)?;
        return Ok(day(crate::store::now() / 86_400 - days));
    }
    calendar(&v).ok_or_else(bad)
}

/// The leading date of a text, as YYYY-MM-DD, with the first month or day filled in.
pub fn calendar(v: &str) -> Option<String> {
    let mut parts = v.split(['-', '/', '.', 'T', ' ']);
    let y: u32 = parts.next().filter(|y| y.len() == 4)?.parse().ok()?;
    let mut num = |most: u32| parts.next().filter(|x| !x.is_empty()).map(|x| x.parse::<u32>().ok().filter(|n| (1..=most).contains(n)));
    let m = num(12).unwrap_or(Some(1))?;
    let d = num(31).unwrap_or(Some(1))?;
    (1000..3000).contains(&y).then(|| format!("{y:04}-{m:02}-{d:02}"))
}

/// The date of a day counted from 1970-01-01.
pub fn day(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Whether a site in the page table falls inside a filter, fully or in part.
/// In part means the filter names a subdomain or path inside the site, so each address is checked too.
pub fn covers(filter: &str, name: &str) -> bool {
    let ((fh, fp), (nh, np)) = (split(filter), split(name));
    (same_host(fh, nh) || same_host(nh, fh)) && (under(np, fp) || under(fp, np))
}

/// Whether every page of a site falls inside a filter.
pub fn holds(filter: &str, name: &str) -> bool {
    let ((fh, fp), (nh, np)) = (split(filter), split(name));
    same_host(fh, nh) && under(np, fp)
}

/// Whether one address falls inside a filter.
pub fn has_url(filter: &str, url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    let Some(h) = u.host_str() else { return false };
    let (fh, fp) = split(filter);
    let h = h.to_lowercase();
    same_host(fh, h.strip_prefix("www.").unwrap_or(&h)) && under(u.path(), fp)
}

fn split(s: &str) -> (&str, &str) { s.find('/').map_or((s, ""), |i| (&s[..i], &s[i..])) }
fn same_host(filter: &str, host: &str) -> bool { host == filter || host.strip_suffix(filter).is_some_and(|r| r.ends_with('.')) }
fn under(path: &str, prefix: &str) -> bool { path.strip_prefix(prefix).is_some_and(|r| r.is_empty() || r.starts_with('/') || prefix.is_empty()) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn operators_and_words() {
        let a = Ask::parse(r#"site:WWW.Who.int -site:https://reddit.com/ "heat stroke" -rumour +symptoms lang:ar,EN after:2024-5 before:2025 category:news trust:>=75 10:30 intitle:guide inurl:/News/ sort:newest -5"#).unwrap();
        assert_eq!(a.text, r#""heat stroke" symptoms 10:30 guide -5"#);
        assert_eq!((a.sites, a.not_sites), (vec!["who.int".to_owned()], vec!["reddit.com".to_owned()]));
        assert_eq!((a.must, a.not), (vec!["symptoms".to_owned()], vec!["rumour".to_owned()]));
        assert_eq!(a.langs, ["ar", "en"]);
        assert_eq!((a.after.as_deref(), a.before.as_deref()), (Some("2024-05-01"), Some("2025-01-01")));
        assert_eq!((a.categories, a.min_trust, a.in_title, a.in_url, a.sort), (vec!["news".to_owned()], 75, vec!["guide".to_owned()], vec!["/news/".to_owned()], Sort::Newest));
        let q = Ask::parse(r#"-"fake news" covid-19 +"exact match" https://x.org"#).unwrap();
        assert_eq!((q.text.as_str(), q.not, q.must), (r#"covid-19 "exact match" https://x.org"#, vec!["fake news".to_owned()], vec!["exact match".to_owned()]));
        assert!(!Ask::parse("plain words").unwrap().filtered());
        assert!(Ask::parse("site:who.int").unwrap().filtered() && !Ask::parse("site:who.int").unwrap().searchable());
        for bad in ["site:", "site:nothing", "after:yesterday", "trust:900", "sort:random", "before:2024-13-01"] { assert!(Ask::parse(bad).is_err(), "{bad}"); }
    }
    #[test]
    fn dates() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(19_723), "2024-01-01");
        assert_eq!(day(20_513), "2026-03-01");
        assert_eq!(calendar("2024-05-01T10:00:00Z").as_deref(), Some("2024-05-01"));
        assert_eq!(calendar("2019").as_deref(), Some("2019-01-01"));
        assert_eq!(calendar("May 2019"), None);
        assert_eq!(date("0d").unwrap(), day(crate::store::now() / 86_400));
        assert_eq!(date("2024/3/9").unwrap(), "2024-03-09");
    }
    #[test]
    fn site_scopes() {
        assert!(covers("who.int", "who.int") && covers("who.int", "apps.who.int") && !covers("who.int", "notwho.int"));
        assert!(covers("github.com/rust-lang", "github.com") && !holds("github.com/rust-lang", "github.com"));
        assert!(covers("github.com", "github.com/CVEProject/cvelistV5") && holds("github.com", "github.com/CVEProject/cvelistV5"));
        assert!(!covers("github.com/rust-lang", "github.com/CVEProject/cvelistV5"));
        // A subdomain inside a site that the page table keeps as one.
        assert!(covers("bits.debian.org", "debian.org") && !holds("bits.debian.org", "debian.org") && !covers("bits.debian.org", "ubuntu.com"));
        assert!(has_url("bits.debian.org", "https://bits.debian.org/2024/x.html") && !has_url("bits.debian.org", "https://www.debian.org/"));
        assert!(has_url("github.com/rust-lang", "https://github.com/rust-lang/rust/issues") && !has_url("github.com/rust-lang", "https://github.com/rust-langx"));
        assert!(has_url("who.int", "https://www.who.int/x") && !has_url("who.int", "https://who.int.evil.example/"));
    }
}
