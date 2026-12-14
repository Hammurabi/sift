//! Compile a small web-query language to bound FTS5 parameters. The inverted
//! index has positions even when a page only retains a short display excerpt.
//! A matched phrase is therefore independent of how much prose is retained.
use std::collections::{btree_map::Entry, BTreeMap};
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use chrono::NaiveDate;
use rusqlite::{params, params_from_iter, types::Value as Sql, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{store, vector};

const MAX_OFFSET: usize = 1000;
const MAX_LIMIT: usize = 100;
// Keep the same candidate window on every page, including the lookahead row.
const WINDOW: usize = MAX_OFFSET + MAX_LIMIT + 1;
const RERANK: usize = 30;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Search {
    pub q: String,
    pub limit: usize,
    pub offset: usize,
    pub lang: String,
    pub site: String,
    pub vector: Option<Vec<f32>>,
    pub lexical: bool,
}

#[derive(Debug, PartialEq)]
enum Token {
    And,
    Or,
    Not,
    Open,
    Close,
    Atom(String),
}

#[derive(Default)]
struct Plan {
    // Only fixed SQL fragments and placeholders may be appended here.
    filters: String,
    args: Vec<Sql>,
    expression: String,
    terms: Vec<String>,
    structured: bool,
}

impl Plan {
    fn filter(&mut self, key: &str, value: &str, negative: bool) -> Result<()> {
        ensure!(!value.is_empty(), "missing {key} value");
        let condition = match key {
            "site" => {
                let name = value.trim_end_matches('.');
                ensure!(
                    !name.is_empty()
                        && name.len() <= 255
                        && !name.contains(['/', '\\', '@', '?', '#', '*']),
                    "site: expects a hostname"
                );
                let host = url::Host::parse(name)
                    .context("invalid site hostname")?
                    .to_string()
                    .to_lowercase();
                self.args.push(host.clone().into());
                let suffix = Sql::Text(format!(".{host}"));
                self.args.extend([suffix.clone(), suffix]);
                "d.host = ? OR substr(d.host, -length(?)) = ?"
            }
            "lang" | "tier" => {
                let v = value.to_ascii_lowercase();
                ensure!(
                    v.len() <= 32 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                    "invalid {key} value"
                );
                if key == "tier" {
                    ensure!(
                        matches!(v.as_str(), "full" | "passage" | "compact"),
                        "invalid tier"
                    );
                }
                self.args.push(v.into());
                if key == "lang" {
                    "d.lang = ?"
                } else {
                    "d.tier = ?"
                }
            }
            "filetype" => {
                ensure!(
                    value.len() <= 16 && value.bytes().all(|b| b.is_ascii_alphanumeric()),
                    "use a URL extension such as pdf"
                );
                self.args
                    .push(format!("%.{}", value.to_ascii_lowercase()).into());
                // Only inspect the URL before the query string. This is a
                // filename hint, not a claim about the underlying MIME type.
                "lower(substr(d.url,1,instr(d.url||'?','?')-1)) LIKE ?"
            }
            "after" | "before" => {
                let when = NaiveDate::parse_from_str(value, "%Y-%m-%d")
                    .context("use a calendar date such as 2026-11-23")?
                    .and_hms_opt(0, 0, 0)
                    .context("invalid midnight")?
                    .and_utc()
                    .timestamp();
                self.args.push(when.into());
                if key == "after" {
                    "d.timestamp >= ?"
                } else {
                    "d.timestamp < ?"
                }
            }
            _ => bail!("unknown filter"),
        };
        self.filters
            .push_str(if negative { " AND NOT (" } else { " AND (" });
        self.filters.push_str(condition);
        self.filters.push(')');
        Ok(())
    }

    fn parse(options: &Search) -> Result<Self> {
        let input = options.q.trim();
        ensure!(
            options.q.len() <= 2048 && !input.contains('\0'),
            "invalid or oversized query"
        );
        let mut plan = Self::default();
        for (name, val) in [("lang", &options.lang), ("site", &options.site)] {
            if !val.trim().is_empty() {
                plan.filter(name, val.trim(), false)?;
            }
        }
        let mut chars = input.chars().peekable();
        let mut tokens = vec![];
        let mut depth = 0usize;
        let mut count = 0;
        while let Some(&first) = chars.peek() {
            if first.is_whitespace() {
                chars.next();
                continue;
            }
            count += 1;
            ensure!(count <= 64, "at most 64 query elements");
            if first == '(' || first == ')' {
                plan.structured = true;
                chars.next();
                if first == '(' {
                    depth += 1;
                    ensure!(depth <= 8, "groups are nested too deeply");
                    tokens.push(Token::Open);
                } else {
                    depth = depth.checked_sub(1).context("unmatched ')'")?;
                    tokens.push(Token::Close);
                }
                continue;
            }
            let negative = first == '-';
            if negative {
                chars.next();
            }
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || matches!(c, '(' | ')' | '"') {
                    break;
                }
                word.push(c);
                chars.next();
            }
            let quoted = chars.peek() == Some(&'"');
            if !negative && !quoted && matches!(word.as_str(), "AND" | "OR" | "NOT") {
                plan.structured = true;
                tokens.push(match word.as_str() {
                    "OR" => Token::Or,
                    "NOT" => Token::Not,
                    _ => Token::And,
                });
                continue;
            }
            let mut column = "";
            let mut filter = None;
            if let Some((k, v)) = word.split_once(':') {
                let key = k.to_ascii_lowercase();
                match key.as_str() {
                    "intitle" => column = "title:",
                    "inurl" => column = "url:",
                    "site" | "lang" | "tier" | "after" | "before" | "filetype" => {
                        filter = Some(key)
                    }
                    _ => {}
                }
                if !column.is_empty() || filter.is_some() {
                    word = v.to_owned();
                }
            }
            if quoted {
                ensure!(word.is_empty(), "separate a phrase from the preceding word");
                chars.next();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '"' {
                        closed = true;
                        break;
                    }
                    word.push(c);
                }
                ensure!(closed, "unclosed quote");
            }
            if let Some(key) = filter {
                ensure!(depth == 0, "put global filters outside parentheses");
                plan.filter(&key, &word, negative)?;
                continue;
            }
            let prefix = !quoted && word.ends_with('*');
            if prefix {
                word.pop();
            }
            ensure!(
                word.chars().any(char::is_alphanumeric),
                "expected a word or phrase"
            );
            plan.structured |= quoted || prefix || negative || !column.is_empty();
            if negative {
                tokens.push(Token::Not);
            } else {
                plan.terms.push(word.to_lowercase());
            }
            // The lexer consumed every double quote. Everything else is a
            // literal, including reserved FTS grammar, apostrophes and colons.
            let suffix = if prefix { "*" } else { "" };
            tokens.push(Token::Atom(format!("{column}\"{word}\"{suffix}")));
        }
        ensure!(depth == 0, "unclosed group");
        if !tokens.is_empty() {
            let mut parser = Parser {
                tokens: &tokens,
                pos: 0,
            };
            plan.expression = parser.expression()?;
            ensure!(parser.peek().is_none(), "unexpected query operator");
        }
        ensure!(
            !plan.expression.is_empty() || !plan.filters.is_empty() || options.vector.is_some(),
            "enter a search query"
        );
        Ok(plan)
    }
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn atom(&mut self) -> Result<String> {
        match self.peek() {
            Some(Token::Atom(text)) => {
                let result = text.clone();
                self.pos += 1;
                Ok(result)
            }
            Some(Token::Open) => {
                self.pos += 1;
                let expr = self.expression()?;
                ensure!(self.peek() == Some(&Token::Close), "expected ')'");
                self.pos += 1;
                Ok(format!("({expr})"))
            }
            _ => bail!("expected a term or phrase"),
        }
    }

    // Negatives apply to the whole conjunction. FTS5's NOT is binary, so
    // postpone leading exclusions until there is a positive set to subtract from.
    fn conjunction(&mut self) -> Result<String> {
        let mut include = vec![];
        let mut exclude = vec![];
        loop {
            if self.peek() == Some(&Token::Not) {
                self.pos += 1;
                exclude.push(self.atom()?);
            } else {
                include.push(self.atom()?);
            }
            match self.peek() {
                Some(Token::And) => self.pos += 1,
                Some(Token::Or | Token::Close) | None => break,
                _ => {}
            }
        }
        ensure!(
            !include.is_empty(),
            "each group needs a positive search term"
        );
        let mut expr = include.join(" AND ");
        if !exclude.is_empty() {
            expr = format!("({expr}) NOT ({})", exclude.join(" OR "));
        }
        Ok(expr)
    }

    fn expression(&mut self) -> Result<String> {
        let mut groups = vec![self.conjunction()?];
        while self.peek() == Some(&Token::Or) {
            self.pos += 1;
            groups.push(self.conjunction()?);
        }
        Ok(groups.join(" OR "))
    }
}

