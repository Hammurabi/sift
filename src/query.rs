//! One Boolean plan serves both packed segments and the mutable FTS5 index.
//! The indexed positions remain independent of how much prose was retained.
use std::collections::{btree_map::Entry, BTreeMap};
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use chrono::NaiveDate;
use rusqlite::{params_from_iter, types::Value as Sql, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{matcher::{Atom, Expr}, packed, passage::excerpt, store, tokenize, vector};

#[path = "bounds.rs"]
mod bounds;
#[path = "categories.rs"]
mod categories;
#[path = "evidence.rs"]
mod evidence;
#[path = "atlas16.rs"]
pub mod atlas16;
#[path = "confidence.rs"]
mod confidence;
#[path = "fusion.rs"]
mod fusion;
pub use bounds::{bound_stats, reset_bound_stats};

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
    pub category: String,
    pub arabic: bool,
    pub evidence: bool,
    pub evidence_only: bool,
    pub vector: Option<Vec<f32>>,
    pub lexical: bool,
    pub explore: bool,
}

#[derive(Debug, PartialEq)]
enum Token {
    And,
    Or,
    Not,
    Open,
    Close,
    Atom(usize),
}

struct Literal {
    // Preserve the original spelling. SQLite's case folding and tokenization
    // can differ from Rust's lowercase mapping used for display anchors.
    text: String,
    field: Option<u32>,
    prefix: bool,
    quoted: bool,
}

#[derive(Default)]
struct Plan {
    // Only fixed SQL fragments and placeholders may be appended here.
    filters: String,
    args: Vec<Sql>,
    expression: Option<Expr>,
    literals: Vec<Literal>,
    terms: Vec<String>,
    structured: bool,
    recent: bool,
    has_exclusions: bool,
    fusion: Option<fusion::Blend>,
}

impl Plan {
    fn atoms(&self) -> Result<Vec<Atom>> {
        self.literals.iter().map(|literal| {
            Ok(Atom {
                terms: tokenize::words(&literal.text)?,
                field: literal.field,
                prefix: literal.prefix,
            })
        }).collect()
    }

    // Render only the legacy path. The lexer consumes every double quote,
    // so punctuation inside a literal cannot introduce FTS syntax.
    fn fts(&self, expr: &Expr, out: &mut String) {
        match expr {
            Expr::Atom(i) => {
                let literal = &self.literals[*i];
                out.push_str(match literal.field {
                    Some(1) => "title:",
                    Some(2) => "url:",
                    _ => "",
                });
                out.push('"');
                out.push_str(&literal.text);
                out.push('"');
                if literal.prefix { out.push('*'); }
            }
            Expr::And(parts) | Expr::Or(parts) => {
                let op = if matches!(expr, Expr::And(_)) { " AND " } else { " OR " };
                out.push('(');
                for (i, child) in parts.iter().enumerate() {
                    if i > 0 { out.push_str(op); }
                    self.fts(child, out);
                }
                out.push(')');
            }
            Expr::Not(include, exclude) => {
                out.push('(');
                self.fts(include, out);
                out.push_str(" NOT ");
                self.fts(exclude, out);
                out.push(')');
            }
        }
    }

    fn filter(&mut self, key: &str, value: &str, negative: bool) -> Result<()> {
        ensure!(!value.is_empty(), "missing {key} value");
        if key == "prefer" {
            ensure!(!negative && value.eq_ignore_ascii_case("recent"),
                    "use prefer:recent to boost fresh captures");
            self.recent = true;
            return Ok(());
        }
        let languages;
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
                // The canonical URL includes its lowercase host verbatim.
                // Most rows can avoid decoding host references altogether.
                self.args.push(host.clone().into());
                self.args.push(host.clone().into());
                let suffix = Sql::Text(format!(".{host}"));
                self.args.extend([suffix.clone(), suffix]);
                // New rows can store the host as a length into a canonical
                // URL. Legacy rows still have a literal, lower-case host.
                "instr(d.url,?)>0 AND EXISTS (SELECT 1 FROM (SELECT CASE WHEN substr(d.host,1,1)='@'
                    THEN substr(d.url,instr(d.url,'://')+3,CAST(substr(d.host,2) AS INTEGER))
                    ELSE d.host END AS h) WHERE h=? OR substr(h,-length(?))=?)"
            }
            "category" => {
                self.args.push(Sql::Integer(categories::mask(value)?));
                "(sift_categories(d.url) & ?) != 0"
            }
            "lang" => {
                let codes: Vec<_> = value.split(',').collect();
                ensure!(codes.len() <= 16, "at most 16 languages per filter");
                for code in &codes {
                    ensure!(!code.is_empty() && code.len() <= 32 &&
                        code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                        "invalid language");
                    self.args.push(code.to_ascii_lowercase().into());
                }
                languages = format!("d.lang IN ({})", vec!["?"; codes.len()].join(","));
                languages.as_str()
            }
            "tier" => {
                let v = value.to_ascii_lowercase();
                ensure!(
                    matches!(v.as_str(), "full" | "passage" | "compact"),
                    "invalid tier"
                );
                self.args.push(v.into());
                "d.tier = ?"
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
            // U+F8FF is a synthetic position separating sparse excerpts.
            options.q.len() <= 2048 && !input.contains(['\0','\u{f8ff}']),
            "invalid or oversized query"
        );
        let mut plan = Self::default();
        for (name, val) in [("lang", &options.lang), ("site", &options.site),
                            ("category", &options.category)] {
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
            let mut field = None;
            let mut filter = None;
            if let Some((k, v)) = word.split_once(':') {
                let key = k.to_ascii_lowercase();
                match key.as_str() {
                    "intitle" => field = Some(1),
                    "inurl" => field = Some(2),
                    "site" | "lang" | "tier" | "after" | "before" | "filetype" | "category" | "prefer" => {
                        filter = Some(key)
                    }
                    _ => {}
                }
                if field.is_some() || filter.is_some() {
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
            plan.structured |= quoted || prefix || negative || field.is_some();
            if negative {
                tokens.push(Token::Not);
            } else {
                plan.terms.push(word.to_lowercase());
            }
            tokens.push(Token::Atom(plan.literals.len()));
            plan.literals.push(Literal { text: word, field, prefix, quoted });
        }
        ensure!(depth == 0, "unclosed group");
        if !tokens.is_empty() {
            plan.has_exclusions = tokens.contains(&Token::Not);
            let mut parser = Parser {
                tokens: &tokens,
                pos: 0,
            };
            let mut expr = parser.expression()?;
            ensure!(parser.peek().is_none(), "unexpected query operator");
            if options.arabic { expand_arabic(&mut expr, &mut plan.literals); }
            plan.expression = Some(expr);
        }
        ensure!(
            plan.expression.is_some() || !plan.filters.is_empty() || options.vector.is_some(),
            "enter a search query"
        );
        Ok(plan)
    }
}

