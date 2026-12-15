//! Parse a small set of public publishing formats on thin HTML responses.
//! Only JSON is accepted. Do not walk arbitrary application state or execute
//! inline code, and never turn a reference in a payload into a fetch or vote.
use super::{excluded_element, metadata};
use scraper::{ElementRef, Html};
use serde_json::Value;

const MAX_BLOCK: usize = 256 * 1024;
const MAX_TEXT: usize = 64 * 1024;

pub(super) struct Content {
    pub(super) title: String,
    pub(super) text: String,
    pub(super) description: String,
}

fn scripts(html: &Html) -> impl Iterator<Item = ElementRef<'_>> {
    html.root_element().descendants().filter_map(ElementRef::wrap)
        .filter(|e| e.value().name() == "script")
        .take(128)
        .filter(|e| !e.ancestors().enumerate().any(|(i, n)|
            i > 80 || ElementRef::wrap(n).is_some_and(excluded_element)))
}

fn mime<'a>(script: ElementRef<'a>) -> &'a str {
    script.value().attr("type").unwrap_or("").split(';').next().unwrap_or("").trim()
}

fn executable(kind: &str) -> bool {
    kind.is_empty() || ["module", "text/javascript", "application/javascript",
        "text/ecmascript", "application/ecmascript"].iter().any(|s| kind.eq_ignore_ascii_case(s))
}

/// A blank mount point or JSON-LD alone gives a browser nothing to run.
pub(super) fn needs_js(html: &Html) -> bool {
    scripts(html).any(|e| executable(mime(e)) &&
        (e.value().attr("src").is_some_and(|s| !s.trim().is_empty())
            || e.text().any(|s| !s.trim().is_empty())))
}

#[derive(Clone, Copy)]
enum Source { Linked, App, Nuxt }

fn payload<'a>(script: ElementRef<'a>) -> Option<(Source, &'a str)> {
    let tag = script.value();
    if tag.attr("src").is_some() || ["data-nosnippet", "inert", "hidden"]
        .iter().any(|a| tag.attr(a).is_some()) || tag.attr("aria-hidden") == Some("true") {
        return None;
    }
    let kind = mime(script);
    let mut parts = script.text();
    let body = parts.next()?.trim();
    if parts.next().is_some() || body.is_empty() || body.len() > MAX_BLOCK {
        return None;
    }
    if kind.eq_ignore_ascii_case("application/ld+json") {
        return Some((Source::Linked, body));
    }
    if kind.is_empty() || kind.eq_ignore_ascii_case("application/json") {
        match tag.attr("id") {
            Some("__NEXT_DATA__" | "__INITIAL_STATE__" | "__PRELOADED_STATE__") =>
                return Some((Source::App, body)),
            Some("__NUXT_DATA__" | "__NUXT__") => return Some((Source::Nuxt, body)),
            _ if tag.attr("data-nuxt-data").is_some() => return Some((Source::Nuxt, body)),
            _ => {}
        }
    }
    if executable(kind) {
        // Accept one whole assignment with a strictly JSON right hand side.
        for key in ["window.__NUXT__", "window.__INITIAL_STATE__", "window.__PRELOADED_STATE__"] {
            if let Some(rhs) = body.strip_prefix(key).and_then(|s| s.trim_start().strip_prefix('=')) {
                let rhs = rhs.trim().strip_suffix(';').unwrap_or(rhs.trim()).trim_end();
                return Some((Source::App, rhs));
            }
        }
    }
    None
}

// Nuxt's flattened payload uses integer indices into the outer array. Resolve
// only the requested edge. Never expand a shared or cyclic graph into a tree.
#[derive(Clone, Copy)]
struct Data<'a> {
    table: &'a [Value],
    linked: bool,
}