#[derive(Default)]
struct Candidate {
    id: i64,
    quality: f64,
    timestamp: i64,
    bm25: f64,
    lexical_rank: usize,
    vector_rank: usize,
    score: f64,
}

fn candidates(db: &Connection, plan: &Plan, vector: Option<&[f32]>) -> Result<Vec<Candidate>> {
    let mut by_id = BTreeMap::new();
    let browse = plan.expression.is_empty() && vector.is_none();
    if browse || !plan.expression.is_empty() {
        let (query, order) = if browse {
            (
                "SELECT d.id,d.quality,d.timestamp,0.0 FROM docs d WHERE 1",
                "d.timestamp DESC,d.id",
            )
        } else {
            (
                "SELECT d.id,d.quality,d.timestamp,-fts.rank FROM fts \
              JOIN docs d ON d.id=fts.rowid WHERE fts MATCH ? \
              AND rank MATCH 'bm25(5.0,1.0,0.4)'",
                "fts.rank",
            )
        };
        let sql = format!("{query}{} ORDER BY {order} LIMIT {WINDOW}", plan.filters);
        let mut stmt = db.prepare_cached(&sql)?;
        let mut args = Vec::new();
        if !browse {
            args.push(Sql::Text(plan.expression.clone()));
        }
        args.extend_from_slice(&plan.args);
        let mut rows = stmt.query(params_from_iter(args.iter()))?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let item = Candidate {
                id,
                quality: row.get(1)?,
                timestamp: row.get(2)?,
                bm25: row.get(3)?,
                lexical_rank: by_id.len() + 1,
                ..Candidate::default()
            };
            by_id.insert(id, item);
        }
    }

    let mut semantic_hits = 0;
    if let Some(v) = vector {
        // Metadata restrictions are repeated for semantic-only matches. An
        // explicit Boolean/field/phrase query may never admit a nonlexical hit.
        let sql = format!(
            "SELECT quality,timestamp FROM docs d WHERE d.id=?{}",
            plan.filters
        );
        let mut meta = db.prepare_cached(&sql)?;
        let mut args = vec![Sql::Integer(0)];
        args.extend_from_slice(&plan.args);
        for (id, similarity) in vector::search(db, v, WINDOW)? {
            if !similarity.is_finite() || similarity <= 0.0 {
                continue;
            }
            let item = match by_id.entry(id) {
                Entry::Occupied(existing) => existing.into_mut(),
                Entry::Vacant(_) if plan.structured => continue,
                Entry::Vacant(slot) => {
                    args[0] = Sql::Integer(id);
                    let mut rows = meta.query(params_from_iter(args.iter()))?;
                    let Some(row) = rows.next()? else { continue };
                    slot.insert(Candidate {
                        id,
                        quality: row.get(0)?,
                        timestamp: row.get(1)?,
                        ..Candidate::default()
                    })
                }
            };
            semantic_hits += 1;
            item.vector_rank = semantic_hits;
        }
    }
    let mut results = by_id.into_values().collect::<Vec<_>>();
    let now = store::now();
    let rrf = |rank: usize| {
        if rank == 0 {
            0.0
        } else {
            61.0 / (60.0 + rank as f64)
        }
    };
    for item in &mut results {
        let age = now.saturating_sub(item.timestamp).max(0) as f64;
        let fresh = 1.0 / (1.0 + age / (30.0 * 86400.0));
        let boost = 1.0 + 0.08 * item.quality.clamp(0.0, 1.0) + 0.04 * fresh;
        item.score = if browse {
            1.0 / item.lexical_rank as f64
        } else if semantic_hits > 0 {
            (rrf(item.lexical_rank) + rrf(item.vector_rank)) * boost
        } else {
            item.bm25 * boost
        };
    }
    results.sort_unstable_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
    Ok(results)
}