// Expand only positive, unquoted terms. Explicit spellings, URL filters,
// wildcard prefixes and the right side of NOT keep their original meaning.
fn expand_arabic(expr: &mut Expr, literals: &mut Vec<Literal>) {
    match expr {
        Expr::Atom(i) => {
            let literal = &literals[*i];
            if literal.quoted || literal.prefix || literal.field == Some(2) { return; }
            let field = literal.field;
            let mut choices = vec![Expr::Atom(*i)];
            for text in tokenize::arabic_variants(&literal.text) {
                if literals.len() >= 64 { break; }
                choices.push(Expr::Atom(literals.len()));
                literals.push(Literal { text, field, prefix: false, quoted: false });
            }
            if choices.len() > 1 { *expr = Expr::Or(choices); }
        }
        Expr::And(v) | Expr::Or(v) => {
            for e in v { expand_arabic(e, literals); }
        }
        Expr::Not(positive, _) => expand_arabic(positive, literals),
    }
}

// Expansion is restricted to positive, plain unions. The strict verifier
// and filtered searches always see the user's unchanged expression.
fn expand_terms(db:&Connection,plan:&mut Plan)->Result<()> {
    if !plan.filters.is_empty() || plan.has_exclusions || plan.recent ||
       plan.literals.iter().any(|l|l.prefix || l.quoted || l.field.is_some()) {return Ok(());}
    let simple=match &plan.expression {
        Some(Expr::Atom(0))=>true,
        Some(Expr::Or(v))=>v.iter().all(|e|matches!(e,Expr::Atom(_))),
        _=>false,
    };
    if !simple {return Ok(());}
    let mut terms=std::collections::BTreeSet::new();
    for literal in &plan.literals {terms.insert(literal.text.to_lowercase());}
    let n=plan.literals.len();
    let mut additions=Vec::new();
    for literal in &plan.literals {
        if n+additions.len()>=64 {break;}
        for text in crate::language15::expand(db,&literal.text)? {
            if n+additions.len()>=64 {break;}
            if terms.insert(text.to_lowercase()) { additions.push(text); }
        }
    }
    if !additions.is_empty() {
        for text in additions {
            plan.terms.push(text.to_lowercase());
            plan.literals.push(Literal{text,field:None,prefix:false,quoted:false});
        }
        plan.expression=Some(Expr::Or((0..plan.literals.len()).map(Expr::Atom).collect()));
    }
    Ok(())
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn atom(&mut self) -> Result<Expr> {
        match self.peek() {
            Some(Token::Atom(i)) => {
                let result = Expr::Atom(*i);
                self.pos += 1;
                Ok(result)
            }
            Some(Token::Open) => {
                self.pos += 1;
                let expr = self.expression()?;
                ensure!(self.peek() == Some(&Token::Close), "expected ')'");
                self.pos += 1;
                Ok(expr)
            }
            _ => bail!("expected a term or phrase"),
        }
    }

    // Negatives apply to the whole conjunction. FTS5's NOT is binary, so
    // postpone leading exclusions until there is a positive set to subtract from.
    fn conjunction(&mut self) -> Result<Expr> {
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
        let expr = if include.len() == 1 { include.pop().unwrap() } else { Expr::And(include) };
        if exclude.is_empty() { return Ok(expr); }
        let neg = if exclude.len() == 1 { exclude.pop().unwrap() } else { Expr::Or(exclude) };
        Ok(Expr::Not(Box::new(expr), Box::new(neg)))
    }

    fn expression(&mut self) -> Result<Expr> {
        let mut groups = vec![self.conjunction()?];
        while self.peek() == Some(&Token::Or) {
            self.pos += 1;
            groups.push(self.conjunction()?);
        }
        Ok(if groups.len() == 1 { groups.pop().unwrap() } else { Expr::Or(groups) })
    }
}

#[derive(Default)]
struct Candidate {
    id: i64,
    quality: f64,
    seo: f64,
    pagerank: f64,
    timestamp: i64,
    bm25: f64,
    lexical_rank: usize,
    vector_rank: usize,
    similarity: f64,
    score: f64,
}

const MONTH: f64 = 30.0 * 86400.0;
const FRESH_WEIGHT: f64 = 0.04;
const MAX_BONUS: f64 = 0.08 + FRESH_WEIGHT + 0.03 + 0.05;

impl Candidate {
    fn boost(&self, now: i64) -> f64 {
        let age = now.saturating_sub(self.timestamp).max(0) as f64;
        let fresh = 1.0 / (1.0 + age / MONTH);
        1.0 + 0.08 * self.quality.clamp(0.0, 1.0)
            + FRESH_WEIGHT * fresh
            + 0.03 * self.seo
            + 0.05 * self.pagerank
    }
}

// An existing contentless FTS cannot be rebuilt from clipped display text.
// Match weights to the actual column order, including unmodified v0.1 stores.
fn layout(db: &Connection) -> Result<(&'static str, &'static str, &'static str)> {
    let mut stmt = db.prepare_cached(
        "SELECT name,EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='ranks')
         FROM pragma_table_info('fts') WHERE cid=0",
    )?;
    let (first, has_ranks): (String, bool) =
        stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let weights = match first.as_str() {
        "body" => "bm25(1.0,5.0,0.4)",
        "title" => "bm25(5.0,1.0,0.4)",
        _ => bail!("unsupported FTS column order"),
    };
    let (join, signals) = if has_ranks {
        (
            "LEFT JOIN ranks r ON r.id=d.id",
            "coalesce(r.seo,0.0),coalesce(r.pagerank,0.0)",
        )
    } else {
        ("", "0.0,0.0")
    };
    Ok((weights, join, signals))
}

