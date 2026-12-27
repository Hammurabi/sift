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

/// Roles that mark page furniture rather than content.
const JUNK_ROLES: &[&str] = &["navigation", "banner", "contentinfo", "complementary", "search", "menu", "menubar", "toolbar", "tooltip"];

/// Words in a class or id that mark banners, popups, related links, sharing, comments and ads.
const JUNK_WORDS: &[&str] = &[
    "cookie", "cookies", "consent", "gdpr", "ccpa", "onetrust", "cookiebar", "newsletter", "subscribe", "subscription", "signup",
    "related", "recommended", "recommendations", "recirc", "recirculation",
    "outbrain", "taboola", "promo", "sponsor", "sponsored", "advert", "advertisement", "ad", "ads", "adslot", "dfp",
    "share", "sharing", "social", "sharebar", "comments", "commentlist", "disqus", "respond", "sidebar", "breadcrumb", "breadcrumbs",
    "masthead", "navbar", "menu", "toolbar", "skiplink", "banner", "trending", "popular", "mostread",
];

/// Joined phrases that the word list would miss, such as "you-may-also-like".
const JUNK_PHRASES: &[&str] = &["youmayalsolike", "youmightalsolike", "mayalsolike", "readmore", "readnext", "morestories",
    "moreonthis", "alsoread", "siteheader", "sitefooter", "globalheader", "globalfooter", "pagefooter", "cookienotice"];

/// Whether an element is furniture by its role, class or id. Inline styles are
/// not judged: closed FAQ answers, tabs and accordions hide real content with them. The page's
/// main containers are never judged this way, because their classes often
/// mention sidebars or comments that are elsewhere on the page.
fn junk(e: &scraper::node::Element) -> bool {
    let name = e.name();
    if matches!(name, "html" | "body" | "main" | "article") { return false; }
    if e.attr("role").is_some_and(|r| JUNK_ROLES.contains(&r.trim().to_ascii_lowercase().as_str())) { return true; }
    let names = format!("{} {}", e.attr("class").unwrap_or(""), e.attr("id").unwrap_or("")).to_ascii_lowercase();
    // Utility classes such as "md:grid-cols-sidebar" or "ad-free:xl:h-[540px]" describe layout, not purpose.
    names.split_whitespace().filter(|n| !n.contains([':', '[', '/'])).any(|n| {
        let joined: String = n.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        JUNK_PHRASES.iter().any(|p| joined.contains(p))
            || n.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| JUNK_WORDS.contains(&w))
    })
}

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

/// The text blocks under `root`, without page furniture. A page whose content
/// sits in a container that only looks like furniture is read again without
/// the class and role hints, so content is never lost to a badly named wrapper.
fn blocks(root: ego_tree::NodeRef<'_, Node>, all: bool) -> Vec<(Kind, String)> {
    let size = |b: &[(Kind, String)]| b.iter().map(|(_, t)| t.len()).sum::<usize>();
    let tidy = read(root, all, true);
    if size(&tidy) >= 500 { return tidy; }
    let plain = read(root, all, false);
    if size(&tidy) < 200 || size(&plain) > 4 * size(&tidy) { plain } else { tidy }
}