// Display retained text verbatim, never synthesize evidence for an omitted
// passage. Map the folded byte position back to an original character index
// because Unicode case folding can change both the character and byte counts.
fn excerpt(text: &str, terms: &[String]) -> String {
    const LEN: usize = 300;
    if text.chars().nth(LEN).is_none() {
        return text.trim().to_owned();
    }
    if terms.is_empty() {
        return format!("{}…", text.chars().take(LEN).collect::<String>().trim());
    }
    let folded = text.to_lowercase();
    let hit = terms
        .iter()
        .filter_map(|term| {
            folded
                .find(term)
                .map(|index| (term.len(), std::cmp::Reverse(index)))
        })
        .max()
        .map(|(_, p)| p.0)
        .unwrap_or(0);
    let mut offset = 0;
    let anchor = text
        .chars()
        .take_while(|c| {
            if offset >= hit {
                return false;
            }
            offset += c.to_lowercase().map(char::len_utf8).sum::<usize>();
            true
        })
        .count();
    let start = anchor.saturating_sub(80).min(text.chars().count() - LEN);
    let mut chars = text.chars().skip(start);
    let content = chars.by_ref().take(LEN).collect::<String>();
    let left = if start > 0 { "…" } else { "" };
    let right = if chars.next().is_some() { "…" } else { "" };
    format!("{left}{}{right}", content.trim())
}