fn lexical_metadata(row: &rusqlite::Row<'_>, index: usize, id: i64, bm25: f64)
    -> rusqlite::Result<Candidate> {
    Ok(Candidate {
        id,
        quality: row.get(0)?,
        timestamp: row.get(1)?,
        bm25,
        seo: row.get::<_, f64>(2)?.clamp(0.0, 1.0),
        pagerank: row.get::<_, f64>(3)?.clamp(0.0, 1.0),
        lexical_rank: index + 1,
        ..Candidate::default()
    })
}

// The API reports the size of the original candidate window even when
// conservative bounds prove some hits cannot enter the requested prefix.
fn candidates(
    db: &Connection, plan: &Plan, vector: Option<&[f32]>, end: usize, own_snapshot: bool,
    window: usize,
) -> Result<(Vec<Candidate>, usize, Option<confidence::Report>)> {
    let (weights, join, signals) = layout(db)?;
    let mut results = Vec::new();
    let browse = plan.expression.is_none() && vector.is_none();
    let use_packed = plan.expression.is_some() && packed::active(db)?;
    if use_packed {
        let expr = plan.expression.as_ref().context("missing lexical plan")?;
        // Score the delta and sealed postings together, then hydrate only
        // the bounded, already filtered top window inside this snapshot.
        let atoms = plan.atoms()?;
        let plain = plan.literals.iter().all(|l| !l.quoted);
        let reference = if plan.filters.is_empty() && !plan.recent && vector.is_none() && end != usize::MAX {
            crate::reference::load(db, &atoms, expr, plain)?
        } else { None };
        let supplementary = if reference.is_none() && plan.filters.is_empty() && !plan.recent
            && !plan.has_exclusions && plan.literals.iter().all(|l| !l.quoted)
            && vector.is_none() && end != usize::MAX {
            crate::champions::lookup(db, &atoms, expr)?
        } else { None };
        let bound = if vector.is_none() && !plan.recent && supplementary.is_none() {
            end.min(window)
        } else { 0 };
        let hits = if let Some(model)=&reference {
            packed::frozen_scores(db, &atoms, expr, window, model)?
        } else {
            packed::search_bounded(db, &atoms, expr, &plan.filters, &plan.args, window, bound)?
        };
        let hits = match supplementary {
            Some(extra) => crate::champions::merge(hits,extra,window),
            None => hits,
        };
        let mut meta = db.prepare_cached(&format!(
            "SELECT d.quality,d.timestamp,{signals} FROM docs d {join} WHERE d.id=?"
        ))?;
        let mut read = |index: usize, id: i64, bm25: f64| -> Result<Candidate> {
            let mut item=meta.query_row([id], |row| lexical_metadata(row, index, id, bm25))?;
            if let Some(model)=&reference { item.quality=model.quality(id)?; }
            Ok(item)
        };
        // Fusion can revive any lexical hit, including an otherwise
        // uncompetitive one. Keep the entire vector path exhaustive.
        if reference.is_none() && vector.is_none() && !plan.recent && own_snapshot && hits.len() > end {
            if let Some(selected) = bounds::select(db, &hits, end, &mut read)? {
                return Ok((selected, hits.len(), None));
            }
        }
        if vector.is_none() { bounds::record_exact(hits.len()); }
        results.reserve(hits.len());
        for (index, (id, bm25)) in hits.into_iter().enumerate() {
            results.push(read(index, id, bm25)?);
        }
    } else if browse || plan.expression.is_some() {
        let (query, order) = if browse {
            (
                format!(
                    "SELECT d.id,d.quality,d.timestamp,0.0,{signals} FROM docs d {join} WHERE 1"
                ),
                "d.timestamp DESC,d.id",
            )
        } else {
            (
                format!(
                    "SELECT d.id,d.quality,d.timestamp,-fts.rank,{signals} FROM fts \
                     JOIN docs d ON d.id=fts.rowid {join} WHERE fts MATCH ? \
                     AND fts.rank MATCH '{weights}'"
                ),
                "fts.rank",
            )
        };
        let sql = format!("{query}{} ORDER BY {order} LIMIT {window}", plan.filters);
        let mut stmt = db.prepare_cached(&sql)?;
        let mut args = Vec::new();
        if let Some(expr) = &plan.expression {
            let mut text = String::new();
            plan.fts(expr, &mut text);
            args.push(Sql::Text(text));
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
                seo: row.get::<_, f64>(4)?.clamp(0.0, 1.0),
                pagerank: row.get::<_, f64>(5)?.clamp(0.0, 1.0),
                lexical_rank: results.len() + 1,
                ..Candidate::default()
            };
            results.push(item);
        }
    }

    let lexical_count = results.len();
    let mut semantic_hits = 0;
    if let Some(v) = vector {
        // Only hybrid retrieval needs an index to fuse duplicate hits by ID.
        let mut by_id: BTreeMap<i64, usize> =
            results.iter().enumerate().map(|(i, c)| (c.id, i)).collect();
        // Metadata restrictions are repeated for semantic-only matches. An
        // explicit Boolean/field/phrase query may never admit a nonlexical hit.
        let sql = format!(
            "SELECT d.quality,d.timestamp,{signals} FROM docs d {join} WHERE d.id=?{}",
            plan.filters
        );
        let mut meta = db.prepare_cached(&sql)?;
        let mut args = vec![Sql::Integer(0)];
        args.extend_from_slice(&plan.args);
        let neighbors = if plan.structured || (plan.expression.is_some() && vector::rerank_only()?) {
            vector::score_ids(db, v, by_id.keys().copied())?
        } else {
            vector::candidates(db, v, window, !plan.filters.is_empty())?
        };
        for (id, similarity) in neighbors {
            if semantic_hits >= window { break; }
            if !similarity.is_finite() || similarity <= 0.0 {
                continue;
            }
            let index = match by_id.entry(id) {
                Entry::Occupied(existing) => *existing.get(),
                Entry::Vacant(_) if plan.structured => continue,
                Entry::Vacant(slot) => {
                    args[0] = Sql::Integer(id);
                    let mut rows = meta.query(params_from_iter(args.iter()))?;
                    let Some(row) = rows.next()? else { continue };
                    let index = results.len();
                    results.push(Candidate {
                        id,
                        quality: row.get(0)?,
                        timestamp: row.get(1)?,
                        seo: row.get::<_, f64>(2)?.clamp(0.0, 1.0),
                        pagerank: row.get::<_, f64>(3)?.clamp(0.0, 1.0),
                        ..Candidate::default()
                    });
                    slot.insert(index);
                    index
                }
            };
            semantic_hits += 1;
            results[index].vector_rank = semantic_hits;
            results[index].similarity = similarity;
        }
    }
    let now = store::now();
    let mut blend = plan.fusion.unwrap_or_default();
    let mut confidence = None;
    if blend.confidence && semantic_hits > 0 {
        let report = confidence::assess(&results, blend, window);
        if let Some(depth) = report.expansion(lexical_count == window || semantic_hits == window) {
            drop(results);
            return candidates(db, plan, vector, end, own_snapshot, depth);
        }
        blend = report.blend;
        confidence = Some(report);
    }
    for item in &mut results {
        // Explicit preference only. This widens the default [1,1.2] score
        // interval, so both lexical pruning stages above are disabled.
        let mut boost = item.boost(now);
        if plan.recent {
            let age = now.saturating_sub(item.timestamp).max(0) as f64;
            boost *= 1.0 + 0.60 / (1.0 + age / (2.0 * 86400.0));
        }
        item.score = if browse {
            1.0 / item.lexical_rank as f64
        } else if semantic_hits > 0 {
            blend.score(item.lexical_rank, item.vector_rank) * boost
        } else {
            item.bm25 * boost
        };
    }
    let total = results.len();
    if let Some(report) = &mut confidence {
        confidence::refine(db, plan, &mut results, report)?;
    }
    Ok((results, total, confidence))
}

// Only the requested prefix needs a total order.
fn order_prefix(items: &mut [Candidate], end: usize) {
    let cmp = |a: &Candidate, b: &Candidate| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id));
    let count = end.min(items.len());
    if count < items.len() {
        items.select_nth_unstable_by(count, cmp);
    }
    items[..count].sort_unstable_by(cmp);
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
    seo: f64,
    pagerank: f64,
    snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<evidence::Evidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_group: Option<usize>,
}

struct Display<'db, 'q> {
    db: &'db Connection,
    stmt: rusqlite::CachedStatement<'db>,
    decoder: crate::columns::Reader,
    terms: &'q [String],
    inspection: Option<&'q Plan>,
    strict: bool,
    supplement: bool,
}

