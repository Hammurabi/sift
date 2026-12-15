//! Streaming discovery for sitemaps, RSS and Atom. No DTDs or external entities.
use super::{checked, MAX_URL, MAX_XML_LINKS};
use anyhow::{bail, ensure, Result};
use quick_xml::{escape::unescape, events::Event, Reader};
use std::{collections::{HashMap, HashSet}, str::from_utf8};
use url::Url;

// Keep publication time separate from fetch time, feed update time and
// sitemap lastmod. Those are different events. Reject speculative dates.
pub(super) fn published(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.len() > 96 { return None; }
    let value = chrono::DateTime::parse_from_rfc3339(raw)
        .or_else(|_| chrono::DateTime::parse_from_rfc2822(raw))
        .map(|t| t.timestamp()).ok()
        .or_else(|| chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?
            .and_hms_opt(0,0,0).map(|t| t.and_utc().timestamp()))?;
    (value > 0 && value <= crate::store::now()).then_some(value)
}

#[derive(Default)]
pub(super) struct Window {
    pub links: Vec<String>,
    pub dates: HashMap<String,i64>,
    pub next: Option<u32>,
}

struct Batch {
    window: Window,
    seen: HashSet<Url>,
    position: u32,
    skip: u32,
    limit: usize,
}

fn admit(batch: &mut Batch, base: &Url, raw: &str, sitemap: bool) {
    let raw = raw.trim();
    if batch.window.next.is_some() || raw.is_empty() || raw.len() > MAX_URL {
        return;
    }
    let parsed = if sitemap {
        Url::parse(raw)
    } else {
        base.join(raw)
    };
    let Ok(parsed) = parsed else { return };
    let Ok(url) = checked(parsed) else { return };
    if sitemap && url.host_str() != base.host_str() { return; }
    if batch.window.links.len() >= batch.limit {
        batch.window.next = Some(batch.position);
        return;
    }
    batch.position += 1;
    if batch.position > batch.skip && batch.seen.insert(url.clone()) {
        batch.window.links.push(url.into());
    }
}

#[derive(Clone, Copy)]
enum Field { Location(bool), Published }

#[cfg(test)]
fn discover(text: &str, base: &Url) -> Result<Vec<String>> {
    Ok(window(text,base,0,MAX_XML_LINKS)?.links)
}