impl<'a> Data<'a> {
    fn resolve(self, mut v: &'a Value) -> Option<&'a Value> {
        if !self.table.is_empty() {
            for _ in 0..8 {
                if let Some(index) = v.as_u64() {
                    v = self.table.get(usize::try_from(index).ok()?)?;
                }
                if let Some([kind, target]) = v.as_array().map(Vec::as_slice) {
                    if matches!(kind.as_str(), Some("Reactive" | "ShallowReactive" | "Ref" | "ShallowRef")) {
                        v = target;
                        continue;
                    }
                }
                return Some(v);
            }
            return None;
        }
        Some(v)
    }

    fn field(self, v: &'a Value, key: &str) -> Option<&'a Value> {
        self.resolve(v.get(key)?)
    }

    fn string(self, v: &'a Value, keys: &[&str]) -> Option<&'a str> {
        keys.iter().find_map(|key| {
            let value = self.field(v, key)?;
            // WordPress REST article fields can be {"rendered": "<p>...</p>"}.
            let s = value.as_str().or_else(|| self.field(value, "rendered")?.as_str())?;
            (!s.trim().is_empty()).then_some(s)
        })
    }

    fn restricted(self, v: &'a Value) -> bool {
        let paid = |o: &'a Value| self.field(o, "isAccessibleForFree")
            .is_some_and(|x| x.as_bool() == Some(false) || x.as_str().is_some_and(|s| s.eq_ignore_ascii_case("false")));
        paid(v) || self.field(v, "hasPart").is_some_and(|p| {
            paid(p) || p.as_array().is_some_and(|a| a.len() > 64 ||
                a.iter().any(|part| self.resolve(part).is_some_and(paid)))
        }) || ["isPrivate", "isPremium", "paywalled", "draft"].iter().any(|k|
            self.field(v, k).is_some_and(|x| x.as_bool() == Some(true) || x.as_str() == Some("true")))
    }
}

fn editorial(t: &Value) -> bool {
    let Some(s) = t.as_str().filter(|s| s.len() <= 128) else { return false };
    matches!(s.rsplit('/').next(), Some("Article" | "NewsArticle" | "TechArticle" |
        "Report" | "BlogPosting" | "ScholarlyArticle" | "WebPage" | "CreativeWork" |
        "Question" | "Answer" | "HowTo" | "Recipe" | "Product" | "Event"))
}

// Read only explicit editorial objects, never dates of arbitrary comments,
// paywalled entities, application state or unrelated embedded resources.
pub(super) fn published(html:&Html)->Option<i64> {
    fn date(record:&Value)->Option<i64> {
        let data=Data { table:&[], linked:true };
        let kind=record.get("@type")?;
        if data.restricted(record) || !(editorial(kind) || kind.as_array()
            .is_some_and(|items|items.iter().take(8).any(editorial))) { return None; }
        super::feed::published(record.get("datePublished")?.as_str()?)
    }
    let mut budget=MAX_BLOCK;
    for (source,raw) in scripts(html).filter_map(payload).take(8) {
        if !matches!(source,Source::Linked) || raw.len()>budget || !raw.contains("datePublished") {
            continue;
        }
        budget-=raw.len();
        let Ok(root)=serde_json::from_str::<Value>(raw) else { continue };
        if let Some(stamp)=date(&root) { return Some(stamp); }
        if let Some(graph)=root.get("@graph").unwrap_or(&root).as_array() {
            if let Some(stamp)=graph.iter().take(32).find_map(date) { return Some(stamp); }
        }
    }
    None
}

fn plain(raw: &str, limit: usize) -> String {
    if !raw.contains(['<', '&']) {
        return metadata(raw, limit);
    }
    if raw.bytes().filter(|&b| b == b'<').take(2049).count() > 2048 {
        return String::new();
    }
    let fragment = Html::parse_fragment(raw);
    let mut out = String::new();
    for n in fragment.root_element().descendants() {
        let Some(t) = n.value().as_text() else { continue };
        if n.ancestors().enumerate().any(|(i, a)| i > 80 ||
            ElementRef::wrap(a).is_some_and(excluded_element)) { continue; }
        out.push_str(t);
        out.push(' ');
        if out.len() > limit { break; }
    }
    metadata(&out, limit)
}

struct Search {
    nodes: usize,
    bytes: usize,
    best: Option<Content>,
}

impl Search {
    fn consider<'a>(&mut self, data: Data<'a>, v: &'a Value, article: bool) {
        let typed = data.linked && v.get("@type").is_some_and(|t|
            editorial(t) || t.as_array().is_some_and(|a| a.iter().take(8).any(editorial)));
        let title = data.string(v, &["headline", "title"])
            .or_else(|| if typed { data.string(v, &["name"]) } else { None }).unwrap_or("");
        let description = data.string(v, &["description", "excerpt"]).unwrap_or("");
        let body = data.string(v, &["articleBody"]).or_else(|| {
            if typed {
                data.string(v, &["text", "reviewBody"])
            } else if !data.linked && (article || !title.is_empty()) {
                data.string(v, &["body", "content", "contentHtml", "html", "text"])
            } else { None }
        });
        let raw = match body {
            Some(s) => s,
            None if typed && !title.is_empty() && !description.is_empty() => description,
            None => return,
        };
        // Charge even repeated references before parsing a fragment.
        let cost = raw.len() + title.len() + description.len();
        if cost > self.bytes || title.len() > 4096 || description.len() > 16 * 1024 { return; }
        self.bytes -= cost;
        let text = plain(raw, MAX_TEXT);
        if text.is_empty() || self.best.as_ref().is_some_and(|b| b.text.len() >= text.len()) {
            return;
        }
        self.best = Some(Content {
            title: plain(title, 512),
            text,
            description: if body.is_some() { plain(description, 1024) } else { String::new() },
        });
    }

    fn walk<'a>(&mut self, data: Data<'a>, edge: &'a Value, depth: usize, key: &str) {
        if self.nodes == 0 || depth > 12 { return; }
        self.nodes -= 1;
        let Some(v) = data.resolve(edge) else { return };
        if let Some(items) = v.as_array() {
            for item in items.iter().take(64) {
                if self.nodes == 0 { break; }
                self.walk(data, item, depth + 1, key);
            }
            return;
        }
        let Some(fields) = v.as_object() else { return };
        if data.restricted(v) { return; }
        let article = matches!(key, "article" | "post" | "story" | "entry" | "blogPost" | "document");
        self.consider(data, v, article);
        for (name, child) in fields.iter().take(128) {
            if self.nodes == 0 { return; }
            let allowed = if data.linked {
                matches!(name.as_str(), "@graph" | "mainEntity" | "acceptedAnswer")
            } else {
                matches!(name.as_str(), "props" | "pageProps" | "page" | "data" | "result" |
                    "article" | "post" | "entry" | "story" | "blogPost" | "document" | "initialState")
                    || (key == "data" && !data.table.is_empty() && name.starts_with(['$', '/']))
            };
            if allowed { self.walk(data, child, depth + 1, name); }
        }
    }
}

pub(super) fn extract(html: &Html) -> Option<Content> {
    // There is no reliable mapping from an excluded DOM subtree to duplicate
    // text in a hydration payload. Keep the native extractor in charge here.
    if html.root_element().descendants().filter_map(ElementRef::wrap)
        .any(|e| e.value().attr("data-nosnippet").is_some()) { return None; }
    let mut search = Search { nodes: 512, bytes: 2 * MAX_BLOCK, best: None };
    let mut remaining = 2 * MAX_BLOCK;
    for (source, raw) in scripts(html).filter_map(payload).take(24) {
        if search.nodes == 0 { break; }
        if raw.len() > remaining { continue; }
        remaining -= raw.len();
        let Ok(v) = serde_json::from_str::<Value>(raw) else { continue };
        let table = match source {
            Source::Nuxt => v.as_array().map(Vec::as_slice).unwrap_or_default(),
            _ => &[],
        };
        let data = Data { table, linked: matches!(source, Source::Linked) };
        search.walk(data, table.first().unwrap_or(&v), 0, "");
    }
    search.best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: &str) -> Option<Content> { extract(&Html::parse_document(raw)) }