impl<'db, 'q> Display<'db, 'q> {
    fn new(db: &'db Connection, terms: &'q [String], inspection: Option<&'q Plan>,
           strict: bool) -> Result<Self> {
        // Fetch the content digest only on request. It is the stored hash of
        // the whitespace-normalized body, never a digest of raw downloaded HTML.
        let sql = if inspection.is_some() {
            "SELECT d.url,title,lang,tier,body,description,lower(hex(digest)) FROM docs d WHERE id=?"
        } else {
            "SELECT d.url,title,lang,tier,body,description FROM docs d WHERE id=?"
        };
        let stmt = db.prepare_cached(&crate::store::urls::expand(db, sql)?)?;
        Ok(Self { db, stmt, decoder: Default::default(), terms, inspection, strict, supplement: false })
    }

    fn hit(&mut self, item: &Candidate) -> Result<Option<Hit>> {
        let mut rows = self.stmt.query([item.id])?;
        let r = rows.next()?.context("missing indexed document")?;
        // A compact display may only be a publisher description. Strict
        // body verification should not pay for decoding those rows.
        if self.strict && !self.supplement && r.get_ref(3)?.as_str()? == "compact" { return Ok(None); }
        let packed = r.get_ref(4)?.as_blob()?;
        let (title, text) = if packed.is_empty() {
            (r.get(1)?, r.get(5)?)
        } else {
            self.decoder.search(self.db, item.id, packed, r.get_ref(1)?.as_str()?, r.get_ref(0)?.as_str()?)?
        };
        let url: String = r.get(0)?;
        let tier: String = r.get(3)?;
        let (evidence, snippet) = if let Some(plan) = self.inspection {
            let range = crate::passage::excerpt_range(&text, self.terms);
            let digest: String = r.get(6)?;
            if let Some(proof) = evidence::inspect(plan, range.clone(), &title, &url,
                &text, &tier, digest.clone(), self.strict) {
                (Some(proof), crate::passage::render(&text, range))
            } else if self.supplement {
                let mut found = None;
                for (offset, extra) in crate::proofs::read(self.db, item.id)? {
                    // Verify each original interval independently. Concatenation
                    // could create a match across two unrelated body fragments.
                    let local = crate::passage::excerpt_range(&extra, self.terms);
                    if let Some(mut proof) = evidence::inspect(plan, local.clone(), &title,
                            &url, &extra, "full", digest.clone(), true) {
                        proof.rebase(offset);
                        found = Some((Some(proof), crate::passage::render(&extra, local)));
                        break;
                    }
                }
                let Some(result) = found else { return Ok(None); };
                result
            } else { return Ok(None); }
        } else { (None, excerpt(&text, self.terms)) };
        Ok(Some(Hit {
            id: item.id,
            url,
            title,
            lang: r.get(2)?,
            tier,
            timestamp: item.timestamp,
            score: item.score,
            seo: item.seo,
            pagerank: item.pagerank,
            snippet,
            source_group: None,
            evidence,
        }))
    }
}

fn strict_lexical(db: &Connection, plan: &Plan, display: &mut Display<'_, '_>,
                  wanted: usize) -> Result<(Vec<Hit>, usize)> {
    let (_, join, signals) = layout(db)?;
    let expr = plan.expression.as_ref().context("missing lexical plan")?;
    // A strict exclusion may bypass the discovery guard only if the
    // complete Boolean expression can be checked against exact operands.
    if std::env::var("SIFT_PROOFS").as_deref()==Ok("1") &&
       (plan.filters.is_empty() || (plan.has_exclusions && plan.filters==" AND d.discovery<>1")) {
        let atoms=plan.atoms()?;
        let plain=plan.literals.iter().all(|l| !l.quoted);
        if atoms.iter().all(|a|a.field.is_none() && !a.prefix) {
            if let Some(model)=crate::reference::load(db,&atoms,expr,plain)? {
                if model.joint || (plain && !plan.has_exclusions && model.terms.iter().all(|t|t.df.is_some())) {
                    let hits=packed::frozen_scores(db,&atoms,expr,WINDOW,&model)?;
                    let mut meta=db.prepare_cached(&format!(
                        "SELECT d.quality,d.timestamp,{signals} FROM docs d {join} WHERE d.id=?"
                    ))?;
                    let now=store::now();
                    let mut ranked=Vec::with_capacity(hits.len());
                    for (i,(id,bm25)) in hits.into_iter().enumerate() {
                        let mut item=meta.query_row([id],|row|lexical_metadata(row,i,id,bm25))?;
                        item.quality=model.quality(id)?;
                        item.score=item.bm25*item.boost(now);
                        ranked.push(item);
                    }
                    let n=ranked.len();
                    order_prefix(&mut ranked,n);
                    display.supplement=true;
                    let mut output=Vec::new();
                    for item in &ranked {
                        if let Some(hit)=display.hit(item)? { output.push(hit); }
                        if output.len()==wanted { break; }
                    }
                    return Ok((output,n));
                }
            }
        }
    }
    // The cutoff applies only to the original retrieval window. Until
    // verification succeeds even the last candidate can be the winner.
    let hits = packed::search(db, &plan.atoms()?, expr, &plan.filters, &plan.args, WINDOW)?;
    let mut meta = db.prepare_cached(&format!(
        "SELECT d.quality,d.timestamp,{signals},d.tier='compact' FROM docs d {join} WHERE d.id=?"
    ))?;
    let mut output = Vec::with_capacity(wanted.min(hits.len()));
    bounds::walk(db, &hits, |i, id, bm25| {
        Ok(meta.query_row([id], |row| {
            if row.get::<_, bool>(4)? { return Ok(None); }
            lexical_metadata(row, i, id, bm25).map(Some)
        })?)
    }, |row| {
        if let Some(hit) = display.hit(row)? { output.push(hit); }
        Ok(output.len() == wanted)
    })?;
    Ok((output, hits.len()))
}

// The first result stays pinned. Convert the requested source indices to
// destinations, then apply the permutation without copying snippet strings.
fn diversify(query: &str, hits: &mut [Hit]) -> Result<()> {
    let views: Vec<_> = hits
        .iter()
        .map(|h| (h.title.as_str(), h.snippet.as_str(), h.url.as_str()))
        .collect();
    let (order, groups) = crate::explore::order_with_groups(query, &views);
    for (hit, group) in hits.iter_mut().zip(groups) { hit.source_group = group; }
    ensure!(
        order.len() == hits.len() && order.first() == Some(&0),
        "invalid exploration order"
    );
    let mut dest = vec![usize::MAX; hits.len()];
    for (to, from) in order.into_iter().enumerate() {
        ensure!(
            from < hits.len() && dest[from] == usize::MAX,
            "invalid exploration index"
        );
        dest[from] = to;
    }
    for i in 0..hits.len() {
        while dest[i] != i {
            let j = dest[i];
            hits.swap(i, j);
            dest.swap(i, j);
        }
    }
    Ok(())
}

