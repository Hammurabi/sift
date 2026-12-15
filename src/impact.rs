//! Independent lexical and display retention for automatic-tier rows.
use super::{passage, word_hash, words, Document, Selection, GAP};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::io::Read;
use std::sync::OnceLock;

const MAX_MODEL: usize = 256 * 1024;
const SLOTS: usize = 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Teacher {
    version: u32,
    terms: BTreeMap<String, u8>,
}

#[derive(Default)]
struct Settings {
    postings: Option<usize>,
    terms: BTreeMap<String, u8>,
    digest: [u8; 32],
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

fn decode(bytes: &[u8]) -> Result<BTreeMap<String, u8>> {
    ensure!(bytes.len() <= MAX_MODEL, "impact model exceeds 256 KiB");
    let teacher: Teacher = serde_json::from_slice(bytes)?;
    ensure!(teacher.version == 1 && (1..=4096).contains(&teacher.terms.len()),
            "invalid impact version or vocabulary");
    for (key, &weight) in &teacher.terms {
        ensure!((1..=80).contains(&key.len()) && key.chars().all(char::is_alphanumeric)
                && key.to_lowercase() == *key && weight > 0, "invalid impact term or weight");
    }
    Ok(teacher.terms)
}

fn digest(settings: &Settings) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"impact-budget-v1");
    h.update(&settings.postings.map_or(u32::MAX, |n| n as u32).to_le_bytes());
    for (k, v) in &settings.terms {
        h.update(&[k.len() as u8, *v]);
        h.update(k.as_bytes());
    }
    *h.finalize().as_bytes()
}

pub(super) fn configure() -> Result<()> {
    if SETTINGS.get().is_some() { return Ok(()); }
    let mut settings = Settings::default();
    if let Some(raw) = std::env::var_os("SIFT_IMPACT_POSTINGS_BYTES") {
        let n: usize = raw.to_str().context("invalid impact budget")?.parse()
            .context("invalid SIFT_IMPACT_POSTINGS_BYTES")?;
        ensure!(n == 0 || (32..=1_048_576).contains(&n),
                "SIFT_IMPACT_POSTINGS_BYTES must be 0 or 32..1048576");
        settings.postings = Some(n);
    }
    if let Some(path) = std::env::var_os("SIFT_IMPACT_MODEL") {
        let file = std::fs::File::open(path).context("opening SIFT_IMPACT_MODEL")?;
        ensure!(file.metadata()?.is_file(), "expected an impact model file");
        let mut bytes = Vec::new();
        file.take(MAX_MODEL as u64 + 1).read_to_end(&mut bytes)?;
        settings.terms = decode(&bytes)?;
    }
    settings.digest = digest(&settings);
    SETTINGS.get_or_init(|| settings);
    Ok(())
}

pub(super) fn complete() -> bool {
    SETTINGS.get().is_some_and(|s| s.postings == Some(0))
}

pub(super) fn signature(h: &mut blake3::Hasher) {
    // Reimport must replace passages written with a clipped final token.
    h.update(b"impact-v2");
    if let Some(settings) = SETTINGS.get() { h.update(&settings.digest); }
}

pub(super) fn stats() -> Value {
    SETTINGS.get().map_or(Value::Null, |s| json!({
        "postings_bytes": s.postings, "complete_postings": s.postings == Some(0),
        "teacher_terms": s.terms.len()
    }))
}

fn key(raw: &str) -> &str {
    raw.trim_matches(|ch: char| !ch.is_alphanumeric())
}

fn prior(term: &str, settings: &Settings) -> u32 {
    if settings.terms.is_empty() || term.len() > 80 { return 0; }
    // Avoid allocating for the typical lowercase ASCII case.
    let found = if term.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        settings.terms.get(term)
    } else {
        settings.terms.get(&term.to_lowercase())
    };
    u32::from(found.copied().unwrap_or_default())
}