    #[test]
    fn linked_graph_prefers_article_and_retains_unicode() {
        let markup = r#"<script type="Application/LD+JSON; charset=utf-8">
            {"@graph":[{"@type":"Organization","name":"Brand","description":"ignore this"},
             {"@type":["Thing","https://schema.org/NewsArticle"],"headline":"Solar &amp; wind",
              "description":"Summary","articleBody":"<p>الطاقة</p><p>works.</p><i hidden>omit</i>"}]}
            </script>"#;
        let doc = read(markup).unwrap();
        assert_eq!(doc.title, "Solar & wind");
        assert_eq!(doc.text, "الطاقة works.");
        assert_eq!(doc.description, "Summary");
        assert!(!needs_js(&Html::parse_document(markup)));
    }

    #[test]
    fn next_prefers_public_content_and_skips_private_branches() {
        let html = r#"<script type="application/json" id="__NEXT_DATA__">
            {"props":{"pageProps":{"user":{"articleBody":"Never include private application data"},
              "post":{"title":{"rendered":"Post"},"content":{"rendered":"<p>Clean</p>\u003cscript>bad\u003c/script>text"}}}}}
            </script><script src="/_next/static/app.js" defer></script>"#;
        let content = read(html).unwrap();
        assert_eq!(content.title, "Post");
        assert_eq!(content.text, "Clean text");
        assert!(needs_js(&Html::parse_document(html)));
    }

