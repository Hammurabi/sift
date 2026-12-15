//! Independent lexical and display retention for automatic-tier rows.
use super::{passage, word_hash, words, Document, Selection, GAP};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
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

// Per-posting utility, calibrated on a corpus rather than individual queries.
// The corresponding offline trainer is tools/impact13.py.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Utility {
    version: u8,
    gains: Vec<u16>,
    mean_bytes: usize,
    price: u64,
}

fn utility(bytes: &[u8]) -> Result<Utility> {
    ensure!(bytes.len() <= 4096, "impact utility exceeds 4 KiB");
    let m: Utility = serde_json::from_slice(bytes)?;
    ensure!(m.version == 1 && m.gains.len() == 96
            && m.gains.iter().all(|v| (16..=256).contains(v))
            && (48..=4096).contains(&m.mean_bytes) && m.price <= 1u64 << 40,
            "invalid impact utility model");
    Ok(m)
}

#[derive(Default)]
struct Settings {
    postings: Option<usize>,
    terms: BTreeMap<String, u8>,
    exact_keys: bool,
    model: Option<Utility>,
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
    // Leave signatures from the original selector untouched.
    if settings.exact_keys { h.update(b"impact-full-keys-v1"); }
    if let Some(m) = settings.model.as_ref() {
        h.update(b"impact-utility-v1");
        h.update(&(m.mean_bytes as u32).to_le_bytes());
        h.update(&m.price.to_le_bytes());
        for g in &m.gains { h.update(&g.to_le_bytes()); }
    }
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
    if let Some(raw) = std::env::var_os("SIFT_IMPACT_EXACT") {
        ensure!(raw == "0" || raw == "1", "SIFT_IMPACT_EXACT must be 0 or 1");
        settings.exact_keys = raw == "1";
    }
    if let Some(path) = std::env::var_os("SIFT_IMPACT_UTILITY") {
        let file = std::fs::File::open(path).context("opening SIFT_IMPACT_UTILITY")?;
        ensure!(file.metadata()?.is_file(), "expected an impact utility file");
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        settings.model = Some(utility(&bytes)?);
        settings.exact_keys = true;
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
        "teacher_terms": s.terms.len(), "exact_keys": s.exact_keys,
        "utility_mean_bytes": s.model.as_ref().map(|m| m.mean_bytes),
        "utility_price": s.model.as_ref().map(|m| m.price)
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
    let mut keys = HashSet::new();
    let mut score = if !d.title.is_empty() && text.starts_with(&d.title) { 96 } else { 0 };
    for (at, raw) in words(sample) {
        let end = at + raw.len();
        if end > SAMPLE { break; }
        if raw.len() > limit { continue; }
        if end - start > limit {
            start = at;
            score = 0;
            seen.fill(0);
            keys.clear();
        }
        let term = key(raw);
        if term.is_empty() { continue; }
        let bin = word_hash(term) as usize % 256;
        let mask = 1u64 << (bin%64);
        let fresh = if settings.exact_keys { keys.insert(term.to_lowercase()) }
                    else { seen[bin/64] & mask == 0 };
        if fresh {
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

// 4 term shapes × 4 log frequency buckets × 3 first locations × 2 title states.
fn category(term: &str, count: u32, at: usize, n: usize, title: bool) -> usize {
    let shape = if term.chars().any(char::is_numeric) {
        if term.chars().any(char::is_alphabetic) { 3 } else { 2 }
    } else { usize::from(term.chars().count() >= 7) };
    let freq = count.ilog2().min(3) as usize;
    let place = if at < 128 { 0 } else if at < n / 2 { 1 } else { 2 };
    shape + 4*(freq + 4*(place + 3*usize::from(title)))
}

/// Full spellings are compared on every lookup. Insertion ordinal, not map
/// iteration order, breaks ties. Scratch memory scales with the distinct words
/// of one bounded page. The prefix shares the same TF ledger as later hits.
fn exact_lexical(d: &Document, s: &Settings, base: usize) -> Option<String> {
    if base == 0 { return None; }
    let text = &d.text;
    let mut ids = HashMap::<String,usize>::new();
    let mut table = Vec::<(Entry<'_>, usize, u32)>::new();
    let mut estimated = 0usize;
    let (mut prefix_end, mut prefix_cost, mut tokens) = (0, 0, 0u32);
    for (at, raw) in words(text) {
        let term = key(raw);
        if term.is_empty() { continue; }
        tokens += 1;
        if raw.len() > 128 {
            estimated += raw.len();
            continue;
        }
        let i = *ids.entry(term.to_lowercase()).or_insert_with(|| {
            let (gain, charge) = features(term, s);
            let i = table.len();
            table.push((Entry { term, gain, charge, ..Default::default() }, at, 0));
            i
        });
        let (t, _, in_prefix) = &mut table[i];
        estimated += t.charge - usize::from(t.count > 0);
        t.count += 1;
        if estimated <= base / 3 {
            prefix_end = at + raw.len();
            prefix_cost = estimated;
            *in_prefix += 1;
        }
    }
    if estimated <= base { return None; }
    let title: HashSet<_> = if s.model.is_some() {
        words(&d.title).map(|(_, raw)| key(raw).to_lowercase()).collect()
    } else { HashSet::new() };
    let mut heap = BinaryHeap::with_capacity(table.len());
    for (i, (t, at, in_prefix)) in table.iter_mut().enumerate() {
        if t.count <= *in_prefix { continue; }
        t.take = *in_prefix;
        t.gain *= (tokens/t.count).ilog2()+1;
        if let Some(model) = &s.model {
            let bin = category(t.term, t.count, *at, text.len(), title.contains(&t.term.to_lowercase()));
            t.gain = ((t.gain * u32::from(model.gains[bin]) + 32) / 64).max(1);
        }
        heap.push(offer(t, i));
    }
    // The global threshold is fit on the training set's aggregate offer curve.
    // Existing live-byte feedback can raise the price as the store fills.
    // An explicitly supplied posting budget always overrides redistribution.
    let (ceiling, price) = match (&s.model, s.postings) {
        (Some(m), None) => (2 * base, m.price * m.mean_bytes as u64 / base as u64),
        _ => (base, 0),
    };
    let mut spent = prefix_cost;
    while let Some((score, Reverse(i))) = heap.pop() {
        if spent >= base / 2 && score < price { break; }
        let (t, _, in_prefix) = &mut table[i];
        let cost = t.charge - usize::from(t.take > 0);
        if cost > ceiling - spent { continue; }
        spent += cost;
        t.take += 1;
        if t.take < t.count && t.take < *in_prefix + 16 { heap.push(offer(t, i)); }
        if ceiling - spent < 2 { break; }
    }
    if spent == estimated { return None; }
    for (t, _, in_prefix) in &mut table { t.take = t.take.saturating_sub(*in_prefix); }
    let mut body = String::from(&text[..prefix_end]);
    let mut last = prefix_end;
    for (at, raw) in words(text) {
        if at < prefix_end || raw.len() > 128 { continue; }
        let Some(&i) = ids.get(&key(raw).to_lowercase()) else { continue };
        let t = &mut table[i].0;
        if t.take == 0 { continue; }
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
    let body = if settings.exact_keys { exact_lexical(d, settings, budget) }
               else { lexical(&d.text, settings, budget) };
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

    #[test]
    fn full_keys_keep_both_collision_partners_and_retain_source_order() {
        let mut bins = BTreeMap::new();
        let (a,b) = (1000..=2024).find_map(|i| {
            let term = format!("axis{i}");
            bins.insert(word_hash(&term) as usize % SLOTS, term.clone()).map(|x| (x,term))
        }).unwrap();
        let d = Document { text:format!("lead {} {a} {} {b}", "of ".repeat(100), "on ".repeat(100)),
                           ..Default::default() };
        let s = Settings { exact_keys:true, ..Default::default() };
        let kept = exact_lexical(&d, &s, 48).unwrap();
        assert!(kept.find(&a).unwrap() < kept.find(&b).unwrap());
        assert!(kept.contains(GAP));
        assert_eq!(exact_lexical(&d, &s, 48).as_deref(), Some(kept.as_str()));
        assert!(exact_lexical(&d, &s, 0).is_none());
        assert_ne!(digest(&s),digest(&Settings::default()));
    }

    #[test]
    fn calibrated_prices_trade_bytes_while_fixed_limits_stay_fixed() -> Result<()> {
        let d = Document { text:(0..200).map(|i| format!("name{i} ")).collect(),
                           ..Default::default() };
        let mut data = json!({"version":1,"gains":vec![64;96],"mean_bytes":60,"price":0});
        let mut s = Settings { exact_keys:true, model:Some(utility(&serde_json::to_vec(&data)?)?),
                               ..Default::default() };
        let cheap = exact_lexical(&d,&s,60).unwrap();
        let initial = digest(&s);
        s.model.as_mut().unwrap().price = 1u64 << 40;
        assert_ne!(digest(&s),initial);
        let costly = exact_lexical(&d,&s,60).unwrap();
        s.postings = Some(60);
        let fixed = exact_lexical(&d,&s,60).unwrap();
        assert!(costly.len() < fixed.len() && fixed.len() < cheap.len());
        data["gains"][1] = json!(257);
        assert!(utility(&serde_json::to_vec(&data)?).is_err());
        assert!(utility(&vec![0;4097]).is_err());
        assert_eq!(category("abc123",10,600,1000,true),95);
        Ok(())
    }
}
