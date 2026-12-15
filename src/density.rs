//! A writer policy. Ordinary rows and explicitly selected display tiers always
//! retain the full lexical index. A discovery row retains a subset of positions.
use super::{used, Display, Document};
use anyhow::{ensure, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::sync::OnceLock;

#[path = "balanced.rs"]
mod balanced;
#[path = "impact.rs"]
mod impact;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct Policy {
    pub(super) target: u32,
    pub(super) premium_percent: u8,
    pub(super) balanced: bool,
    pub(super) impact: bool,
}

static POLICY: OnceLock<Policy> = OnceLock::new();

/// Set the discovery writer's mean page target and share of bytes for complete
/// pages. Configure once, before starting any ingest workers.
pub fn configure(target: u32, premium_percent: u8) -> Result<()> {
    configure_writer(target, premium_percent, false, false)
}

/// Spend more of the writer's byte budget on phrase and frequency evidence.
pub fn configure_balanced(target: u32, premium_percent: u8) -> Result<()> {
    configure_writer(target, premium_percent, true, false)
}

/// Independently select a display passage and an impact-priced lexical stream.
pub fn configure_impact(target: u32, premium_percent: u8) -> Result<()> {
    configure_writer(target, premium_percent, false, true)
}

pub(super) fn impact_signature(h: &mut blake3::Hasher) {
    impact::signature(h);
}

fn configure_writer(target: u32, premium_percent: u8, balanced: bool, impact: bool) -> Result<()> {
    ensure!((256..=8192).contains(&target), "target page bytes must be 256..8192");
    ensure!(premium_percent <= 100, "premium percent must be 0..100");
    let p = Policy { target, premium_percent, balanced, impact };
    if impact { impact::configure()?; }
    ensure!(POLICY.get_or_init(|| p) == &p, "density policy already configured");
    Ok(())
}

/// Apply only to captures from sources without an explicit quality field.
/// Ordinary imports bypass this hook, even for an explicit score of 0.5.
pub fn auto_quality(d: &mut Document) {
    // With complete postings retain the ordinary writer's quality and rank.
    if policy().is_some_and(|p| !p.impact || !impact::complete()) {
        balanced::estimate_quality(d);
    }
}

pub(crate) fn balanced_writes() -> bool {
    policy().is_some_and(|p| p.balanced)
}

pub(super) fn policy() -> Option<Policy> {
    POLICY.get().copied()
}

pub(super) fn init(db: &Connection) -> Result<()> {
    if !db.prepare("SELECT 1 FROM pragma_table_info('docs') WHERE name='discovery'")?.exists([])? {
        // Constant default leaves the pre-upgrade document B-tree untouched.
        db.execute_batch("ALTER TABLE docs ADD COLUMN discovery INTEGER NOT NULL DEFAULT 0")?;
    }
    // Class changes go through delete/insert because they change postings.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS density_counts(
            id INTEGER PRIMARY KEY CHECK(id=1),
            sparse INTEGER NOT NULL, premium INTEGER NOT NULL,
            sparse_bytes INTEGER NOT NULL, premium_bytes INTEGER NOT NULL);
         INSERT OR IGNORE INTO density_counts VALUES(1,0,0,0,0);
         CREATE TRIGGER IF NOT EXISTS density_add AFTER INSERT ON docs WHEN new.discovery<>0 BEGIN
            UPDATE density_counts SET sparse=sparse+(new.discovery=1),
                premium=premium+(new.discovery=2),
                sparse_bytes=sparse_bytes+new.size*(new.discovery=1),
                premium_bytes=premium_bytes+new.size*(new.discovery=2) WHERE id=1;
         END;
         CREATE TRIGGER IF NOT EXISTS density_remove AFTER DELETE ON docs WHEN old.discovery<>0 BEGIN
            UPDATE density_counts SET sparse=sparse-(old.discovery=1),
                premium=premium-(old.discovery=2),
                sparse_bytes=sparse_bytes-old.size*(old.discovery=1),
                premium_bytes=premium_bytes-old.size*(old.discovery=2) WHERE id=1;
         END;
         CREATE TRIGGER IF NOT EXISTS density_resize AFTER UPDATE OF size ON docs WHEN new.discovery<>0 BEGIN
            UPDATE density_counts SET sparse_bytes=sparse_bytes+(new.size-old.size)*(new.discovery=1),
                premium_bytes=premium_bytes+(new.size-old.size)*(new.discovery=2) WHERE id=1;
         END;"
    )?;
    Ok(())
}

fn present(db: &Connection) -> Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='density_counts'")?.exists([])?)
}