    #[test]
    fn nuxt_reads_only_reachable_article_and_bounds_references() {
        let html = r#"<script type="application/json" data-nuxt-data="app">
            [["ShallowReactive",1],{"data":2,"state":8},["Reactive",3],{"$page":4},
             {"article":5},{"title":6,"body":7},"My story","Real article",
             {"articleBody":"Longer unrelated text in an unselected branch."}]</script>"#;
        let doc = read(html).unwrap();
        assert_eq!((doc.title.as_str(), doc.text.as_str()), ("My story", "Real article"));
        for bad in [r#"[{"data":0,"page":0}]"#, r#"[["Reactive",0]]"#,
            r#"[{"article":999999999}]"#, r#"[{"article":-1}]"#] {
            assert!(read(&format!(r#"<script id="__NUXT_DATA__">{bad}</script>"#)).is_none());
        }
    }

    #[test]
    fn assignments_must_be_complete_json() {
        let raw = r#"<script>window.__NUXT__ = {"data":[{"story":{"body":"Hello world"}}]};</script>"#;
        assert_eq!(read(raw).unwrap().text, "Hello world");
        assert!(read(&raw.replace(";</script>", "; extra();</script>")).is_none());
        assert!(read(&raw.replace(r#""Hello world""#, "compute()")).is_none());
        assert!(read(&raw.replace("__NUXT__", "arbitraryState")).is_none());
    }

    #[test]
    fn malformed_excluded_and_oversized_payloads_remain_inert() {
        let raw = r#"<script type="application/ld+json">{"articleBody":"Secret"}</script>"#;
        for page in [raw.replace("Secret", &"a".repeat(MAX_BLOCK)),
            raw.replace("<script ", "<script src='/a' "),
            format!("<aside data-nosnippet>Restricted</aside>{raw}"),
            raw.replace("{", r#"{"hasPart":{"isAccessibleForFree":false},"#),
            raw.replace("ld+json", "other"),
            raw.replace("}", ",}")] {
            assert!(read(&page).is_none());
        }
        let long = read(&raw.replace("Secret", &"語".repeat(MAX_TEXT))).unwrap();
        assert!(long.text.len() <= MAX_TEXT && long.text.ends_with('語'));
        assert!(!needs_js(&Html::parse_document(
            r#"<div id="app"></div><script type="application/json">{}</script>"#)));
        assert!(needs_js(&Html::parse_document(r#"<script type="module">start()</script>"#)));
    }
}