pub(super) fn window(text: &str, base: &Url, skip:u32, limit:usize) -> Result<Window> {
    let mut xml = Reader::from_str(text);
    xml.config_mut().expand_empty_elements = true;
    let mut batch = Batch { window: Window::default(), seen: HashSet::new(),
        position: 0, skip, limit: limit.clamp(1, MAX_XML_LINKS) };
    let mut entry = None;
    let mut date = None;
    let mut path = Vec::<String>::new();
    let mut root = false;
    let mut capture = None;
    let mut value = String::new();
    loop {
        match xml.read_event()? {
            Event::DocType(_) => bail!("XML document types are not accepted"),
            Event::Start(tag) => {
                ensure!(path.len() < 64, "XML too deeply nested");
                if path.is_empty() {
                    ensure!(!root, "multiple XML roots");
                    root = true;
                }
                let name = tag.local_name();
                let name = from_utf8(name.as_ref())?;
                ensure!(name.len() <= 256, "XML name too long");
                // Mixed markup inside a loc/link must not splice a URL together.
                capture = None;
                let parent = path.last().map(String::as_str);
                let first = path.first().map(String::as_str);
                if entry.is_none() && matches!(name,"entry" | "item" | "url") {
                    entry = Some((path.len(),batch.window.links.len()));
                    date = None;
                }
                if batch.window.next.is_none() {
                    match (first, parent, name, path.len()) {
                        (Some("urlset"), Some("url"), "loc", 2)
                        | (Some("sitemapindex"), Some("sitemap"), "loc", 2) => {
                            capture = Some(Field::Location(true));
                        }
                        (Some("rss" | "RDF"), Some("item"), "link", _) => {
                            capture = Some(Field::Location(false));
                        }
                        (Some("rss" | "RDF"), Some("item"), "pubDate", _)
                        | (Some("feed" | "entry"), Some("entry"), "published", _)
                        | (Some("urlset"), Some("news"), "publication_date", 3) => {
                            capture = Some(Field::Published);
                        }
                        (Some("feed" | "entry"), Some("entry"), "link", _) => {
                            let mut href = None;
                            let mut alternate = true;
                            for (index, attr) in tag.attributes().enumerate() {
                                ensure!(index < 128, "too many link attributes");
                                let attr = attr?;
                                match attr.key.as_ref() {
                                    b"href" => {
                                        href = Some(
                                            attr.decode_and_unescape_value(xml.decoder())?
                                                .into_owned(),
                                        );
                                    }
                                    b"rel" => {
                                        alternate = attr
                                            .decode_and_unescape_value(xml.decoder())?
                                            == "alternate";
                                    }
                                    _ => {}
                                }
                            }
                            if let (true, Some(href)) = (alternate, href) {
                                admit(&mut batch, base, &href, false);
                            }
                        }
                        _ => {}
                    }
                }
                value.clear();
                path.push(name.to_owned());
            }
            Event::Text(t) if capture.is_some() => value.push_str(from_utf8(t.as_ref())?),
            Event::CData(t) if capture.is_some() => value.push_str(from_utf8(t.as_ref())?),
            Event::GeneralRef(entity) => {
                // quick-xml unescapes predefined and numeric references only.
                ensure!(entity.len() <= 32, "oversize XML reference");
                let token = format!("&{};", from_utf8(entity.as_ref())?);
                let decoded = unescape(&token)?;
                if capture.is_some() {
                    value.push_str(&decoded);
                }
            }
            Event::End(_) => {
                ensure!(path.pop().is_some(), "XML closing tag without opening tag");
                match capture.take() {
                    Some(Field::Location(sitemap)) => admit(&mut batch, base, &value, sitemap),
                    Some(Field::Published) => date = published(&value),
                    None => {}
                }
                if let Some((_,start)) = entry.filter(|(depth,_)| *depth==path.len()) {
                    // A syndicator cannot backdate or promote another origin's article.
                    if let Some(stamp) = date {
                        for link in &batch.window.links[start..] {
                            if Url::parse(link)?.origin()==base.origin() {
                                batch.window.dates.insert(link.clone(),stamp);
                            }
                        }
                    }
                    entry=None;
                }
            }
            Event::Eof => {
                ensure!(root && path.is_empty(), "incomplete XML document");
                return Ok(batch.window);
            }
            _ => {}
        }
        if value.len() > MAX_URL {
            capture = None;
            value.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(xml: &str) -> Result<Vec<String>> {
        discover(xml, &Url::parse("https://example.org/feed.xml")?)
    }

    #[test]
    fn sitemap_scope_and_escapes() {
        let links = read(
            "<urlset><url><loc>https://example.org/a?x=1&amp;y=2</loc>\
             <image:image><image:loc>https://example.org/b</image:loc></image:image></url>\
             <url><loc>https://other.org/</loc></url></urlset>",
        )
        .unwrap();
        assert_eq!(links, vec!["https://example.org/a?x=1&y=2"]);
        assert_eq!(read("<sitemapindex><sitemap><loc>https://example.org/f.xml</loc></sitemap></sitemapindex>").unwrap(),
            vec!["https://example.org/f.xml"]);
    }

    #[test]
    fn feed_dates_use_publication_only_and_stay_on_origin() -> Result<()> {
        let base=Url::parse("https://example.org/feed")?;
        let xml="<feed><entry><published>2023-01-01T00:00:00Z</published><link href='/a'/></entry>
            <entry><link href='https://other.example/a'/><published>2023-01-01</published></entry>
            <entry><link href='/b'/><updated>2023-01-02</updated></entry></feed>";
        let first=window(xml,&base,0,2)?;
        assert_eq!(first.next,Some(2));
        assert_eq!(first.dates.len(),1);
        assert_eq!(first.dates["https://example.org/a"],1672531200);
        let rest=window(xml,&base,2,2)?;
        assert_eq!(rest.links,["https://example.org/b"]);
        assert!(rest.dates.is_empty());
        assert!(rest.next.is_none());
        assert_eq!(published("Sun, 01 Jan 2023 00:00:00 +0000"),Some(1672531200));
        assert!(published("2999-01-01").is_none());
        Ok(())
    }

    #[test]
    fn syndication_and_safety() {
        let rss = "<rss><channel><item><link><![CDATA[ /new?a=1&b=2 ]]></link></item>\
                   <item><link>http://127.0.0.1/</link></item></channel></rss>";
        assert_eq!(read(rss).unwrap(), vec!["https://example.org/new?a=1&b=2"]);
        let atom = "<feed><entry><link href='https://other.org/a?x=1&amp;y=2'/>\
                    <link rel='self' href='/ignored'/></entry></feed>";
        assert_eq!(read(atom).unwrap(), vec!["https://other.org/a?x=1&y=2"]);
        assert!(read("<!DOCTYPE feed><feed/>").is_err());
        assert!(read("<urlset><url><loc>&unknown;</loc></url></urlset>").is_err());
        assert!(read("<rss><channel>").is_err());
    }
}
