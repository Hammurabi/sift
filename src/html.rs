//! Turns a web page into typed passages, links and metadata.

use scraper::{Html, Node, Selector};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Kind { Title = 0, Summary = 1, Heading = 2, Text = 3, List = 4, Table = 5, Code = 6, Quote = 7 }

impl From<u64> for Kind {
    fn from(v: u64) -> Self {
        use Kind::*;
        [Title, Summary, Heading, Text, List, Table, Code, Quote].get(v as usize).copied().unwrap_or(Text)
    }
}

impl Kind {
    pub fn name(v: u64) -> &'static str {
        ["title", "summary", "heading", "text", "list", "table", "code", "quote"].get(v as usize).unwrap_or(&"text")
    }
}

#[derive(Debug, Clone)]
pub struct Passage { pub kind: Kind, pub heading: String, pub text: String }

#[derive(Debug, Default)]
pub struct Page {
    pub title: String,
    pub lang: String,
    pub published: String,
    pub canonical: Option<Url>,
    pub noindex: bool,
    pub passages: Vec<Passage>,
    pub links: Vec<Url>,
    pub feeds: Vec<Url>,
}

const TARGET: usize = 700;
const LONGEST: usize = 1_200;
const MAX_PASSAGES: usize = 400;

/// Decode using the header, BOM or the document's own declaration.
pub fn decode(raw: &[u8], content_type: &str) -> String {
    let label = |s: &str| {
        let low = s.to_ascii_lowercase();
        let at = low.find("charset")? + 7;
        let v = low[at..].trim_start().strip_prefix('=')?.trim_start().trim_start_matches(['"', '\'']);
        let end = v.find(|c: char| !(c.is_ascii_alphanumeric() || "-_:".contains(c))).unwrap_or(v.len());
        encoding_rs::Encoding::for_label(v[..end].as_bytes())
    };
    let enc = label(content_type)
        .or_else(|| label(&String::from_utf8_lossy(&raw[..raw.len().min(2048)])))
        .unwrap_or(encoding_rs::UTF_8);
    enc.decode(raw).0.into_owned()
}

fn squash(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for w in s.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()) {
        if !out.is_empty() { out.push(' '); }
        out.push_str(w);
    }
    out
}

fn block(tag: &str) -> Option<Kind> {
    Some(match tag {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => Kind::Heading,
        "li" | "dt" | "dd" => Kind::List,
        "tr" => Kind::Table,
        "pre" => Kind::Code,
        "blockquote" => Kind::Quote,
        "p" | "div" | "section" | "article" | "main" | "ul" | "ol" | "dl" | "table" | "tbody" | "thead"
        | "figcaption" | "figure" | "details" | "summary" | "body" | "address" | "hgroup" | "header" => Kind::Text,
        _ => return None,
    })
}

const SKIP: &[&str] = &["script", "style", "noscript", "template", "svg", "iframe", "nav", "footer", "aside",
    "form", "button", "select", "textarea", "dialog", "canvas", "video", "audio", "math", "head"];

#[derive(Default)]
struct Blocks { out: Vec<(Kind, String)>, buf: String, linked: usize }

impl Blocks {
    fn flush(&mut self, kind: Kind) {
        let text = squash(&self.buf);
        let linked = std::mem::take(&mut self.linked);
        self.buf.clear();
        if !text.chars().any(char::is_alphanumeric) { return; }
        // Menus are mostly link text. Headings may legitimately be links.
        if kind != Kind::Heading && linked * 10 > text.len() * 7 && text.len() < 400 { return; }
        self.out.push((kind, text));
    }
}

