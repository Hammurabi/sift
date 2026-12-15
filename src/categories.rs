//! Website type is inferred locally. Only a URL's host and first path
//! component can contribute. Never classify on query parameters or prose.
use std::collections::HashMap;
use std::sync::OnceLock;
use anyhow::{ensure, Result};
use rusqlite::{functions::FunctionFlags, Connection};

const NEWS: i64 = 1;
const RESEARCH: i64 = 1 << 1;
const PUBLICATION: i64 = 1 << 2;
const SCIENCE: i64 = 1 << 3;
const TECH: i64 = 1 << 4;
const EDUCATION: i64 = 1 << 5;
const GOVERNMENT: i64 = 1 << 6;
const HEALTH: i64 = 1 << 7;
const BUSINESS: i64 = 1 << 8;
const SPORTS: i64 = 1 << 9;
const CULTURE: i64 = 1 << 10;

fn label(word: &str) -> i64 {
    match word {
        "news" | "newspaper" | "press" => NEWS,
        "research" | "preprints" => RESEARCH,
        "publication" | "publications" | "journal" | "journals" | "papers" => PUBLICATION,
        "science" | "sciences" => SCIENCE,
        "tech" | "technology" | "software" | "developer" | "developers" => TECH,
        "education" | "university" | "academia" => EDUCATION,
        "government" | "gov" => GOVERNMENT,
        "health" | "medical" | "medicine" => HEALTH,
        "business" | "finance" | "economy" => BUSINESS,
        "sport" | "sports" => SPORTS,
        "culture" | "arts" => CULTURE,
        _ => 0,
    }
}

pub(super) fn mask(input: &str) -> Result<i64> {
    ensure!(input.len() <= 200, "category list is too long");
    let mut mask = 0;
    for word in input.split(',') {
        let bit = label(&word.trim().to_ascii_lowercase());
        ensure!(bit != 0, "unknown category. Try news, research, publication, science, tech, education, government, health, business, sports or culture");
        mask |= bit;
    }
    Ok(mask)
}

fn domains() -> &'static HashMap<String,i64> {
    static SITES: OnceLock<HashMap<String,i64>> = OnceLock::new();
    SITES.get_or_init(|| {
        let mut sites = HashMap::<String,i64>::new();
        let mut labels = 0;
        for line in include_str!("../seeds/starter.txt").lines().map(str::trim) {
            if let Some(header) = line.strip_prefix('#') {
                labels = mask(header.trim()).unwrap_or_default();
            } else if let Ok(u) = url::Url::parse(line) {
                if let Some(host) = u.host_str() {
                    *sites.entry(host.trim_start_matches("www.").to_owned()).or_default() |= labels;
                }
            }
        }
        for (host, flags) in [
            ("nature.com", SCIENCE | PUBLICATION | RESEARCH),
            ("science.org", SCIENCE | PUBLICATION | RESEARCH),
            ("arxiv.org", SCIENCE | PUBLICATION | RESEARCH),
            ("pubmed.ncbi.nlm.nih.gov", RESEARCH | PUBLICATION | HEALTH),
            ("aclanthology.org", TECH | PUBLICATION | RESEARCH),
            ("ieee.org", TECH | RESEARCH), ("ncbi.nlm.nih.gov", RESEARCH | HEALTH),
            ("reuters.com", NEWS), ("apnews.com", NEWS), ("aljazeera.net", NEWS),
            ("techcrunch.com", TECH | NEWS), ("github.com", TECH), ("rust-lang.org", TECH),
            ("who.int", HEALTH), ("nasa.gov", SCIENCE | GOVERNMENT),
        ] { *sites.entry(host.to_owned()).or_default() |= flags; }
        sites
    })
}

fn classify(address: &str) -> i64 {
    let Ok(u) = url::Url::parse(address) else { return 0 };
    let Some(url::Host::Domain(name)) = u.host() else { return 0 };
    let host = name.trim_end_matches('.');
    let mut suffix = host;
    let mut bits = 0;
    let sites = domains();
    while let Some((left,rest)) = suffix.split_once('.') {
        if let Some(&known) = sites.get(suffix) { bits |= known; }
        if !rest.contains('.') {
            if rest == "edu" || (matches!(left,"edu"|"ac") && rest.len()==2) { bits |= EDUCATION; }
            if rest == "gov" || (matches!(left,"gov"|"gob"|"gouv") && rest.len()==2) { bits |= GOVERNMENT; }
        }
        suffix = rest;
    }
    // A descriptive subdomain or a named section is only a hint.
    if let Some((first,_)) = host.trim_start_matches("www.").split_once('.') {
        bits |= label(first);
    }
    if let Some(section) = u.path_segments().and_then(|mut parts| parts.next()) {
        bits |= label(&section.to_ascii_lowercase());
    }
    bits
}

pub(super) fn install(db: &Connection) -> Result<()> {
    if !db.prepare_cached("SELECT 1 FROM pragma_function_list WHERE name='sift_categories' LIMIT 1")?
        .exists([])? {
        let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
        db.create_scalar_function("sift_categories", 1, flags, |ctx| {
            Ok(classify(&ctx.get::<String>(0)?))
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_boundary_and_section_only() {
        assert_eq!(classify("https://sub.arxiv.org/abs/42") & RESEARCH, RESEARCH);
        assert_eq!(classify("https://unrelated.example/arxiv.org/x?category=news"), 0);
        assert_eq!(classify("https://evil.arxiv.org.example/"), 0);
        assert_eq!(classify("https://example.edu.iq/technology/a"), EDUCATION | TECH);
        assert_eq!(classify("https://example.org/news/story"), NEWS);
        assert_eq!(classify("https://news.example.gov/"), NEWS | GOVERNMENT);
    }
}