// All display bytes must be a contiguous source slice for citation verification.
// Restrict the display search to the first 32 KiB. A prefix that contains the
// title may eliminate the need to store a separate title string.
fn evidence<'a>(d: &'a Document, settings: &Settings, limit: usize) -> &'a str {
    let text = &d.text;
    if text.len() <= limit { return text; }
    // Peek one UTF-8 scalar beyond the sample. Otherwise a longer token at
    // the boundary can be mistaken for a complete word in a verified quote.
    const SAMPLE: usize = 32_768;
    let sample = super::super::prefix(text, SAMPLE + 4);
    let mut best = (0u32, 0usize, 0usize);
    let mut start = 0;
    let mut seen = [0u64; 4];
    let mut score = if !d.title.is_empty() && text.starts_with(&d.title) { 96 } else { 0 };
    for (at, raw) in words(sample) {
        let end = at + raw.len();
        if end > SAMPLE { break; }
        if raw.len() > limit { continue; }
        if end - start > limit {
            start = at;
            score = 0;
            seen.fill(0);
        }
        let term = key(raw);
        if term.is_empty() { continue; }
        let bin = word_hash(term) as usize % 256;
        let mask = 1u64 << (bin%64);
        if seen[bin/64] & mask == 0 {
            seen[bin/64] |= mask;
            score += term.chars().take(9).count() as u32 + prior(term, settings);
        }
        if score >= best.0 { best = (score, start, end); }
    }
    // An empty excerpt is safer than turning part of an overlong token
    // into apparent evidence. Its title and postings remain searchable.
    if best.2 == 0 { super::super::whole_words(text, limit).unwrap_or_default() }
    else { &sample[best.1..best.2] }
}

#[derive(Clone, Copy, Default)]
struct Entry<'a> {
    term: &'a str,
    gain: u32,
    charge: usize,
    count: u32,
    take: u32,
}

fn features(term: &str, settings: &Settings) -> (u32, usize) {
    let (mut number, mut letter, mut width, mut subwords) = (false, false, 0, 1);
    for c in term.chars() {
        number |= c.is_numeric();
        letter |= c.is_alphabetic();
        width += 1;
        subwords += usize::from(!c.is_alphanumeric());
    }
    let mut weight = width.min(10) + 1;
    if width <= 32 && number {
        weight += if letter { 54 } else { 12 };
    }
    // A token may produce several postings (AX-42, for example). Estimate
    // a gap, one hit, and extra dictionary bytes for very long spellings.
    let charge = 1 + 2*subwords + term.len()/16;
    (weight + prior(term, settings), charge)
}

// Marginal gain of retaining occurrence j rather than j-1 for
// TF(j)=j/(j+1.2). The positive common factor is irrelevant to order.
fn offer(t: &Entry<'_>, index: usize) -> (u64, Reverse<usize>) {
    let j = u64::from(t.take.min(16)+1);
    let cost = if j == 1 { t.charge } else { t.charge - 1 };
    let novelty = 1 + t.count.min(32).ilog2();
    let value = u64::from(t.gain) * u64::from(novelty) * 65_536;
    (value / ((5*j+6)*(5*j+1)*cost as u64), Reverse(index))
}