pub(super) fn stats(db: &Connection, live: u64, n: u64) -> Result<Value> {
    if !present(db)? { return Ok(Value::Null); }
    let p = policy();
    Ok(db.query_row("SELECT sparse,premium,sparse_bytes,premium_bytes FROM density_counts WHERE id=1",
        [], |r| Ok(json!({
            "discovery_documents":r.get::<_,i64>(0)?,
            "premium_documents":r.get::<_,i64>(1)?,
            "estimated_discovery_bytes":r.get::<_,i64>(2)?,
            "estimated_premium_bytes":r.get::<_,i64>(3)?,
            "database_bytes_per_document":(n>0).then(|| live as f64 / n as f64),
            "active_target_bytes":p.map(|v| v.target),
            "active_balanced":p.map(|v| v.balanced),
            "active_impact":p.map(|v| v.impact),
            "impact_settings":p.filter(|v| v.impact).map(|_| impact::stats()),
            "active_premium_percent":p.map(|v| v.premium_percent)
        })))?)
}

pub(super) fn check(db: &Connection) -> Result<()> {
    if !present(db)? { return Ok(()); }
    ensure!(db.prepare(
        "SELECT 1 FROM density_counts JOIN (
            SELECT total(discovery=1) s,total(discovery=2) p,
            total(size*(discovery=1)) sb,total(size*(discovery=2)) pb,
            total(discovery NOT IN (0,1,2)) bad FROM docs
          ) ON s=sparse AND p=premium AND sb=sparse_bytes AND pb=premium_bytes AND bad=0 WHERE id=1"
    )?.exists([])?, "discovery counters disagree with documents");
    Ok(())
}

// Unicode61 treats private-use characters as tokens. This unqueryable token
// consumes a position between separated runs in both FTS and packed segments.
const GAP: &str = " \u{f8ff} ";

#[derive(Clone, Copy, Default)]
struct Term {
    start: usize,
    end: usize,
    weight: usize,
    frequency: usize,
}

fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    // Preserve punctuation within identifiers and keep the original byte
    // offsets. Ideographic sentence marks also separate Unicode61 tokens.
    text.split(|c: char| c.is_whitespace() || matches!(c, '。' | '？' | '！' | '、' | '，'))
        .filter(|s| !s.is_empty())
        .map(move |s| (s.as_ptr() as usize - text.as_ptr() as usize, s))
}

fn word_hash(w: &str) -> u32 {
    w.bytes().fold(2166136261u32, |h,c|
        (h ^ u32::from(c.to_ascii_lowercase())).wrapping_mul(16777619))
}

const SLOTS: usize = 512;

// Bounded scratch space independent of document length. A collision here can
// only change which words win a slot. Actual indexed text is always verbatim.
fn scan(text: &str, window: usize) -> (&str, Vec<Term>) {
    let mut terms = vec![Term::default(); SLOTS];
    let mut best = (0, 0, 0);
    let mut start = 0;
    let mut score = 0;
    let mut seen = [0u64; 8];
    for (at, w) in words(text) {
        let end = at + w.len();
        if w.len() > window { continue; }
        if end - start > window {
            start = at;
            score = 0;
            seen.fill(0);
        }
        let mut digit = false;
        let mut letter = false;
        let mut width = 0;
        for c in w.chars() {
            digit |= c.is_numeric();
            letter |= c.is_alphabetic();
            width += 1;
        }
        if !digit && !letter { continue; }
        let slot = word_hash(w) as usize % terms.len();
        // Give mixed model names and numbers priority, without letting a long
        // string of digits or a URL monopolize the page.
        let weight = width.min(12) + 14 * usize::from(digit) + 12 * usize::from(digit && letter);
        let bit = 1 << (slot % 64);
        if seen[slot / 64] & bit == 0 {
            seen[slot / 64] |= bit;
            score += weight;
            if score > best.0 { best = (score, start, end); }
        }
        let term = &mut terms[slot];
        if w.eq_ignore_ascii_case(&text[term.start..term.end]) {
            term.frequency += 1;
        } else if weight > term.weight && w.len() <= 128 {
            *term = Term { start: at, end, weight, frequency: 1 };
        }
    }
    terms.retain(|t| t.weight > 0);
    // Keep short source strings intact, including repetitions and trailing
    // punctuation. The measured frame below may still need a shorter span.
    let span = if text.len() <= window { text } else { &text[best.1..best.2] };
    (span, terms)
}