#[derive(Serialize)]
struct Hit {
    id: i64,
    url: String,
    title: String,
    lang: String,
    tier: String,
    timestamp: i64,
    score: f64,
    snippet: String,
}

fn load(db: &Connection, ranked: &[Candidate], terms: &[String]) -> Result<Vec<Hit>> {
    let mut stmt =
        db.prepare_cached("SELECT url,title,lang,tier,body,description FROM docs WHERE id=?")?;
    let mut output = Vec::with_capacity(ranked.len());
    for item in ranked {
        let mut rows = stmt.query([item.id])?;
        let r = rows.next()?.context("missing indexed document")?;
        let packed: Vec<u8> = r.get(4)?;
        let text: String = if packed.is_empty() {
            r.get(5)?
        } else {
            store::unpack(&packed)?
        };
        output.push(Hit {
            id: item.id,
            url: r.get(0)?,
            title: r.get(1)?,
            lang: r.get(2)?,
            tier: r.get(3)?,
            timestamp: item.timestamp,
            score: item.score,
            snippet: excerpt(&text, terms),
        });
    }
    Ok(output)
}

pub fn search(db: &Connection, options: &Search) -> Result<Value> {
    let start = Instant::now();
    let limit = if options.limit == 0 {
        10
    } else {
        options.limit
    };
    ensure!(
        limit <= MAX_LIMIT && options.offset <= MAX_OFFSET,
        "limit <= 100 and offset <= 1000"
    );
    ensure!(
        !options.lexical || options.vector.is_none(),
        "lexical mode excludes query vectors"
    );
    let plan = Plan::parse(options)?;
    let prompt = plan.terms.join(" ");
    let mut warnings = vec![];
    let embedded =
        if options.vector.is_none() && !options.lexical && !plan.structured && !prompt.is_empty() {
            match vector::embed(&prompt) {
                Ok(v) => v,
                Err(_) => {
                    warnings.push("Embedding service unavailable. Returned lexical results.");
                    None
                }
            }
        } else {
            None
        };
    let v = options.vector.as_deref().or(embedded.as_deref());
    let rerank = !options.lexical
        && options.offset < RERANK
        && !prompt.is_empty()
        && std::env::var("SIFT_RERANK_URL").is_ok_and(|url| !url.trim().is_empty());

    // The ID/score lookup and excerpt reads must see the same generation.
    // Do not hold our snapshot open during remote inference.
    let tx = if db.is_autocommit() {
        Some(db.unchecked_transaction()?)
    } else {
        None
    };
    let ranked = candidates(db, &plan, v)?;
    let begin = if rerank { 0 } else { options.offset };
    let end = (options.offset + limit).max(if rerank { RERANK } else { 0 });
    let window = &ranked[begin.min(ranked.len())..end.min(ranked.len())];
    let mut anchors = plan.terms.clone();
    anchors.sort_by_key(|s| std::cmp::Reverse(s.len()));
    anchors.truncate(8);
    let mut hits = load(db, window, &anchors)?;
    if let Some(tx) = tx {
        tx.commit()?;
    }

    let mut reranked = false;
    if rerank && hits.len() > 1 {
        let docs: Vec<_> = hits
            .iter()
            .take(RERANK)
            .map(|h| format!("{}\n{}", h.title, h.snippet))
            .collect();
        match vector::rerank(&prompt, &docs) {
            Ok(Some(scores))
                if scores.len() == docs.len() && scores.iter().all(|x| x.is_finite()) =>
            {
                for (h, score) in hits.iter_mut().zip(scores) {
                    h.score = score;
                }
                hits[..docs.len()].sort_by(|a, b| b.score.total_cmp(&a.score));
                reranked = true;
            }
            Ok(None) => {}
            _ => warnings.push("Reranker unavailable. Returned first-stage results."),
        }
    }

    let more = ranked.len() > options.offset + limit;
    let mut visible = Vec::with_capacity(limit);
    // Inference can be slow. Drop pages withdrawn or replaced while the
    // external reranker was working. AUTOINCREMENT prevents stale ID reuse.
    let mut current = db.prepare_cached("SELECT 1 FROM docs WHERE id=?")?;
    for hit in hits.into_iter().skip(options.offset - begin).take(limit) {
        if !rerank || current.exists([hit.id])? {
            visible.push(hit);
        }
    }
    Ok(json!({
        "query": options.q, "results": visible, "limit": limit, "offset": options.offset,
        "has_more": more && options.offset + limit <= MAX_OFFSET,
        "window_limited": more && options.offset + limit > MAX_OFFSET,
        "candidates": ranked.len(),
        "semantic": ranked.iter().any(|c| c.vector_rank > 0),
        "reranked": reranked, "warnings": warnings,
        "elapsed_ms": start.elapsed().as_secs_f64() * 1000.0
    }))
}

