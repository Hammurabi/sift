//! Streaming discovery for sitemaps, RSS and Atom. No DTDs or external entities.
use super::{checked, MAX_URL, MAX_XML_LINKS};
use anyhow::{bail, ensure, Result};
use quick_xml::{escape::unescape, events::Event, Reader};
use std::{collections::HashSet, str::from_utf8};
use url::Url;

fn admit(out: &mut Vec<String>, seen: &mut HashSet<Url>, base: &Url, raw: &str, sitemap: bool) {
    let raw = raw.trim();
    if out.len() >= MAX_XML_LINKS || raw.is_empty() || raw.len() > MAX_URL {
        return;
    }
    let parsed = if sitemap {
        Url::parse(raw)
    } else {
        base.join(raw)
    };
    let Ok(parsed) = parsed else { return };
    let Ok(url) = checked(parsed) else { return };
    if (!sitemap || url.host_str() == base.host_str()) && seen.insert(url.clone()) {
        out.push(url.into());
    }
}

pub(super) fn discover(text: &str, base: &Url) -> Result<Vec<String>> {
    let mut xml = Reader::from_str(text);
    xml.config_mut().expand_empty_elements = true;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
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
                if out.len() < MAX_XML_LINKS {
                    match (first, parent, name, path.len()) {
                        (Some("urlset"), Some("url"), "loc", 2)
                        | (Some("sitemapindex"), Some("sitemap"), "loc", 2) => {
                            capture = Some(true);
                        }
                        (Some("rss" | "RDF"), Some("item"), "link", _) => {
                            capture = Some(false);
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
                                admit(&mut out, &mut seen, base, &href, false);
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
                if let Some(sitemap) = capture.take() {
                    admit(&mut out, &mut seen, base, &value, sitemap);
                }
            }
            Event::Eof => {
                ensure!(root && path.is_empty(), "incomplete XML document");
                return Ok(out);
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