fn lexical(text: &str, kept: &str, terms: &[Term], mut bytes: usize) -> String {
    let mut spans = Vec::new();
    let at = kept.as_ptr() as usize - text.as_ptr() as usize;
    // Keep an uninterrupted lead-in to the selected passage. The rest is
    // available to distinctive terms anywhere in the article, including its tail.
    let mut end = at;
    for (i, w) in words(kept) {
        if i + w.len() > bytes / 3 { break; }
        end = at + i + w.len();
    }
    if end > at {
        spans.push((at, end));
        bytes -= end - at;
    }
    for t in terms {
        if t.start >= at && t.start < end { continue; }
        let cost = t.end - t.start + GAP.len();
        if cost > bytes { continue; }
        spans.push((t.start, t.end));
        bytes -= cost;
        if bytes <= GAP.len() { break; }
    }
    spans.sort_unstable();
    let mut output = String::new();
    let mut last = 0;
    for (i, j) in spans {
        if last != 0 {
            output.push_str(if text[last..i].chars().all(char::is_whitespace) { " " } else { GAP });
        }
        output.push_str(&text[i..j]);
        last = j;
    }
    output
}

fn passage<'a>(d: &'a Document, kept: &'a str) -> Result<Display<'a>> {
    let (title, frame) = crate::columns::encode(kept, &d.title, &d.url)?;
    let tier = if kept == d.text { "full" } else { "passage" };
    Ok((tier, kept, title, frame))
}

type Selection<'a> = (u8, Display<'a>, Option<String>);