/// First-stage BM25 retrieval for paired benchmarks. Includes parsing and
/// the same packed scorer as search, without rank features or display reads.
/// Restrict this API to flat, unfiltered queries on a fully sealed snapshot.
pub fn retrieval_ids(db: &Connection, q: &str, limit: usize) -> Result<Vec<(i64, f64)>> {
    ensure!((1..=1000).contains(&limit), "retrieval limit must be 1..=1000");
    ensure!(q.len() <= 2048, "oversized retrieval query");
    let plan = Plan::parse(&Search { q: q.to_owned(), lexical: true, ..Search::default() })?;
    let expr = plan.expression.as_ref().context("missing lexical query")?;
    let atoms = plan.atoms()?;
    let flat = match expr {
        Expr::Atom(_) => true,
        Expr::And(children) | Expr::Or(children) => {
            children.iter().all(|e| matches!(e, Expr::Atom(_)))
        }
        Expr::Not(_, _) => false,
    };
    ensure!(
        flat && !plan.recent && plan.filters.is_empty() && !q.contains('"') &&
            atoms.iter().all(|a| a.terms.len() == 1 && a.field.is_none() && !a.prefix),
        "retrieval accepts ordinary terms and flat AND or OR queries only"
    );
    let tx = if db.is_autocommit() { Some(db.unchecked_transaction()?) } else { None };
    ensure!(
        packed::active(db)? && db.prepare_cached(
            "SELECT 1 FROM packed_state WHERE id=1 AND pending=0 AND stale=0"
        )?.exists([])?,
        "retrieval requires a nonempty, fully packed index without retired slots"
    );
    let hits = packed::search(db, &atoms, expr, "", &[], limit)?;
    if let Some(tx) = tx { tx.commit()?; }
    Ok(hits)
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
    let mut plan = Plan::parse(options)?;
    if plan.filters.contains("d.url") {
        plan.filters = crate::store::urls::expand(db, &plan.filters)?.into_owned();
    }
    if plan.filters.contains("sift_categories(") { categories::install(db)?; }
    ensure!(!options.evidence_only || plan.expression.is_some(),
            "evidence_only requires search terms");
    // Omitting a word from the sparse discovery index cannot establish
    // its absence. Keep metadata exclusions (e.g. -site:) independent.
    if options.evidence_only && plan.has_exclusions && db.prepare_cached(
        "SELECT 1 FROM pragma_table_info('docs') WHERE name='discovery'")?.exists([])? {
        plan.filters.push_str(" AND d.discovery<>1");
    }
    let prompt = plan.terms.join(" ");
    let mut warnings = vec![];
    let embedded =
        if options.vector.is_none() && !options.lexical && !plan.structured && !prompt.is_empty() {
            match vector::embed_query(&prompt) {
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
    // Confidence mode can increase both filtered retrieval depths.
    // Load any process-local coefficients before acquiring the snapshot.
    if v.is_some() && plan.expression.is_some() {
        plan.fusion = fusion::select(&plan)?;
    }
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
    let compact = crate::seal19::any(db)?;
    if compact {
        warnings.push(crate::seal19::WARNING);
        if plan.has_exclusions {
            // A missing operand is inconclusive on a projected document.
            plan.filters.push_str(" AND d.body<>x'ee'");
        }
    }
    if options.lexical && !options.evidence_only && !options.arabic &&
       std::env::var("SIFT_EXPAND").as_deref()==Ok("1") &&
       std::env::var("SIFT_CHAMPIONS").as_deref()==Ok("1") {
        expand_terms(db,&mut plan)?;
    }
    // Process a consistent prefix on every page that intersects it, even if
    // the caller requests just one result at a time.
    let explore = options.explore && options.offset < RERANK && !prompt.is_empty();
    let reorder = rerank || explore;
    let begin = if reorder || options.evidence_only { 0 } else { options.offset };
    let end = (options.offset + limit).max(if reorder { RERANK } else { 0 });
    // Strict evidence filtering runs *before* pagination. A high ranked
    // URL without retained evidence must not spend a visible result slot.
    let mut anchors = plan.terms.clone();
    if options.arabic {
        anchors.extend(plan.literals.iter().map(|l| l.text.to_lowercase()));
    }
    anchors.sort_by_key(|s| std::cmp::Reverse(s.len()));
    // The passage selector skips duplicate and empty anchors before its cap.
    let inspection = (options.evidence || options.evidence_only).then_some(&plan);
    let mut display = Display::new(db, &anchors, inspection, options.evidence_only)?;
    let (mut hits, candidate_count, semantic, confidence) = if options.evidence_only && v.is_none()
            && !plan.recent && tx.is_some() && packed::active(db)? {
        let (verified, count) = strict_lexical(db, &plan, &mut display, end + 1)?;
        (verified, count, false, None)
    } else {
        let depth = if options.evidence_only { usize::MAX } else { end };
        let (mut ranked, count, report) = candidates(db, &plan, v, depth, tx.is_some(), WINDOW)?;
        order_prefix(&mut ranked, depth);
        let window = &ranked[begin.min(ranked.len())..depth.min(ranked.len())];
        let mut output = Vec::with_capacity(window.len().min(end + 1));
        for row in window {
            if let Some(hit) = display.hit(row)? { output.push(hit); }
            if options.evidence_only && output.len() == end + 1 { break; }
        }
        (output, count, ranked.iter().any(|c| c.vector_rank > 0), report)
    };
    drop(display);
    let page_count = if options.evidence_only { hits.len() } else { candidate_count };
    if let Some(tx) = tx {
        tx.commit()?;
    }

    // Restrict the optional external second stage to uncertain lists. Keep
    // the same prefix materialized regardless of pagination or the gate.
    let rerank = rerank && confidence.as_ref().is_none_or(|r| r.ambiguous);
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

    if explore && hits.len() > 1 {
        let n = hits.len().min(RERANK);
        diversify(&prompt, &mut hits[..n])?;
    }
    let more = page_count > options.offset + limit;
    let mut visible = Vec::with_capacity(limit);
    // Inference can be slow. Drop pages withdrawn or replaced while the
    // external reranker was working. AUTOINCREMENT prevents stale ID reuse.
    let mut current = db.prepare_cached("SELECT 1 FROM docs WHERE id=?")?;
    for hit in hits.into_iter().skip(options.offset - begin).take(limit) {
        if !rerank || current.exists([hit.id])? {
            visible.push(hit);
        }
    }
    let mut response = json!({
        "query": options.q, "results": visible, "limit": limit, "offset": options.offset,
        "has_more": more && options.offset + limit <= MAX_OFFSET,
        "window_limited": more && options.offset + limit > MAX_OFFSET,
        "candidates": candidate_count,
        "semantic": semantic,
        "reranked": reranked, "explore": options.explore, "warnings": warnings,
        "elapsed_ms": start.elapsed().as_secs_f64() * 1000.0
    });
    if compact { response["partial"] = json!(true); }
    if semantic {
        if let Some(report) = confidence {
            // Restrict optional local training traces to the visible results.
            // Hidden evidence candidates and removed rows never leave search.
            for (i, hit) in visible.iter().enumerate() {
                if let Some(features) = report.features(hit.id) {
                    response["results"][i]["confidence_features"] = json!(features);
                }
            }
            response["fusion"] = json!(report.blend);
            response["confidence"] = json!(report);
        } else if let Some(blend) = plan.fusion { response["fusion"] = json!(blend); }
    }
    Ok(response)
}

/// Prefix range over the index vocabulary. Only the final word is completed.
/// These are index terms, never a log of previously submitted user queries.
pub fn suggest(db: &Connection, prefix: &str, limit: usize) -> Result<Vec<String>> {
    ensure!(prefix.len() <= 2048, "suggestion prefix too long");
    ensure!(!prefix.contains('\u{f8ff}'), "invalid suggestion prefix");
    let start = prefix
        .rfind(|c: char| !c.is_alphanumeric())
        .map_or(0, |i| i + prefix[i..].chars().next().unwrap().len_utf8());
    let lead = &prefix[..start];
    let word = prefix[start..].to_lowercase();
    if word.chars().count() < 2 || limit == 0 {
        return Ok(vec![]);
    }
    // A concurrent seal must not move a term between the two sources
    // halfway through suggestion lookup.
    let tx = if db.is_autocommit() { Some(db.unchecked_transaction()?) } else { None };
    let suggestions = completions(db, lead, &word, limit.min(20))?;
    if let Some(tx) = tx { tx.commit()?; }
    Ok(suggestions)
}

fn completions(db: &Connection, lead: &str, word: &str, limit: usize) -> Result<Vec<String>> {
    // Restrict the ranked pool so broad prefixes do not force sorting an
    // entire dictionary. The upper bound covers every Unicode word suffix.
    let mut candidates = packed::vocabulary(db, word, 256)?;
    candidates.retain(|(term,_)| !term.contains('\u{f8ff}'));
    candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(candidates.into_iter().take(limit)
        .map(|(term, _)| format!("{lead}{term}")).collect())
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

    // Construct both on-disk layouts without relying on a writer migration.
    fn fixture(body_first: bool) -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        let fields = if body_first {
            "body,title,url"
        } else {
            "title,body,url"
        };
        db.execute_batch(&format!(
            "CREATE TABLE docs(id INTEGER PRIMARY KEY, title TEXT, description TEXT,
                url TEXT, quality REAL DEFAULT 0, timestamp INTEGER DEFAULT 4000000000,
                body BLOB DEFAULT X'', lang TEXT DEFAULT 'en', tier TEXT DEFAULT 'compact');
             CREATE VIRTUAL TABLE fts USING fts5({fields},content='',contentless_delete=1);
             INSERT INTO docs(id,title,description,url) VALUES
                (1,'guide','lithium cells','https://example.org/a'),
                (2,'lithium','guide cells','https://example.org/b');
             INSERT INTO fts(rowid,title,body,url) SELECT id,title,description,url FROM docs;"
        ))?;
        Ok(db)
    }

    #[test]
    fn one_plan_preserves_phrase_fields_prefixes_and_grouped_negatives() -> Result<()> {
        let q = "-wind (intitle:\"Caf\u{e9} Solar\" OR inurl:paper-202*) battery -coal site:docs.example";
        let plan = Plan::parse(&lexical(q))?;
        let atoms = plan.atoms()?;
        assert_eq!(atoms.len(), 5);
        assert_eq!(atoms[1].terms, ["cafe", "solar"]);
        assert_eq!(atoms[1].field, Some(1));
        assert!(!atoms[1].prefix);
        assert_eq!(atoms[2].terms, ["paper", "202"]);
        assert_eq!(atoms[2].field, Some(2));
        assert!(atoms[2].prefix);
        assert_eq!(atoms[3].field, None);
        assert_eq!(plan.args, ["docs.example", "docs.example", ".docs.example", ".docs.example"]
            .map(|host| Sql::Text(host.into())));
        let mut text = String::new();
        plan.fts(plan.expression.as_ref().unwrap(), &mut text);
        assert_eq!(text, "(((title:\"Caf\u{e9} Solar\" OR url:\"paper-202\"*) AND \"battery\") NOT (\"wind\" OR \"coal\"))");
        let db = fixture(true)?;
        let hits = search(&db, &lexical("-wind (intitle:lithium OR inurl:org-a*) cells -coal"))?;
        assert_eq!(hits["candidates"], 2);
        Ok(())
    }

    #[test]
    fn site_prefilter_keeps_only_exact_hosts_and_subdomains() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE docs(id INTEGER PRIMARY KEY, url TEXT, host TEXT);
             INSERT INTO docs VALUES
                (1,'https://example.org/news','example.org'),
                (2,'https://docs.example.org:8443/page','@16'),
                (3,'https://wrongexample.org/','@16'),
                (4,'https://other.org/example.org','other.org'),
                (5,'https://example.org.invalid/','@19'),
                (6,'https://other.org/','@9');"
        )?;
        let ids = |query: &str| -> Result<Vec<i64>> {
            let plan = Plan::parse(&lexical(query))?;
            let sql = format!("SELECT d.id FROM docs d WHERE 1{} ORDER BY d.id", plan.filters);
            let mut stmt = db.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(&plan.args), |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
        };
        assert_eq!(ids("site:EXAMPLE.ORG")?, vec![1, 2]);
        assert_eq!(ids("solar -site:example.org")?, vec![3, 4, 5, 6]);
        assert_eq!(ids("site:example.org -site:docs.example.org")?, vec![1]);
        Ok(())
    }

    #[test]
    fn legacy_and_body_first_have_identical_weights_and_hits() -> Result<()> {
        let old = fixture(false)?;
        let new = fixture(true)?;
        new.execute_batch("CREATE TABLE ranks(id INTEGER PRIMARY KEY,seo REAL,pagerank REAL)")?;
        for q in ["lithium", "intitle:lithium", "inurl:example", "\"lithium cells\""] {
            let a = search(&old, &lexical(q))?;
            let b = search(&new, &lexical(q))?;
            assert_eq!(a["results"], b["results"]);
            assert!(!a["results"].as_array().unwrap().is_empty());
        }
        let result = search(&old, &lexical("lithium"))?;
        assert_eq!(result["results"][0]["id"], 2);
        assert_eq!(result["results"][0]["seo"], 0.0);
        assert_eq!(result["results"][0]["pagerank"], 0.0);
        Ok(())
    }

    #[test]
    fn rank_signals_break_ties_within_a_bounded_boost() -> Result<()> {
        let db = fixture(true)?;
        db.execute_batch("CREATE TABLE ranks(id INTEGER PRIMARY KEY,seo REAL,pagerank REAL)")?;
        let first = search(&db, &lexical("cells"))?;
        assert_eq!(first["results"][0]["id"], 1);
        let base = first["results"][0]["score"].as_f64().unwrap();
        db.execute_batch("INSERT INTO ranks(id,seo,pagerank) VALUES(2,0.75,1.0)")?;
        let promoted = search(&db, &lexical("cells"))?;
        let top = &promoted["results"][0];
        assert_eq!(top["id"], 2);
        assert_eq!(top["seo"], 0.75);
        assert_eq!(top["pagerank"], 1.0);
        let score = top["score"].as_f64().unwrap();
        assert!(base < score && score <= base * 1.08);
        assert_eq!(promoted["results"][1]["seo"], 0.0);
        assert_eq!(promoted["explore"], false);
        Ok(())
    }

    #[test]
    fn recent_is_explicit_and_language_alternatives_form_one_predicate() -> Result<()> {
        let db = fixture(true)?;
        db.execute_batch(
            "UPDATE docs SET quality=1,timestamp=1 WHERE id=1;
             UPDATE docs SET lang='ar' WHERE id=2;"
        )?;
        assert_eq!(search(&db,&lexical("cells"))?["results"][0]["id"],1);
        let fresh = search(&db,&lexical("cells prefer:recent lang:EN,ar"))?;
        assert_eq!(fresh["candidates"],2);
        assert_eq!(fresh["results"][0]["id"],2);
        assert_eq!(search(&db,&lexical("cells -lang:en,fr"))?["results"][0]["id"],2);
        assert!(suggest(&db,"red \u{f8ff}",2).is_err());
        Ok(())
    }

    #[test]
    fn semantic_filter_and_structured_ranking_survive_global_truncation() -> Result<()> {
        let db = fixture(true)?;
        vector::init(&db)?;
        let v = vec![1.0; 256];
        vector::index(&db, 1, &v)?;
        db.execute_batch(
            "WITH RECURSIVE ids(i) AS (SELECT 3 UNION ALL SELECT i+1 FROM ids WHERE i<5000)
             INSERT INTO docs(id,title,description,url,lang)
                 SELECT i,'signal','archive','https://example.org/'||i,
                        CASE WHEN i=2500 THEN 'fr' ELSE 'en' END FROM ids;
             INSERT INTO vector_codes SELECT id,(SELECT code FROM vector_codes WHERE id=1)
                 FROM docs WHERE id>1;
             INSERT INTO fts(rowid,title,body,url) SELECT id,title,description,url
                 FROM docs WHERE id=2500;"
        )?;
        assert!(vector::search(&db,&v,WINDOW)?.iter().all(|&(id,_)|id!=2500));
        for q in ["lang:fr","intitle:signal"] {
            let options = Search {q:q.into(),vector:Some(v.clone()),..Search::default()};
            let reply = search(&db,&options)?;
            assert_eq!(reply["semantic"],true);
            assert_eq!(reply["candidates"],1);
            assert_eq!(reply["results"][0]["id"],2500);
        }
        Ok(())
    }

    #[test]
    fn confidence_keeps_structured_constraints_and_same_paging_pool() -> Result<()> {
        let db = fixture(true)?;
        vector::init(&db)?;
        let v = vec![1.0; 128];
        for id in 1..=2 { vector::index(&db, id, &v)?; }
        let mut plan = Plan::parse(&lexical("intitle:lithium"))?;
        let mut blend = fusion::Blend::default();
        blend.confidence = true;
        plan.fusion = Some(blend);
        let (one, count, report) = candidates(&db, &plan, Some(&v), 1, true, WINDOW)?;
        assert_eq!(count, 1);
        assert_eq!(one[0].id, 2);
        assert_eq!(report.unwrap().depth, WINDOW);
        let mut plan = Plan::parse(&lexical("lithium"))?;
        plan.fusion = Some(blend);
        let (mut first, _, _) = candidates(&db, &plan, Some(&v), 1, true, WINDOW)?;
        let (mut all, _, _) = candidates(&db, &plan, Some(&v), 2, true, WINDOW)?;
        order_prefix(&mut first, 1);
        order_prefix(&mut all, 2);
        assert_eq!(first[0].id, all[0].id);
        assert_eq!(all.len(), 2);
        Ok(())
    }

    #[test]
    fn explore_preserves_the_first_hit_and_page_boundaries() -> Result<()> {
        let db = fixture(true)?;
        db.execute_batch(
            "WITH RECURSIVE ids(i) AS (SELECT 3 UNION ALL SELECT i+1 FROM ids WHERE i<35)
             INSERT INTO docs(id,title,description,url)
             SELECT i,'guide','cells sample','https://lab.example/'||i FROM ids;
             INSERT INTO fts(rowid,title,body,url) SELECT id,title,description,url FROM docs WHERE id>=3;",
        )?;
        let mut opts = lexical("cells");
        opts.limit = 35;
        let normal = search(&db, &opts)?;
        opts.explore = true;
        let full = search(&db, &opts)?;
        let rows = full["results"].as_array().unwrap();
        assert_eq!(rows.len(), 35);
        assert_eq!(full["explore"], true);
        assert_eq!(rows[0]["id"], normal["results"][0]["id"]);
        assert_eq!(&rows[30..], &normal["results"].as_array().unwrap()[30..]);
        opts.limit = 7;
        for offset in (0..35).step_by(7) {
            opts.offset = offset;
            let page = search(&db, &opts)?;
            assert_eq!(page["candidates"], 35);
            assert_eq!(page["has_more"], offset + 7 < 35);
            assert_eq!(
                page["results"].as_array().unwrap().as_slice(),
                &rows[offset..offset + 7]
            );
        }
        Ok(())
    }

    #[test]
    fn retrieval_benchmark_keeps_bm25_ties_and_rejects_mixed_inputs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut writer = Store::open(dir.path(), None)?;
        let page = |id: i64| Document {
            url: format!("https://example.org/doc/{id}"),
            title: "News report".into(),
            text: format!("coastal forecast {id}"),
            quality: id as f64 / 100.0,
            ..Default::default()
        };
        writer.put_batch((1..=20).map(page).collect())?;
        assert!(retrieval_ids(&writer.db, "coastal", 5).is_err());
        writer.pack()?;
        for q in ["coastal", "coastal forecast", "coastal AND forecast", "coastal OR forecast"] {
            let top = retrieval_ids(&writer.db, q, 5)?;
            let all = retrieval_ids(&writer.db, q, 1000)?;
            assert_eq!(all.len(), 20);
            assert_eq!(top, all[..5]);
            assert_eq!(top.iter().map(|h| h.0).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
            assert!(top.iter().all(|(_, score)| score.is_finite() && *score > 0.0));
        }
        for q in ["coastal site:example.org", "coast*", "coastal NOT news", "inurl:doc",
                  "coastal OR (forecast AND news)", "\"coastal forecast\""] {
            assert!(retrieval_ids(&writer.db, q, 5).is_err(), "{q}");
        }
        assert!(retrieval_ids(&writer.db, "coastal", 0).is_err());
        assert!(retrieval_ids(&writer.db, "coastal", 1001).is_err());
        writer.put(page(21))?;
        assert!(retrieval_ids(&writer.db, "coastal", 5).is_err());
        writer.pack()?;
        writer.block(&page(3).url)?;
        assert!(retrieval_ids(&writer.db, "coastal", 5).is_err());
        Ok(())
    }

    #[test]
    fn selected_prefix_matches_full_order_across_ties() {
        let mut items: Vec<_> = (1..=WINDOW as i64)
            .rev()
            .map(|id| Candidate {
                id,
                score: (id % 17) as f64,
                ..Candidate::default()
            })
            .collect();
        let mut expected: Vec<_> = items.iter().map(|c| c.id).collect();
        expected.sort_by_key(|&id| (-(id % 17), id));
        for n in [1, 10, RERANK, 100, 999, WINDOW - 1, WINDOW] {
            order_prefix(&mut items, n);
            let got: Vec<_> = items[..n].iter().map(|c| c.id).collect();
            assert_eq!(got.as_slice(), &expected[..n]);
            assert_eq!(items.len(), WINDOW);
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
            "red \u{f8ff} moon",
            "\"red \u{f8ff} moon\"",
            "red lang:en,,ar",
            "red -prefer:recent",
            "red prefer:unsupported",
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
        let (shortlist, _, _) = candidates(&s.db, &plan, Some(&v), 1, true, WINDOW)?;
        assert_eq!(shortlist.len(), 1);
        Ok(())
    }

    #[test]
    fn category_applies_before_limits_and_also_to_vector_only_hits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        for (i,address) in ["https://news.example.org/one","https://arxiv.org/abs/1",
                "https://hobby.example/reuters.com/page","https://www.nasa.gov/articles/",
                "https://dev.example/tech/three"].into_iter().enumerate() {
            s.put(Document { url: address.into(), text: format!("coastal record {i}"),
                quality: 0.9 - i as f64 / 10.0, embedding: Some(vec![1.0;256]),
                ..Default::default() })?;
        }
        let verify = |db: &Connection| -> Result<()> {
            let mut q = lexical("coastal category:SCIENCE,news -category:research");
            q.limit = 1;
            let first = search(db, &q)?;
            assert_eq!(first["candidates"], 2);
            assert_eq!(first["has_more"], true);
            q.offset = 1;
            let next = search(db, &q)?;
            assert_ne!(first["results"][0]["id"], next["results"][0]["id"]);
            assert_eq!(search(db,&lexical("category:news"))?["candidates"], 1);
            assert_eq!(search(db,&lexical("coastal category:publication"))?["candidates"], 1);
            let vector = Search { vector: Some(vec![1.0;256]), category: "tech".into(),
                ..Default::default() };
            assert_eq!(search(db,&vector)?["candidates"], 1);
            assert!(search(db,&lexical("coastal category:news,,research")).is_err());
            assert!(search(db,&lexical("category:unrecognized")).is_err());
            Ok(())
        };
        verify(&s.db)?;
        s.pack()?;
        let reader = Store::reader(dir.path())?;
        verify(&reader.db)
    }

    #[test]
    fn arabic_expansion_keeps_original_spelling_and_exact_quotes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        for (i,body) in ["بغداد ٢٠٢٦ تقنية", "كتاب اربيل", "أين الكتاب", "Baghdad field notes"].into_iter().enumerate() {
            s.put(Document { url: format!("https://example.org/n/{i}"), text: body.into(),
                title: "guide".into(), ..Default::default() })?;
        }
        let verify = |db: &Connection| -> Result<()> {
            let count = |q| -> Result<usize> {
                let mut opts = lexical(q);
                opts.arabic = true;
                Ok(search(db,&opts)?["results"].as_array().unwrap().len())
            };
            assert_eq!(count("baghdad 2026")?,1);
            assert_eq!(count("بَغْدَاد")?,2);
            assert_eq!(count("الكتاب")?,2);
            assert_eq!(count("أربيل")?,1);
            assert_eq!(count("وين")?,1);
            assert_eq!(count("\"الكتاب\"")?,1);
            assert_eq!(count("baghdad -بغداد")?,1);
            assert_eq!(search(db,&lexical("baghdad"))?["candidates"],1);
            Ok(())
        };
        verify(&s.db)?;
        s.pack()?;
        verify(&s.db)
    }

    #[test]
    fn evidence_checks_contiguous_text_and_filters_before_paging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let long = format!("  الشمس solar grid {} battery  ", "زيت ".repeat(260));
        for (i,(title,body,tier)) in [
            ("solar grid","title alone","full"),
            ("compact entry","compact solar grid","compact"),
            ("archive",long.as_str(),"full"),
            ("report","second solar grid","passage"),
            ("punctuation","solar, grid","full"),
        ].into_iter().enumerate() {
            s.put(Document { url: format!("https://example.org/d/{i}"), title: title.into(), text: body.into(),
                tier: tier.into(), description: "solar grid".into(), timestamp: 4_000_000_000,
                ..Default::default() })?;
        }
        let verify = |db:&Connection| -> Result<()> {
            let mut q = lexical("\"solar grid\"");
            q.evidence = true;
            let all = search(db,&q)?;
            let rows = all["results"].as_array().unwrap();
            assert_eq!(rows.len(),5);
            let proof = |i: i64| &rows.iter().find(|r| r["id"] == i).unwrap()["evidence"];
            assert_eq!(proof(1)["match_field"],"title");
            assert_eq!(proof(2)["match_field"],"summary");
            assert_eq!(proof(3)["exact_phrase_verified"],true);
            assert_eq!(proof(4)["body_digest"].as_str().unwrap().len(),64);
            assert_eq!(proof(5)["exact_phrase_verified"],false);
            q.evidence_only = true;
            q.limit = 1;
            q.evidence = false;
            let first = search(db,&q)?;
            assert_eq!(first["has_more"],true);
            q.offset = 1;
            let last = search(db,&q)?;
            assert_eq!(last["has_more"],false);
            assert_ne!(first["results"][0]["id"],last["results"][0]["id"]);
            for reply in [first,last] {
                assert_eq!(reply["results"][0]["evidence"]["match_field"],"body");
            }
            q.offset = 0;
            q.q = "solar battery".into();
            let page = search(db,&q)?;
            let e = &page["results"][0]["evidence"];
            assert_eq!(e["excerpt_contains_match"],false);
            assert_eq!(e["spans_cover_query"],true);
            let spans = e["spans"].as_array().unwrap();
            assert_eq!(spans.len(),2);
            for span in spans {
                let start = span["start_byte"].as_u64().unwrap() as usize;
                let end = span["end_byte"].as_u64().unwrap() as usize;
                assert_eq!(span["text"].as_str().unwrap(), &long[start..end]);
            }
            Ok(())
        };
        verify(&s.db)?;
        s.pack()?;
        verify(&s.db)
    }

    #[test]
    fn strict_exclusions_require_complete_lexical_coverage() -> Result<()> {
        let db = fixture(true)?;
        db.execute_batch(
            "ALTER TABLE docs ADD COLUMN digest BLOB DEFAULT X'00';
             ALTER TABLE docs ADD COLUMN discovery INTEGER DEFAULT 0;
             UPDATE docs SET tier='passage',discovery=(id=1);"
        )?;
        let mut opts = lexical("cells -coal");
        assert_eq!(search(&db,&opts)?["candidates"],2);
        opts.evidence_only = true;
        let result = search(&db,&opts)?;
        assert_eq!(result["candidates"],1);
        assert_eq!(result["results"][0]["id"],2);
        opts.q = "cells -lang:ar".into();
        assert_eq!(search(&db,&opts)?["candidates"],2);
        Ok(())
    }

    #[test]
    fn evidence_never_calls_a_clipped_token_an_exact_quote() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let body = format!("{} solarization then solar", "x".repeat(1530));
        s.put(Document { url: "https://example.org/one".into(), text: body,
            title: "guide".into(), tier:"passage".into(), ..Default::default() })?;
        let mut opts = lexical("\"solar\"");
        opts.evidence = true;
        let result = search(&s.db,&opts)?;
        assert_eq!(result["results"][0]["evidence"]["exact_phrase_verified"],false);
        opts.evidence_only = true;
        assert_eq!(search(&s.db,&opts)?["results"],json!([]));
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