/// Prefix range over the index vocabulary. Only the final word is completed.
/// These are index terms, never a log of previously submitted user queries.
pub fn suggest(db: &Connection, prefix: &str, limit: usize) -> Result<Vec<String>> {
    ensure!(prefix.len() <= 2048, "suggestion prefix too long");
    let start = prefix
        .rfind(|c: char| !c.is_alphanumeric())
        .map_or(0, |i| i + prefix[i..].chars().next().unwrap().len_utf8());
    let lead = &prefix[..start];
    let word = prefix[start..].to_lowercase();
    if word.chars().count() < 2 || limit == 0 {
        return Ok(vec![]);
    }
    // Restrict the ranked pool so broad prefixes do not force sorting an
    // entire dictionary. The upper bound covers every Unicode word suffix.
    let mut stmt = db.prepare_cached(
        "SELECT term FROM (SELECT term,doc FROM vocab \
         WHERE term>=?1 AND term<?2 ORDER BY term LIMIT 256) \
         ORDER BY doc DESC,term LIMIT ?3",
    )?;
    let rows = stmt.query_map(
        params![word, format!("{word}\u{10ffff}"), limit.min(20) as i64],
        |row| {
            let s: String = row.get(0)?;
            Ok(format!("{lead}{s}"))
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Document, Store};

    fn lexical(q: &str) -> Search {
        Search {
            q: q.to_string(),
            lexical: true,
            ..Search::default()
        }
    }

    #[test]
    fn rejects_broken_or_excessive_syntax() {
        for q in [
            "",
            "()",
            "a OR",
            "a AND OR b",
            "a )",
            "a (b",
            "a NOT",
            "-all",
            "\"",
            "*",
            "site:",
            "after:2025-02-29",
            "(site:x term)",
            "site:example.com/path",
        ] {
            assert!(
                Plan::parse(&lexical(q)).is_err(),
                "unexpectedly accepted {q}"
            );
        }
        assert!(Plan::parse(&lexical(&"data ".repeat(65))).is_err());
    }

    #[test]
    fn phrase_filters_paging_and_compact_records() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let rows = [
            (
                "https://docs.example.org/about",
                "Grid primer",
                "power solar storage",
                "en",
                "full",
            ),
            (
                "https://example.org/cells.PDF?id=7",
                "Battery",
                "solar wind storage",
                "en",
                "passage",
            ),
            (
                "https://notexample.org/guide",
                "Solar storage",
                "power storage",
                "fr",
                "compact",
            ),
            (
                "https://other.org/sun",
                "الشمس",
                "الطاقة الشمسية",
                "ar",
                "full",
            ),
        ];
        for (url, title, text, lang, tier) in rows {
            s.put(Document {
                url: url.into(),
                title: title.into(),
                text: text.into(),
                lang: lang.into(),
                tier: tier.into(),
                description: "A short description".into(),
                timestamp: 1_704_067_200,
                embedding: Some(vec![1.0; 256]),
                ..Document::default()
            })?;
        }
        let find =
            |q: &str| -> Result<Value> { Ok(search(&s.db, &lexical(q))?["results"].clone()) };
        assert_eq!(find("solar storage")?.as_array().unwrap().len(), 3);
        let quoted = find("\"solar storage\" site:example.org")?;
        assert_eq!(quoted.as_array().unwrap().len(), 1);
        assert_eq!(quoted[0]["title"], "Grid primer");
        assert_eq!(
            find("(intitle:battery OR inurl:about) -wind")?[0]["title"],
            "Grid primer"
        );
        assert_eq!(find("solar -site:example.org")?[0]["lang"], "fr");
        assert_eq!(
            find("power NOT wind lang:fr")?[0]["snippet"],
            "A short description"
        );
        assert_eq!(find("lang:ar \"الطاقة الشمسية\"")?[0]["title"], "الشمس");
        assert_eq!(
            find("tier:passage after:2024-01-01")?[0]["title"],
            "Battery"
        );
        assert_eq!(find("solar before:2024-01-01")?, json!([]));
        assert_eq!(find("bat*")?[0]["title"], "Battery");
        assert_eq!(find("solar filetype:pdf")?[0]["title"], "Battery");
        assert_eq!(suggest(&s.db, "need batt", 4)?, vec!["need battery"]);
        assert!(suggest(&s.db, "s", 4)?.is_empty());
        let mut opts = lexical("solar");
        opts.limit = 2;
        let page = search(&s.db, &opts)?;
        assert_eq!(page["has_more"], true);
        opts.offset = 2;
        let tail = search(&s.db, &opts)?;
        assert_eq!(tail["has_more"], false);
        assert_eq!(tail["results"].as_array().unwrap().len(), 1);
        assert!(page["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["id"] != tail["results"][0]["id"]));
        // Semantic expansion may add docs unrelated to the terms, but never
        // candidates outside the requested site or inside an exclusion.
        let v = vec![1.0; 256];
        let opts = Search {
            site: "example.org".into(),
            vector: Some(v.clone()),
            ..Search::default()
        };
        assert_eq!(
            search(&s.db, &opts)?["results"].as_array().unwrap().len(),
            2
        );
        let plan = Plan::parse(&lexical("solar -wind site:example.org"))?;
        let shortlist = candidates(&s.db, &plan, Some(&v))?;
        assert_eq!(shortlist.len(), 1);
        Ok(())
    }

    #[test]
    fn excerpt_respects_multibyte_characters() {
        let text = format!("{} أخضر {}", "İ".repeat(512), "abc".repeat(512));
        let short = excerpt(&text, &["أخضر".into()]);
        assert!(short.contains("أخضر"));
        assert!(short.chars().count() <= 302);
    }
}