fn read(root: ego_tree::NodeRef<'_, Node>, all: bool, hints: bool) -> Vec<(Kind, String)> {
    use ego_tree::iter::Edge;
    let mut b = Blocks::default();
    let (mut skip, mut links, mut inside, mut code) = (0usize, 0usize, 0usize, 0usize);
    let mut kinds = vec![Kind::Text];
    for edge in root.traverse() {
        match edge {
            Edge::Open(n) => match n.value() {
                Node::Text(t) if skip == 0 => {
                    if links > 0 { b.linked += squash(&t).len(); }
                    // Inline code such as `<code>&lt;div class="box"&gt;</code>` is an example, not leaked markup.
                    if code > 0 { b.buf.push_str(&shield(&t)); } else { b.buf.push_str(&t); }
                }
                Node::Element(e) => {
                    let name = e.name();
                    // A header inside an article holds its title and byline; one outside is the site's.
                    let furniture = hints && (junk(e) || name == "header" && inside == 0 && !all);
                    if skip > 0 || SKIP.contains(&name) && !(all && name == "form") || e.attr("hidden").is_some()
                        || e.attr("aria-hidden") == Some("true") || furniture { skip += 1; continue; }
                    if matches!(name, "article" | "main") { inside += 1; }
                    if name == "a" { links += 1; }
                    if CODE.contains(&name) { code += 1; }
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
                if CODE.contains(&e.name()) { code = code.saturating_sub(1); }
                if matches!(e.name(), "article" | "main") { inside = inside.saturating_sub(1); }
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

/// Elements whose text is literal, even inside a sentence.
const CODE: &[&str] = &["code", "kbd", "samp", "pre", "tt", "var", "xmp", "listing", "plaintext"];

/// Stand-ins for `<` and `&` in text that must reach the index as written, such as inline
/// code and plain text files. They live only between reading a page and storing it.
const LT: char = '\u{E000}';
const AMP: char = '\u{E001}';

fn shield(s: &str) -> String { s.replace('<', &LT.to_string()).replace('&', &AMP.to_string()) }

/// Text as it is stored: markup left by the site removed, examples and code kept as written.
pub fn finish(text: &str, kind: Kind) -> String {
    let s = plain(text, kind);
    if s.contains([LT, AMP]) { s.replace(LT, "<").replace(AMP, "&") } else { s }
}

/// A page served as plain text, such as an RFC or a file in a repository, which is never read as HTML.
pub fn text_file(url: &Url, text: &str) -> Page {
    let name = url.path_segments().and_then(|mut p| p.next_back().map(str::to_owned)).filter(|n| !n.is_empty()).unwrap_or_else(|| url.host_str().unwrap_or("").to_owned());
    let first = text.lines().map(str::trim).find(|l| l.chars().any(char::is_alphanumeric)).unwrap_or("");
    // A first line that is markup, code or a header laid out in columns says less than the file's name.
    let telling = !first.is_empty() && first.chars().count() <= 120 && !first.contains("   ") && !first.starts_with(['<', '{', '[', '#', '/', '*', '-', '='])
        && !first.contains([';', '{', '}', '=']);
    let title: String = if telling { squash(first) } else { name };
    let blocks = text.split("\n\n").map(|b| b.lines().map(str::trim_end).collect::<Vec<_>>().join("\n"))
        .filter(|b| b.chars().any(char::is_alphanumeric)).map(|b| (Kind::Text, shield(&squash(&b))));
    Page { title: shield(&title.chars().take(300).collect::<String>()), passages: passages(&shield(&title), "", blocks), ..Page::default() }
}

/// A fetched page by its type: plain text as it is, everything else as HTML. As in a browser,
/// a file sent as text/plain is never read as HTML, even when it holds HTML, as raw files in repositories do.
pub fn read_any(url: &Url, text: &str, kind: &str) -> Page {
    if kind.to_ascii_lowercase().contains("text/plain") { text_file(url, text) } else { parse(url, text) }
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

/// Text a site repeats on most of its pages: footers, disclaimers, author
/// boxes and banners that no tag or class gives away. Kept per site, in memory.
#[derive(Default)]
pub struct Repeats { pages: u32, texts: std::collections::HashMap<u64, (u32, u32)> }

impl Repeats {
    /// Pages of a site seen before anything is judged as repeated.
    const SETTLE: u32 = 20;
    /// Pages a passage must be on, and the share of the site's pages.
    const LEAST: u32 = 10;
    const SHARE: u32 = 30;
    const KEEP: usize = 8_000;

    /// Count this page's passages and drop the ones the site repeats everywhere.
    /// A teaser shown on a few listing pages stays: it is not on most pages.
    pub fn sift(&mut self, url: &str, passages: &mut Vec<Passage>) {
        use std::hash::{Hash, Hasher};
        let key = |s: &str| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            // Dates and counters change from page to page in otherwise identical text.
            for c in s.chars().filter(|c| c.is_alphabetic()) { c.to_lowercase().for_each(|c| c.hash(&mut h)); }
            h.finish()
        };
        let page = { let mut h = std::collections::hash_map::DefaultHasher::new(); url.hash(&mut h); (h.finish() as u32).max(1) };
        self.pages += 1;
        let mut counts = Vec::with_capacity(passages.len());
        for p in passages.iter() {
            if p.kind == Kind::Title { counts.push(0); continue; }
            let e = self.texts.entry(key(&p.text)).or_insert((0, 0));
            if e.1 != page { (e.0, e.1) = (e.0 + 1, page); }
            counts.push(e.0);
        }
        if self.texts.len() > Self::KEEP {
            let mut least = 2;
            while self.texts.len() > Self::KEEP / 2 { self.texts.retain(|_, v| v.0 >= least); least += 1; }
        }
        if self.pages < Self::SETTLE { return; }
        let pages = self.pages;
        let mut i = 0;
        passages.retain(|_| { let n = counts[i]; i += 1; !(n >= Self::LEAST && n * 100 >= pages * Self::SHARE) });
    }
}

/// Character references resolved: named ones that sites commonly double-escape, and numbers.
pub fn unescape(s: &str) -> String {
    if !s.contains('&') { return s.to_owned(); }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest.bytes().take(12).position(|b| b == b';');
        let c = end.and_then(|e| match &rest[1..e] {
            "amp" => Some('&'), "lt" => Some('<'), "gt" => Some('>'), "quot" => Some('"'), "apos" => Some('\''), "nbsp" => Some('\u{a0}'),
            "rsquo" => Some('\u{2019}'), "lsquo" => Some('\u{2018}'), "rdquo" => Some('\u{201d}'), "ldquo" => Some('\u{201c}'),
            "ndash" => Some('\u{2013}'), "mdash" => Some('\u{2014}'), "hellip" => Some('\u{2026}'), "copy" => Some('\u{a9}'),
            "reg" => Some('\u{ae}'), "trade" => Some('\u{2122}'), "laquo" => Some('\u{ab}'), "raquo" => Some('\u{bb}'),
            "rlm" => Some('\u{200f}'), "lrm" => Some('\u{200e}'), "zwnj" => Some('\u{200c}'), "zwj" => Some('\u{200d}'),
            e => e.strip_prefix("#x").or_else(|| e.strip_prefix("#X")).map(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| e.strip_prefix('#').map(|d| d.parse().ok())).flatten().and_then(char::from_u32),
        });
        // A number may also end without its semicolon, as in `Volumes&#93. ABC-CLIO`.
        let digits = rest.as_bytes().iter().skip(2).take_while(|b| b.is_ascii_digit()).count();
        let bare = (c.is_none() && rest.starts_with("&#") && (2..=7).contains(&(digits + 1)) && digits > 0
            && !rest.as_bytes().get(2 + digits).is_some_and(|b| b.is_ascii_alphanumeric()))
            .then(|| rest[2..2 + digits].parse().ok().and_then(char::from_u32)).flatten();
        match (c, end, bare) {
            (Some(c), Some(e), _) => { out.push(c); rest = &rest[e + 1..]; }
            (_, _, Some(c)) => { out.push(c); rest = &rest[2 + digits..]; }
            _ => { out.push('&'); rest = &rest[1..]; }
        }
    }
    out.push_str(rest);
    out
}

/// Elements whose tags are dropped without a space, because they sit inside words and sentences.
/// `<s>` and `<q>` are left out: in text they are far more often sentence tokens, as in `<s> I love you </s>`.
const INLINE: &[&str] = &["a", "abbr", "b", "big", "cite", "code", "del", "em", "font", "i", "ins", "kbd", "mark", "samp",
    "small", "span", "strike", "strong", "sub", "sup", "tt", "u", "var", "time", "label", "scp", "nobr", "bdi", "bdo",
    "italic", "bold", "sc", "underline", "monospace", "inline-formula", "named-content", "ext-link", "xref"];
/// Elements that are never closed.
/// Without attributes, only these are surely markup: a bare `<input>` is usually a tutorial naming it.
const VOID: &[&str] = &["br", "hr", "wbr"];
/// The prefixes of journal and formula markup, such as `<jats:p>` and `<mml:mi>`.
const PREFIXES: &[&str] = &["jats", "mml", "xhtml"];

/// The end of a tag's attributes, such as ` href="/a" rel=nofollow>`, or None when the text is not
/// attributes at all, as in `<tr X^{p}>`. A tag cut off at the end of the text ends there.
fn attributes(s: &str) -> Option<(usize, bool)> {
    let b = s.as_bytes();
    let (mut i, mut any) = (0, false);
    let name = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':' | b'.' | b'@');
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
        if i >= b.len() { return any.then_some((b.len(), any)); }
        match b[i] {
            b'>' => return Some((i + 1, any)),
            b'/' if b.get(i + 1) == Some(&b'>') => return Some((i + 2, any)),
            c if c.is_ascii_alphabetic() || c == b'_' || c == b'@' => {}
            _ => return None,
        }
        while i < b.len() && name(b[i]) { i += 1; }
        any = true;
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() { j += 1; }
        if b.get(j) != Some(&b'=') { continue; }
        i = j + 1;
        while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
        match b.get(i) {
            Some(&q) if q == b'"' || q == b'\'' => match s[i + 1..].find(q as char) { Some(e) => i += e + 2, None => return Some((b.len(), any)) },
            Some(_) => while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'>' | b'<' | b'"' | b'\'' | b'`') { i += 1; },
            None => return Some((b.len(), any)),
        }
        if i > 2_000 { return None; }
    }
}

/// The length of the tag at the start of `s`, and whether it stands between words, when
/// it is markup and not text such as `x <a> y` in a formula. `lower` is the whole text in
/// lower case: a tag without attributes counts only when it is closed there, or never is closed.
fn tag(s: &str, lower: &str, title: bool) -> Option<(usize, bool)> {
    let b = s.as_bytes();
    if s.starts_with("<!--") { return Some((s.find("-->").map_or(s.len(), |e| e + 3), true)); }
    let close = b.get(1) == Some(&b'/');
    let start = 1 + close as usize;
    let len = b[start..].iter().position(|c| !(c.is_ascii_alphanumeric() || *c == b':' || *c == b'-')).unwrap_or(b.len() - start);
    let name = s[start..start + len].to_ascii_lowercase();
    if name.is_empty() || !name.as_bytes()[0].is_ascii_alphabetic() { return None; }
    let local = match name.split_once(':') {
        Some((p, l)) if PREFIXES.contains(&p) && !l.is_empty() => l,
        Some(_) => return None,
        None => name.as_str(),
    };
    let spaced = if INLINE.contains(&local) { false } else if BLOCK.contains(&local) || local != name { true } else { return None };
    // A title names things such as `<input type="button">`; only formatting leaks into one, as in `<i>E. coli</i>`.
    if title && spaced && local == name { return None; }
    // Attributes follow a space, as in `<a href=…>`; `<B_z>` and `<u_t>` are mean values.
    if !matches!(b.get(start + len), Some(c) if *c == b'>' || *c == b'/' || c.is_ascii_whitespace()) && start + len < b.len() { return None; }
    let (end, _) = attributes(&s[start + len..])?;
    let inner = &s[start + len..start + len + end];
    let end = start + len + end;
    // Only attributes with values are telling: `<Section D.1>` is a heading in a book.
    let valued = inner.contains('=');
    let closed_here = inner.trim_end_matches('>').trim_end().ends_with('/');
    if !(valued || closed_here || local != name) {
        let counted = if close { name.len() > 1 || lower.contains(&format!("<{name}>")) || lower.contains(&format!("<{name} ")) }
            else { VOID.contains(&local) || lower.contains(&format!("</{name}>")) };
        if !counted { return None; }
    }
    Some((end, spaced))
}
/// Elements whose tags become a space.
const BLOCK: &[&str] = &["address", "article", "aside", "blockquote", "body", "br", "button", "caption", "center", "col", "colgroup",
    "dd", "div", "dl", "dt", "figcaption", "figure", "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "head", "header", "hr",
    "html", "iframe", "img", "input", "li", "link", "main", "meta", "nav", "noscript", "ol", "option", "p", "picture", "pre",
    "section", "select", "source", "table", "tbody", "td", "textarea", "tfoot", "th", "thead", "title", "tr", "ul", "wbr", "svg", "path",
    "video", "audio", "track", "embed", "object", "param", "canvas", "area", "map", "fieldset", "legend", "summary", "details", "dialog"];

/// Text that a site or a dump left with HTML in it, such as escaped tags in a description or
/// `&amp;` in a forum post, as plain text. Code is only ever given back as it came.
pub fn plain(text: &str, kind: Kind) -> String {
    if kind == Kind::Code || !text.contains(['<', '&']) { return text.to_owned(); }
    let mut s = unescape(text);
    // A twice-escaped `&amp;lt;p&amp;gt;` needs a second pass.
    if s.contains("&lt;") || s.contains("&amp;") || s.contains("&quot;") || s.contains("&#") { s = unescape(&s); }
    if !s.contains('<') { return s; }
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    let mut cut = false;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        match tag(rest, &lower, kind == Kind::Title) {
            Some((n, spaced)) => {
                if spaced && !out.ends_with([' ', '\n']) { out.push(' '); }
                rest = &rest[n..];
                cut = true;
            }
            None => { out.push('<'); rest = &rest[1..]; }
        }
    }
    out.push_str(rest);
    if !cut { return out; }
    // Collapse the spaces left behind, keeping the line breaks of lists and tables.
    out.split('\n').map(|l| l.split([' ', '\t']).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup_left_in_text() {
        let t = |s: &str| plain(s, Kind::Text);
        assert_eq!(t("Hybrid (Physical &amp; Virtual)"), "Hybrid (Physical & Virtual)");
        assert_eq!(t("one of the best <br><small>US News 2026</small> and"), "one of the best US News 2026 and");
        assert_eq!(t("Read <a href=\"https://x.org/a\" rel=\"nofollow\">the report</a> now"), "Read the report now");
        assert_eq!(t("&lt;p&gt;Escaped twice &amp;amp; shown&lt;/p&gt;"), "Escaped twice & shown");
        assert_eq!(t("Tag en uddannelse.<br>Vi guider dig"), "Tag en uddannelse. Vi guider dig");
        assert_eq!(t("We study <jats:italic>E. coli</jats:italic> growth.<jats:p>Next part"), "We study E. coli growth. Next part");
        assert_eq!(t("To whom thus <i>Eve</i> repli’d"), "To whom thus Eve repli’d");
        assert_eq!(t("a note <!-- hidden --> here"), "a note here");
        assert_eq!(t("See the list <a href=\"https://example.org/very/long"), "See the list");
        assert_eq!(t("10<sup>9</sup> stars"), "109 stars");
        assert_eq!(t("L&#039;Orient-Le-Jour"), "L'Orient-Le-Jour");
        // Formulas and comparisons are text, not markup.
        for s in ["with mean <b> = 31.4 km/s", "the average value <a>. These", "k<i$ or $k>j$", "domain “B <A” and “A> B”",
                  "when x < 3 and y > 2", "<u, v\\right>", "<ρ> on the expectation", "List<String> items", "a <= b",
                  "help: <http://www.gnu.org/software/coreutils/> Full", "moments T_M=<Tr (t^+t)^M> are", "correlators <tr X^{p}> and",
                  "You input <s> I love you </s>.", "BOS ID 0 (</s>) 0 (<s>)", "(the brown fox): <DT>?<NN>+.", "$~0<p \\leq 1$, can we",
                  "$$\\forall k<s \\ \\left(Pr[M = x] > 2^{-k}$$", "World Bank <p>see International", "<Section 2.1> Getting Over", "level: <B_z>=-450+-93 G.", "analyses of $<p_t>$ data",
                  "<Section D.1> Basic Commands", "Used primarily on <input> elements", "You can use <em> tags for emphasis."] {
            assert_eq!(t(s), s);
        }
        assert_eq!(plain("x = &lt;div&gt;", Kind::Code), "x = &lt;div&gt;");
        assert_eq!(t("one\ntwo <br> three"), "one\ntwo three");
        assert_eq!(t("[4 Volumes&#93. ABC-CLIO"), "[4 Volumes]. ABC-CLIO");
        assert_eq!(t("<div itemscope> <h1>Avatar</h1> <span>Director</span></div>"), "Avatar Director");
        assert_eq!(t("Late Paleocene CO<sub>2</sub> drawdown"), "Late Paleocene CO2 drawdown");
        assert_eq!(t("Alan Cole. <meta /> Mitchell"), "Alan Cole. Mitchell");
        assert_eq!(plain("<input type=\"button\"> - HTML | MDN", Kind::Title), "<input type=\"button\"> - HTML | MDN");
        assert_eq!(plain("Growth of <i>Escherichia coli</i> in &amp;amp; out", Kind::Title), "Growth of Escherichia coli in & out");
        assert_eq!(t("Embed <iframe src=\"https://www.npr.org/player/embed/1\" width=\"100%\""), "Embed");
    }

    #[test]
    fn examples_are_kept() {
        let u = Url::parse("https://example.org/guide").unwrap();
        let p = parse(&u, r#"<html><body><main><p>Wrap the card in <code>&lt;div class="box"&gt;</code> and use <kbd>&lt;br&gt;</kbd> for breaks, as a <code>&lt;button&gt;</code> or <code>&lt;input type="button"&gt;</code> does.</p>
            <p>The site itself left this in: &lt;a href="https://example.org/x"&gt;read more&lt;/a&gt; and Physical &amp;amp; Virtual events for everyone this year.</p>
            <pre>&lt;p class="lead"&gt;Hello&lt;/p&gt;</pre></main></body></html>"#);
        let text: Vec<String> = p.passages.iter().map(|x| finish(&x.text, x.kind)).collect();
        assert!(text.iter().any(|t| t.contains(r#"Wrap the card in <div class="box"> and use <br> for breaks, as a <button> or <input type="button"> does."#)), "{text:?}");
        assert!(text.iter().any(|t| t.contains("The site itself left this in: read more and Physical & Virtual events")), "{text:?}");
        assert!(text.iter().any(|t| t == r#"<p class="lead">Hello</p>"#), "{text:?}");
        // A plain text file keeps everything as written.
        let f = Url::parse("https://example.org/raw/index.html.txt").unwrap();
        let raw = "Template notes for the landing page\n\n<div class=\"hero\"><a href=\"/start\">Start</a></div> &amp; more markup that the file holds on purpose.";
        let p = read_any(&f, raw, "text/plain; charset=utf-8");
        assert_eq!(finish(&p.title, Kind::Title), "Template notes for the landing page");
        assert!(p.passages.iter().any(|x| finish(&x.text, x.kind) == r#"<div class="hero"><a href="/start">Start</a></div> &amp; more markup that the file holds on purpose."#), "{:?}", p.passages);
        // A raw HTML file is shown as its source, under its name.
        let source = "<!doctype html>\n<html lang=\"en\">\n<head><title>Boilerplate</title></head>\n\n<body><p>Hello world, this is the boilerplate page body.</p></body></html>";
        let p = read_any(&Url::parse("https://example.org/src/index.html").unwrap(), source, "text/plain");
        assert_eq!(p.title, "index.html");
        assert!(p.passages.iter().any(|x| finish(&x.text, x.kind).contains("<body><p>Hello world")), "{:?}", p.passages);
        let rfc = "\n\nInternet Engineering Task Force (IETF)                    R. Fielding, Ed.\nRequest for Comments: 9110\n\nHTTP Semantics\n\nAbstract text of the document goes here at some length.";
        assert_eq!(read_any(&Url::parse("https://www.rfc-editor.org/rfc/rfc9110.txt").unwrap(), rfc, "text/plain").title, "rfc9110.txt");
    }

    #[test]
    fn furniture_is_left_out() {
        let u = Url::parse("https://news.example.org/story").unwrap();
        let body = "The council voted on Tuesday to rebuild the old bridge across the river, after years of delays and rising costs. ".repeat(3);
        let p = parse(&u, &format!(r#"<html><head><title>Bridge vote</title></head><body>
            <header class="site-header"><p>The Example Times, independent news since 1901 for the whole valley</p></header>
            <div id="onetrust-banner"><p>We use cookies to improve your experience on our website and for advertising.</p></div>
            <div class="newsletter-signup"><p>Sign up for our morning newsletter and get the news in your inbox every day.</p></div>
            <article><header><h1>Bridge vote</h1><p>By A. Writer, reporting from the town hall meeting room</p></header><p>{body}</p>
            <div class="share-tools"><p>Share this story with your friends on every social network you use today.</p></div>
            <section class="related-articles"><p>Ten other bridges in the valley that also need repairs very soon</p></section>
            <div class="live-comment"><p>09:21 Fog closes the motorway north of the bridge for two hours this morning</p></div>
            <div class="faq-answer" style="display: none"><p>The bridge will cost forty million and open to traffic in the spring of next year.</p></div>
            <div id="comments"><p>I think this is a terrible idea and the money should go to schools instead.</p></div></article>
            <div role="complementary"><p>Most read: a cat was elected mayor of a small town in the north last week.</p></div>
            </body></html>"#));
        let text: Vec<_> = p.passages.iter().map(|x| x.text.as_str()).collect();
        assert!(text.iter().any(|t| t.contains("rebuild the old bridge")));
        assert!(text.iter().any(|t| t.contains("By A. Writer")), "an article's own header stays");
        assert!(text.iter().any(|t| t.contains("Fog closes")), "live blog entries stay");
        assert!(text.iter().any(|t| t.contains("forty million")), "closed FAQ answers stay");
        for gone in ["cookies", "newsletter", "independent news", "Share this", "Ten other", "terrible idea", "cat was elected"] {
            assert!(!text.iter().any(|t| t.contains(gone)), "{gone} should be left out: {text:?}");
        }
    }

    #[test]
    fn badly_named_wrappers_keep_content() {
        let u = Url::parse("https://example.org/post").unwrap();
        let body = "A long paragraph about soil chemistry and how nitrogen moves through farmland over a season. ".repeat(8);
        let p = parse(&u, &format!(r#"<html><head><title>Soil</title></head><body><div class="post has-comments"><p>{body}</p></div></body></html>"#));
        assert!(p.passages.iter().any(|x| x.text.contains("nitrogen")));
        // Wrappers seen on real sites: Drupal's promoted nodes, a metered article, Tailwind layout classes, a page's own header.
        let lead = "Lead paragraph of the story, with enough words to count as real content on its own. ".repeat(2);
        for wrapper in ["node node-promoted", "c-news -paywall-parent", "md:grid-cols-contents-right-sidebar-md", "ad-free:xl:max-h-[540px]", "page-header"] {
            let p = parse(&u, &format!(r#"<html><head><title>Soil</title></head><body><div class="{wrapper}"><p>{lead}</p></div><p>{body}</p></body></html>"#));
            assert!(p.passages.iter().any(|x| x.text.contains("Lead paragraph")), "{wrapper} lost its content");
        }
    }

    #[test]
    fn repeated_text_is_dropped_per_site() {
        let mut r = Repeats::default();
        let footer = "Copyright 2026 Example Corp. All rights reserved. Registered in England.";
        let mut last = vec![];
        for i in 0..40 {
            let mut ps = vec![
                Passage { kind: Kind::Title, heading: String::new(), text: "Same title".into() },
                Passage { kind: Kind::Text, heading: String::new(), text: format!("Story number {i} is about something new and different. {}", "x".repeat(i)) },
                Passage { kind: Kind::Text, heading: String::new(), text: footer.replace("2026", &format!("{}", 2000 + i)) },
            ];
            if i % 10 == 9 { ps.push(Passage { kind: Kind::Text, heading: String::new(), text: "A teaser for one big story on a few pages".into() }); }
            r.sift(&format!("https://example.org/{i}"), &mut ps);
            last = ps;
        }
        let text: Vec<_> = last.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(text.len(), 3, "{text:?}");
        assert!(text[1].starts_with("Story number 39"));
        assert!(text.iter().any(|t| t.contains("teaser")), "a teaser on a few pages stays");
        assert!(!text.iter().any(|t| t.contains("Copyright")));
    }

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

#[cfg(test)]
mod corpus {
    /// Run with PLAIN_CHECK=<dir of jsonl samples>: what the cleaner changes and leaves behind.
    #[test]
    #[ignore]
    fn plain_on_samples() {
        use super::{plain, Kind};
        let dir = std::env::var("PLAIN_CHECK").unwrap();
        struct Leak;
        impl Leak {
            const SIGNS: [&'static str; 20] = ["&amp;", "&lt;", "&gt;", "&quot;", "&#", "href=", "<p>", "<br", "<div", "<span", "</a>", "<a href", "<jats", "<strong", "<em>", "<li>", "<h1", "<small", "<sup>", "<img"];
            fn find(&self, s: &str) -> Option<std::ops::Range<usize>> { let l = s.to_ascii_lowercase(); Self::SIGNS.iter().filter_map(|x| l.find(x).map(|i| i..i + x.len())).min_by_key(|r| r.start) }
            fn is_match(&self, s: &str) -> bool { self.find(s).is_some() }
        }
        let leak = Leak;
        for f in ["web", "webn", "war", "wen", "oa", "arxiv", "stack", "books"] {
            let text = std::fs::read_to_string(format!("{dir}/{f}.jsonl")).unwrap_or_default();
            let (mut changed, mut left, mut shown) = (0, 0, 0);
            for line in text.lines().take(60_000) {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                let parts: Vec<(u64, String)> = match v["passages"].as_array() {
                    Some(a) => a.iter().map(|p| (p[0].as_u64().unwrap_or(3), p[2].as_str().unwrap_or("").to_owned())).collect(),
                    None => vec![(3, v["text"].as_str().or(v["body"].as_str()).unwrap_or("").to_owned())],
                };
                for (k, t) in parts {
                    let kind = Kind::from(k);
                    let out = plain(&t, kind);
                    if out != t {
                        changed += 1;
                        if shown < 6 && !leak.is_match(&t) { shown += 1; let at = t.find(['<', '&']).unwrap_or(0); let a = t.floor_char_boundary(at.saturating_sub(50)); let b = t.ceil_char_boundary((at + 90).min(t.len()));
                            let a2 = out.floor_char_boundary(at.saturating_sub(50).min(out.len())); let b2 = out.ceil_char_boundary((at + 90).min(out.len()));
                            println!("  {f} CHANGED  {:?}\n           -> {:?}", &t[a..b], &out[a2..b2]); }
                    }
                    if kind != Kind::Code && leak.is_match(&out) { left += 1; if left <= 3 { let m = leak.find(&out).unwrap(); let a = out.floor_char_boundary(m.start.saturating_sub(60)); let b = out.ceil_char_boundary((m.end + 60).min(out.len())); println!("  {f} LEFT  {:?}", &out[a..b]); } }
                }
            }
            println!("{f}: {changed} passages changed, {left} still look like markup");
        }
    }
}