pub(super) fn select<'a>(
    db: &Connection, d: &'a Document, policy: Policy, fixed: usize, prior: u8, old_size: u64,
) -> Result<Selection<'a>> {
    let (managed, premium, total) = db.prepare_cached(
        "SELECT sparse+premium,premium_bytes,n_full+n_passage+n_compact
         FROM density_counts JOIN live_counts USING(id) WHERE id=1"
    )?.query_row([], |r| Ok((r.get::<_,i64>(0)?, r.get::<_,i64>(1)?, r.get::<_,i64>(2)?)))?;
    let (managed,premium,total) = (u64::try_from(managed)?,u64::try_from(premium)?,u64::try_from(total)?);
    let target = u64::from(policy.target);
    // At startup schema pages dominate bytes/document. Wait for samples.
    let scale = if total < 512 { 1.0 } else {
        ((total * target) as f64 / used(db)?.max(1) as f64).clamp(0.5, 1.0)
    };
    let budget = (managed + u64::from(prior == 0)) * target * u64::from(policy.premium_percent) / 100;
    let credit = if prior == 2 { old_size } else { 0 };
    let available = budget.saturating_sub(premium.saturating_sub(credit));
    let base = (fixed + d.text.len() / 3) as u64;
    if !(policy.impact && impact::complete()) && d.quality >= 0.8 && scale >= 1.0 && base < available {
        let full = passage(d, &d.text)?;
        if base + full.3.len() as u64 <= available {
            return Ok((2, full, None));
        }
    }
    let scaled = (target as f64 * scale) as usize;
    if policy.impact {
        return impact::select(d, scaled);
    }
    let allowance = (scaled * 3 / 10).min(crate::memory::display_budget().unwrap_or(u32::MAX) as usize);
    let window = (allowance * 3).clamp(96, 1536);
    let (span, mut terms) = if policy.balanced && d.text.len() <= window {
        (d.text.as_str(), Vec::new())
    } else {
        scan(&d.text, window)
    };
    let mut chosen = passage(d, span)?;
    // Probe only bounded candidates. Price the actual compressed frame plus
    // any non-derived title instead of charging UTF-8 code points.
    for _ in 0..2 {
        let price = chosen.2.len() + chosen.3.len();
        if price <= allowance { break; }
        // A long title alone may exceed the target. Keep a little original
        // language evidence in that case, instead of shrinking it to zero.
        let limit = (chosen.1.len() * allowance * 9 / (price * 10)).max(64);
        if limit >= chosen.1.len() { break; }
        let Some(shorter) = super::whole_words(chosen.1, limit) else { break; };
        let candidate = passage(d, shorter)?;
        if candidate.2.len() + candidate.3.len() >= price { break; }
        chosen = candidate;
    }
    let body = if policy.balanced {
        let limit = (scaled * 2).clamp(384, 8192);
        if d.text.len() <= limit {
            // The store can send the original body and URL straight to FTS.
            return Ok((1, chosen, None));
        }
        balanced::lexical(&d.text, chosen.1, &terms, limit)
    } else {
        // Discount repeated boilerplate; a small penalty keeps topic words.
        terms.sort_unstable_by_key(|t| (
            std::cmp::Reverse(t.weight * 16 / (16 + t.frequency.ilog2() as usize * 3)),
            t.start
        ));
        lexical(&d.text, chosen.1, &terms, (scaled / 2).clamp(128, 2048))
    };
    Ok((1, chosen, Some(body)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_terms_preserve_source_boundaries_and_late_identifiers() {
        let text = format!("neutrino {} AX-7942 ١٢٣٤", "of ".repeat(500));
        let (span, terms) = scan(&text, 192);
        let body = lexical(&text, span, &terms, 180);
        assert!(text.contains(span) && span.len() <= 192);
        assert!(body.contains("neutrino") && body.contains("AX-7942") && body.contains("١٢٣٤"));
        assert!(body.contains(GAP));
        let text = "温度測定。水素燃料。電子工学。".repeat(100);
        let (span, terms) = scan(&text, 64);
        assert!(!span.is_empty() && span.len() <= 64 && text.contains(span));
        assert!(lexical(&text, span, &terms, 128).len() <= 128);
    }

    #[test]
    fn disconnected_keywords_never_form_a_phrase() -> Result<()> {
        let text = "alpha intervening beta";
        let terms = [
            Term {start: 0, end: 5, ..Default::default()},
            Term {start: 18, end: 22, ..Default::default()},
        ];
        let body = lexical(text, &text[..0], &terms, 100);
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE VIRTUAL TABLE f USING fts5(body, tokenize='unicode61 remove_diacritics 2')")?;
        db.execute("INSERT INTO f VALUES(?)", [body])?;
        assert!(db.prepare("SELECT 1 FROM f WHERE f MATCH 'alpha beta'")?.exists([])?);
        assert!(!db.prepare("SELECT 1 FROM f WHERE f MATCH '\"alpha beta\"'")?.exists([])?);
        Ok(())
    }

    #[test]
    fn balanced_preserves_url_title_frequency_and_strict_evidence() -> Result<()> {
        use crate::query::{search, Search};
        let dir = tempfile::tempdir()?;
        let mut s = super::super::Store::open(dir.path(), None)?;
        let policy = Policy { target: 896, premium_percent: 0, balanced: true, impact: false };
        let d = Document {
            url: "https://example.org/north/river".into(),
            title: "Ocean survey".into(),
            text: "Coastal observations from stations recorded coastal changes along the coastal shelf.".into(),
            timestamp: 42,
            quality: 0.5,
            ..Default::default()
        };
        assert_ne!(super::super::signature(&d, Some(policy)),
            super::super::signature(&d, Some(Policy { balanced: false, ..policy })));
        {
            let tx = s.db.transaction()?;
            let mut batch = crate::columns::Batch::default();
            super::super::write_weighted(&tx, d, 1_000_000, 1.0, &mut batch, Some(policy), false, false)?;
            batch.finish(&tx)?;
            tx.commit()?;
        }
        assert!(s.db.prepare("SELECT 1 FROM docs WHERE quality=0.5 AND discovery=1")?.exists([])?);
        let count: i64 = s.db.query_row(
            "SELECT count(*) FROM occurrences WHERE term='coastal' AND col='body'",
            [], |r| r.get(0))?;
        assert_eq!(count, 3);
        for packed in [false, true] {
            if packed { s.pack()?; }
            for (q, strict, hits) in [
                ("inurl:\"north river\"", false, 1),
                ("intitle:\"ocean survey\"", false, 1),
                ("\"coastal changes\"", true, 1),
                ("coastal -desert", true, 0),
            ] {
                let opts = Search { q: q.into(), lexical: true, evidence_only: strict,
                    ..Default::default() };
                assert_eq!(search(&s.db, &opts)?["candidates"], hits, "{q}");
            }
            s.check()?;
        }
        Ok(())
    }

    #[test]
    fn premium_cost_and_transactional_credit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = super::super::Store::open(dir.path(), None)?;
        let policy = Policy {target: 640, premium_percent: 3, balanced: false, impact: false};
        {
            let tx = s.db.transaction()?;
            let mut batch = crate::columns::Batch::default();
            for i in 0..64 {
                let d = Document {
                    url: format!("https://example.org/{i}"), title: "Trial".into(),
                    text: format!("Research lab result {i}"), quality: 0.92,
                    ..Default::default()
                };
                super::super::write_weighted(&tx, d, 1_000_000, 1.0, &mut batch, Some(policy), false, false)?;
            }
            batch.finish(&tx)?;
            check(&tx)?;
            let premium = tx.query_row("SELECT premium_bytes FROM density_counts", [],
                |r| r.get::<_,i64>(0))?;
            assert!(premium > 0 && premium <= 64*640*3/100);
            tx.rollback()?;
        }
        assert_eq!(s.stats()?["density"]["premium_documents"], 0);
        s.check()
    }
}