/// The lexical pass never consults the display passage. Keep a source prefix
/// for adjacency, then purchase occurrences from anywhere in the body.
/// Price is a proxy for packed bytes. No positions are synthesized or copied
/// out of source order. Every discontinuity has an unqueryable token.
fn lexical(text: &str, settings: &Settings, budget: usize) -> Option<String> {
    if budget == 0 { return None; }
    let mut table = vec![Entry::default(); SLOTS];
    let mut estimated = 0usize;
    let mut lead = 0usize;
    let mut remaining = budget;
    let mut tokens = 0u32;
    for (at, raw) in words(text) {
        let term = key(raw);
        if term.is_empty() { continue; }
        tokens += 1;
        if raw.len() > 128 {
            estimated += raw.len();
            continue;
        }
        let (gain, charge) = features(term, settings);
        estimated += charge - 1;
        if estimated <= budget / 3 {
            lead = at + raw.len();
            remaining = budget - estimated;
            continue;
        }
        let slot = word_hash(term) as usize % SLOTS;
        let t = &mut table[slot];
        if t.term.eq_ignore_ascii_case(term) { t.count += 1; }
        else if gain > t.gain {
            *t = Entry { term, gain, charge, count: 1, take: 0 };
        }
    }
    if estimated <= budget { return None; }
    let mut heap = BinaryHeap::with_capacity(SLOTS);
    for (i, t) in table.iter_mut().enumerate() {
        if t.count == 0 { continue; }
        // Page-local self-information is a fallback when no query model
        // exists. Teacher weights can promote frequent but valuable terms.
        t.gain *= (tokens/t.count).ilog2()+1;
        heap.push(offer(t, i));
    }
    while let Some((_, Reverse(i))) = heap.pop() {
        let t = &mut table[i];
        let cost = t.charge - usize::from(t.take != 0);
        if cost > remaining { continue; }
        remaining -= cost;
        t.take += 1;
        if t.take < t.count.min(16) { heap.push(offer(t, i)); }
        if remaining < 2 { break; }
    }
    let mut body = String::from(&text[..lead]);
    let mut last = lead;
    for (at, raw) in words(text) {
        if at < lead || raw.len() > 128 { continue; }
        let term = key(raw);
        let t = &mut table[word_hash(term) as usize % SLOTS];
        if t.take == 0 || !term.eq_ignore_ascii_case(t.term) { continue; }
        t.take -= 1;
        if last != 0 {
            body.push_str(if text[last..at].chars().all(char::is_whitespace) { " " } else { GAP });
        }
        body.push_str(raw);
        last = at + raw.len();
    }
    Some(body)
}

pub(super) fn select(d: &Document, scaled: usize) -> Result<Selection<'_>> {
    let settings = SETTINGS.get().context("impact writer is not configured")?;
    choose(d, settings, scaled)
}

fn choose<'a>(d: &'a Document, settings: &Settings, scaled: usize) -> Result<Selection<'a>> {
    let budget = settings.postings.unwrap_or_else(|| (scaled * 3 / 8).clamp(48, 4096));
    let body = lexical(&d.text, settings, budget);
    let allowance = crate::memory::display_budget().map_or((scaled / 7).max(64), |n| n as usize);
    let mut span = evidence(d, settings, (allowance * 2).clamp(96, 1536));
    let mut chosen = passage(d, span)?;
    for _ in 0..2 {
        let bytes = chosen.2.len() + chosen.3.len();
        if bytes <= allowance || span.len() <= 64 { break; }
        let max = (span.len()*allowance*9/(bytes*10)).max(64);
        let Some(shorter) = super::super::whole_words(span, max) else { break };
        let next = passage(d, shorter)?;
        if next.2.len()+next.3.len() >= bytes { break; }
        span = shorter;
        chosen = next;
    }
    // Class 0 admits strict exclusions because its body, title and URL postings
    // are complete. Class 1 always requires conservative negative handling.
    Ok((if body.is_some() { 1 } else { 0 }, chosen, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_teacher_rejects_bad_artifacts_and_normalizes_order() -> Result<()> {
        for raw in [r#"{"version":1,"terms":{"x":0}}"#,
                    r#"{"version":2,"terms":{"x":1}}"#,
                    r#"{"version":1,"terms":{"two words":2}}"#,
                    r#"{"version":1,"terms":{"CAPS":2}}"#] {
            assert!(decode(raw.as_bytes()).is_err());
        }
        assert!(decode(&vec![b'a';MAX_MODEL+1]).is_err());
        let mut a = Settings { terms: decode(br#"{"version":1,"terms":{"b":1,"a":2}}"#)?,
                             ..Default::default() };
        let b = Settings { terms: decode(br#"{"version":1,"terms":{"a":2,"b":1}}"#)?,
                             ..Default::default() };
        assert_eq!(digest(&a), digest(&b));
        a.postings = Some(0);
        assert_ne!(digest(&a), digest(&b));
        Ok(())
    }

    #[test]
    fn selectors_never_invent_a_phrase() {
        let settings = Settings::default();
        let text = format!("label {} AX-7942", "of ".repeat(800));
        let sparse = lexical(&text, &settings, 48).unwrap();
        assert!(sparse.starts_with("label") && sparse.ends_with("AX-7942"));
        assert!(sparse.contains(GAP));
        assert!(lexical(&text, &settings, 0).is_none());
        assert!(lexical("short exact phrase", &settings, 48).is_none());
    }
}