fn blocks(root: ego_tree::NodeRef<'_, Node>, all: bool) -> Vec<(Kind, String)> {
    use ego_tree::iter::Edge;
    let mut b = Blocks::default();
    let (mut skip, mut links) = (0usize, 0usize);
    let mut kinds = vec![Kind::Text];
    for edge in root.traverse() {
        match edge {
            Edge::Open(n) => match n.value() {
                Node::Text(t) if skip == 0 => {
                    if links > 0 { b.linked += squash(&t).len(); }
                    b.buf.push_str(&t);
                }
                Node::Element(e) => {
                    let name = e.name();
                    if skip > 0 || SKIP.contains(&name) && !(all && name == "form") || e.attr("hidden").is_some()
                        || e.attr("aria-hidden") == Some("true") { skip += 1; continue; }
                    if name == "a" { links += 1; }
                    if let Some(k) = block(name) {
                        b.flush(*kinds.last().unwrap());
                        // A paragraph inside a list item or quote keeps the outer type.
                        let outer = *kinds.last().unwrap();
                        kinds.push(if k == Kind::Text && outer != Kind::Heading { outer } else { k });
                    } else if matches!(name, "br" | "td" | "th" | "img") { b.buf.push(' '); }
                }
                _ => {}
            },
            Edge::Close(n) => if let Node::Element(e) = n.value() {
                if skip > 0 { skip -= 1; continue; }
                if e.name() == "a" { links = links.saturating_sub(1); }
                if block(e.name()).is_some() {
                    b.flush(*kinds.last().unwrap());
                    if kinds.len() > 1 { kinds.pop(); }
                }
            },
        }
    }
    b.flush(Kind::Text);
    b.out
}

/// The text blocks of an HTML fragment, such as a forum post body.
pub fn fragment(html: &str) -> Vec<(Kind, String)> {
    let doc = Html::parse_fragment(html);
    blocks(*doc.root_element(), true)
}

/// Split long text at sentence ends, or at a word when no sentence ends in time.
pub fn split(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text.trim();
    while rest.len() > LONGEST {
        let (mut sentence, mut word, mut hard) = (0, 0, 0);
        let mut previous = ' ';
        for (i, c) in rest.char_indices() {
            if i > LONGEST { break; }
            hard = i;
            if c.is_whitespace() {
                word = i;
                if matches!(previous, '.' | '!' | '?' | '؟' | '۔' | ':' | ';' | '؛') && (i >= TARGET / 2) && (sentence == 0 || i <= TARGET) { sentence = i; }
            } else if matches!(c, '。' | '！' | '？') && i >= TARGET / 2 && (sentence == 0 || i <= TARGET) {
                sentence = i + c.len_utf8();
            }
            previous = c;
        }
        let at = [sentence, word, hard].into_iter().find(|v| *v > 0).unwrap_or(rest.len());
        out.push(rest[..at].trim_end());
        rest = rest[at..].trim_start();
    }
    if !rest.is_empty() { out.push(rest); }
    out
}

/// Join small neighbours of one kind and split long blocks.
pub fn passages(title: &str, summary: &str, blocks: impl IntoIterator<Item = (Kind, String)>) -> Vec<Passage> {
    let mut out: Vec<Passage> = Vec::new();
    let mut heading = String::new();
    if !title.is_empty() { out.push(Passage { kind: Kind::Title, heading: String::new(), text: title.to_owned() }); }
    if !summary.is_empty() && summary != title {
        for s in split(summary).into_iter().take(4) {
            out.push(Passage { kind: Kind::Summary, heading: String::new(), text: s.to_owned() });
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut open = false;
    for (kind, text) in blocks {
        if out.len() >= MAX_PASSAGES { break; }
        if text == title || !seen.insert(text.clone()) { continue; }
        if kind == Kind::Heading {
            heading = text.chars().take(200).collect();
            open = false;
            // The heading is searchable through every passage below it.
            continue;
        }
        if let (true, Some(last)) = (open, out.last_mut()) {
            if last.kind == kind && last.text.len() + text.len() < TARGET && (last.text.len() < 250 || text.len() < 250) {
                last.text.push(if matches!(kind, Kind::List | Kind::Table | Kind::Code) { '\n' } else { ' ' });
                last.text.push_str(&text);
                continue;
            }
        }
        for part in split(&text) {
            out.push(Passage { kind, heading: heading.clone(), text: part.to_owned() });
        }
        open = true;
    }
    // Fragments such as "Share" or "3 min read" carry nothing on their own.
    out.retain(|p| p.kind == Kind::Title || p.text.chars().count() >= 25 || !p.heading.is_empty() && p.text.chars().count() >= 12);
    out
}

pub fn parse(url: &Url, text: &str) -> Page {
    let doc = Html::parse_document(text);
    let all = |css: &str| Selector::parse(css).ok().map(|s| doc.select(&s).collect::<Vec<_>>()).unwrap_or_default();
    let meta = |names: &[&str]| names.iter().find_map(|n| {
        all(&format!("meta[name='{n}'],meta[property='{n}'],meta[itemprop='{n}']")).into_iter()
            .filter_map(|e| e.value().attr("content")).map(squash).find(|s| !s.is_empty())
    }).unwrap_or_default();
    let mut page = Page::default();
    let base = all("base[href]").first().and_then(|e| url.join(e.value().attr("href")?).ok()).unwrap_or_else(|| url.clone());
    page.title = all("title").first().map(|e| squash(&e.text().collect::<String>())).filter(|s| !s.is_empty())
        .unwrap_or_else(|| meta(&["og:title"]));
    let heads = all("h1");
    if page.title.is_empty() { page.title = heads.first().map(|e| squash(&e.text().collect::<String>())).unwrap_or_default(); }
    page.title = page.title.chars().take(300).collect();
    page.lang = all("html[lang]").first().and_then(|e| e.value().attr("lang"))
        .map(|l| l.split(['-', '_']).next().unwrap_or("").to_ascii_lowercase()).filter(|l| l.len() <= 3).unwrap_or_default();
    page.published = meta(&["article:published_time", "datePublished", "citation_publication_date", "date", "dc.date"]).chars().take(10).collect();
    let robots = format!("{},{}", meta(&["robots"]), meta(&["skimbot"])).to_ascii_lowercase();
    page.noindex = robots.contains("noindex") || robots.contains("none");
    let link = |raw: &str| { let mut u = base.join(raw.trim()).ok()?; u.set_fragment(None); (u.as_str().len() <= 1024).then_some(u) };
    page.canonical = all("link[rel='canonical'][href]").first().and_then(|e| link(e.value().attr("href")?));
    page.feeds = all("link[rel='alternate'][href]").into_iter()
        .filter(|e| e.value().attr("type").is_some_and(|t| t.contains("rss") || t.contains("atom")))
        .filter_map(|e| link(e.value().attr("href")?)).take(10).collect();
    if !(robots.contains("nofollow") || robots.contains("none")) {
        let mut seen = std::collections::HashSet::new();
        page.links = all("a[href]").into_iter()
            .filter(|e| !e.value().attr("rel").is_some_and(|r| r.contains("nofollow")))
            .filter_map(|e| link(e.value().attr("href")?)).filter(|u| seen.insert(u.clone())).take(1_000).collect();
    }
    let size = |b: &[(Kind, String)]| b.iter().map(|(_, t)| t.len()).sum::<usize>();
    let body = all("body").first().map(|e| blocks(**e, false)).unwrap_or_default();
    // Prefer the declared main content when it holds a fair share of the text.
    let best = all("main,[role='main'],article").into_iter().take(20).map(|e| blocks(*e, true)).max_by_key(|b| size(b));
    let chosen = match best { Some(b) if size(&b) >= 200 && size(&b) * 4 >= size(&body) => b, _ => body };
    page.passages = passages(&page.title, &meta(&["description", "og:description"]), chosen);
    page
}

/// Every value of `<tag>` in a feed or sitemap, with the enclosing item's date.
/// Deliberately lenient, because real feeds are often not valid XML.
pub fn entries(text: &str) -> Vec<(String, String)> {
    fn clean(s: &str) -> String {
        let s = s.trim();
        let s = s.strip_prefix("<![CDATA[").and_then(|x| x.strip_suffix("]]>")).unwrap_or(s);
        s.trim().replace("&amp;", "&").replace("&#38;", "&")
    }
    let mut out: Vec<(String, String)> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find('<') {
        rest = &rest[at + 1..];
        if let Some(r) = rest.strip_prefix("!--") { rest = r.split_once("-->").map_or("", |x| x.1); continue; }
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[..end];
        let name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or("").to_ascii_lowercase();
        let value = |r: &str| r[end + 1..].find("</").map(|e| clean(&r[end + 1..end + 1 + e])).unwrap_or_default();
        match name.as_str() {
            "loc" | "link" if !tag.ends_with('/') && !tag.contains("href") => {
                let v = value(rest);
                if v.starts_with("http") { out.push((v, String::new())); }
            }
            "link" if !tag.contains("rel=") || tag.contains("alternate") => {
                if let Some((_, v)) = tag.split_once("href=") {
                    let q = v.chars().next().unwrap_or('"');
                    let v = clean(v[q.len_utf8().min(v.len())..].split(q).next().unwrap_or(""));
                    if v.starts_with("http") { out.push((v, String::new())); }
                }
            }
            "lastmod" | "updated" | "news:publication_date" => if let Some(l) = out.last_mut() {
                let v = value(rest);
                if l.1.is_empty() { l.1 = v; }
            },
            _ => {}
        }
        rest = &rest[end + 1..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_passages_without_menus() {
        let u = Url::parse("https://example.org/a/").unwrap();
        let p = parse(&u, r#"<html lang="en-GB"><head><title>Ramadan  recipes</title><meta name=description content="Four easy dishes for iftar this year">
            <link rel=alternate type="application/rss+xml" href="/feed"></head><body><nav><a href="/x">Home and menu things here</a></nav>
            <main><h1>Ramadan recipes</h1><h2>Lentil soup</h2><p>Soak the lentils <b>overnight</b>, then simmer them with cumin and onions.</p>
            <ul><li>500 g red lentils</li><li>2 onions, chopped</li></ul>
            <h2>Dates</h2><p>Stuff the dates with walnuts and serve them cold with yoghurt.</p></main><script>var x="no";</script>
            <footer>Copyright forever and ever to everyone</footer></body></html>"#);
        assert_eq!((p.title.as_str(), p.lang.as_str()), ("Ramadan recipes", "en"));
        let got: Vec<_> = p.passages.iter().map(|x| (x.kind, x.heading.as_str(), x.text.as_str())).collect();
        assert_eq!(got, vec![
            (Kind::Title, "", "Ramadan recipes"),
            (Kind::Summary, "", "Four easy dishes for iftar this year"),
            (Kind::Text, "Lentil soup", "Soak the lentils overnight, then simmer them with cumin and onions."),
            (Kind::List, "Lentil soup", "500 g red lentils\n2 onions, chopped"),
            (Kind::Text, "Dates", "Stuff the dates with walnuts and serve them cold with yoghurt."),
        ]);
        assert_eq!(p.feeds[0].as_str(), "https://example.org/feed");
        assert_eq!(p.links[0].as_str(), "https://example.org/x");
    }

    #[test]
    fn splitting_loses_nothing_and_respects_characters() {
        for text in ["كلمة عربية طويلة. ".repeat(300), "漢字".repeat(900), "a".repeat(5000), "One two three. ".repeat(200)] {
            let parts = split(&text);
            assert!(parts.iter().all(|p| p.len() <= LONGEST + 4 && !p.is_empty()));
            let flat = |s: &str| s.split_whitespace().collect::<String>();
            assert_eq!(flat(&parts.concat()), flat(&text));
        }
    }

    #[test]
    fn declared_charsets() {
        assert_eq!(decode(&[0xe3, 0xd1, 0xcd, 0xc8, 0xc7], "text/html; charset=windows-1256"), "مرحبا");
        let mut raw = b"<meta charset='windows-1256'>".to_vec();
        raw.extend([0xe3, 0xd1]);
        assert!(decode(&raw, "text/html").ends_with("مر"));
    }

    #[test]
    fn feeds_and_sitemaps() {
        let s = entries("<urlset><url><loc>https://a.org/1?x=1&amp;y=2</loc><lastmod>2026-01-02</lastmod></url><!-- <loc>https://no</loc> --></urlset>");
        assert_eq!(s, vec![("https://a.org/1?x=1&y=2".into(), "2026-01-02".into())]);
        let f = entries("<rss><item><link><![CDATA[https://a.org/2]]></link></item></rss><entry><link rel=\"alternate\" href=\"https://a.org/3\"/><updated>2026</updated></entry>");
        assert_eq!(f, vec![("https://a.org/2".into(), "".into()), ("https://a.org/3".into(), "2026".into())]);
        entries("<link href=><loc><"); entries("<link href=é");
    }
}
