//! Optional confidence-aware hybrid retrieval. All cutoffs depend on the
//! original ranked lists, never on a request's limit or offset.
use super::{fusion::Blend, order_prefix, Candidate, Display, Plan, WINDOW};
use anyhow::{anyhow, ensure, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{io::Read, sync::OnceLock};
use std::collections::{BTreeMap, HashSet};

const LOCAL: usize = 100;
const MAX_DEPTH: usize = 5000;

#[derive(Debug, Serialize)]
pub(super) struct Report {
    #[serde(skip)]
    pub(super) blend: Blend,
    pub(super) ambiguous: bool,
    pub(super) depth: usize,
    lexical_margin: f64,
    semantic_margin: f64,
    agreement_10: f64,
    agreement_100: f64,
    initial_lexical_weight: f64,
    inspected: usize,
    fitted: bool,
    #[serde(skip)]
    samples: Option<BTreeMap<i64, [f64; FEATURES]>>,
}

fn margin(top: f64, bottom: f64, n: usize) -> f64 {
    if n < 2 || top <= 0.0 { return 0.0; }
    ((top - bottom) / top).clamp(0.0, 1.0)
}

pub(super) fn assess(items: &[Candidate], mut blend: Blend, depth: usize) -> Report {
    let (mut lex, mut sem, mut common, mut wider) = (0usize, 0usize, 0usize, 0usize);
    let (mut top_l, mut top_s) = (0.0_f64, 0.0_f64);
    let (mut last_l, mut last_s) = (f64::INFINITY, f64::INFINITY);
    for c in items {
        lex = lex.max(c.lexical_rank);
        sem = sem.max(c.vector_rank);
        if (1..=10).contains(&c.lexical_rank) {
            top_l = top_l.max(c.bm25);
            last_l = last_l.min(c.bm25);
        }
        if (1..=10).contains(&c.vector_rank) {
            top_s = top_s.max(c.similarity);
            last_s = last_s.min(c.similarity);
        }
        if c.lexical_rank > 0 && c.vector_rank > 0 {
            let rank = c.lexical_rank.max(c.vector_rank);
            common += usize::from(rank <= 10);
            wider += usize::from(rank <= 100);
        }
    }
    let lexical_margin = margin(top_l, last_l, lex);
    let semantic_margin = margin(top_s, last_s, sem);
    let agreement_10 = common as f64 / lex.max(sem).clamp(1, 10) as f64;
    let agreement_100 = wider as f64 / lex.max(sem).clamp(1, 100) as f64;
    let initial_lexical_weight = blend.lexical_weight;
    // Calibrate the intent prior only when both channels have evidence.
    // Agreement dampens corrections. A narrow score spread is a weak signal.
    if lex > 0 && sem > 0 {
        let delta = 0.20 * (lexical_margin - semantic_margin) * (1.0 - agreement_10);
        blend.lexical_weight = (blend.lexical_weight + delta).clamp(0.05, 0.95);
    }
    let ambiguous = agreement_10 < 0.5 || lexical_margin.max(semantic_margin) < 0.08;
    Report { blend, ambiguous, depth, lexical_margin, semantic_margin,
             agreement_10, agreement_100, initial_lexical_weight, inspected: 0, fitted: false, samples: None }
}

impl Report {
    pub(super) fn features(&self, id: i64) -> Option<&[f64; FEATURES]> {
        self.samples.as_ref()?.get(&id)
    }

    pub(super) fn expansion(&self, saturated: bool) -> Option<usize> {
        // At most one extra retrieval in the same SQLite snapshot.
        if self.depth != WINDOW || !saturated || !self.ambiguous { return None; }
        Some(if self.agreement_100 < 0.2 { MAX_DEPTH } else { WINDOW * 2 })
    }
}

fn words(text: &str) -> impl Iterator<Item=String> + '_ {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty()).map(str::to_lowercase)
}

// Coverage and nearest span between distinct query words in a displayed
// passage. Truncation can hide matches, so absence never vetoes a candidate.
fn coverage(terms: &BTreeMap<String, u64>, text: &str) -> (f64, f64) {
    let mut matched = 0u64;
    let mut previous = None;
    let mut distance = usize::MAX;
    for (i, word) in words(text).enumerate() {
        let Some(&bit) = terms.get(&word) else { continue; };
        matched |= bit;
        if let Some((j, other)) = previous {
            if other != bit { distance = distance.min(i - j); }
        }
        previous = Some((i, bit));
    }
    let proximity = if distance <= 32 { 1.0 / distance as f64 } else { 0.0 };
    (matched.count_ones() as f64 / terms.len().max(1) as f64, proximity)
}

// Only local, bounded coefficients can modify the residual. Each feature
// is in [0,1] and both fitting and prediction operate on the first 100.
const FEATURES: usize = 14;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Model {
    format: String,
    coefficients: [f64; FEATURES],
}

impl Model {
    fn parse(reader: impl Read) -> Result<Self> {
        let mut bytes = vec![];
        reader.take(4097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "confidence model exceeds 4 KiB");
        let model: Self = serde_json::from_slice(&bytes).context("invalid confidence model")?;
        ensure!(model.format == "sift-confidence-v1" &&
                model.coefficients.iter().all(|w| w.is_finite() && w.abs() <= 1.0),
                "unsupported confidence model or coefficient");
        Ok(model)
    }

    fn residual(&self, features: &[f64; FEATURES]) -> f64 {
        self.coefficients.iter().zip(features).map(|(a,b)| a*b).sum::<f64>().clamp(-0.25, 0.25)
    }
}

fn model() -> Result<Option<&'static Model>> {
    static MODEL: OnceLock<Result<Option<Model>, String>> = OnceLock::new();
    let load = || -> Result<Option<Model>> {
        let Some(path) = std::env::var_os("SIFT_CONFIDENCE_MODEL").filter(|p| !p.is_empty())
            else { return Ok(None); };
        Ok(Some(Model::parse(std::fs::File::open(path).context("open SIFT_CONFIDENCE_MODEL")?)?))
    };
    Ok(MODEL.get_or_init(|| load().map_err(|e| format!("{e:#}")))
        .as_ref().map_err(|e| anyhow!("{e}"))?.as_ref())
}

// Use exactly the same display decoder as result rendering, including
// templates and compressed excerpts. Only preview the fixed leading prefix.
pub(super) fn refine(db: &Connection, plan: &Plan, items: &mut [Candidate],
                     report: &mut Report) -> Result<()> {
    let mut terms = BTreeMap::new();
    for term in plan.terms.iter().flat_map(|s| words(s)) {
        let n = terms.len();
        if n == 64 { break; }
        terms.entry(term).or_insert(1u64 << n);
    }
    if terms.is_empty() { return Ok(()); }
    let fitted = model()?;
    report.fitted = fitted.is_some();
    if std::env::var("SIFT_CONFIDENCE_FEATURES").is_ok_and(|v| v == "1") {
        report.samples = Some(BTreeMap::new());
    }
    let mut display = Display::new(db, &plan.terms, None, false)?;
    let mut seen = HashSet::new();
    order_prefix(items, LOCAL);
    for item in items.iter_mut().take(LOCAL) {
        let Some(hit) = display.hit(item)? else { continue; };
        let (title, _) = coverage(&terms, &hit.title);
        let (url, _) = coverage(&terms, &hit.url);
        let (body, nearby) = coverage(&terms, &hit.snippet);
        let trust = match hit.tier.as_str() {
            "compact" => 0.35,
            "passage" => 0.7,
            _ => 1.0,
        };
        let duplicate = !hit.snippet.trim().is_empty()
            && !seen.insert((hit.title.to_lowercase(), hit.snippet.to_lowercase()));
        let mut bonus = 0.07 * title + 0.02 * url + trust * (0.04 * body + 0.03 * nearby);
        if item.lexical_rank > 0 && item.vector_rank > 0 { bonus += 0.02; }
        if duplicate { bonus -= 0.06; }
        let rank = |n: usize| if n == 0 { 0.0 } else { 11.0 / (10.0 + n as f64) };
        let l = rank(item.lexical_rank);
        let v = rank(item.vector_rank);
        let features = [title, url, trust * body, trust * nearby,
            f64::from(u8::from(l > 0.0 && v > 0.0)), f64::from(u8::from(duplicate)),
            l, v, report.lexical_margin * l, report.semantic_margin * v, report.agreement_10 * l,
            trust, item.quality.clamp(0.0, 1.0), item.pagerank.clamp(0.0, 1.0)];
        if let Some(samples) = &mut report.samples { samples.insert(item.id, features); }
        item.score *= (1.0 + bonus) * (1.0 + fitted.map_or(0.0, |m| m.residual(&features)));
        report.inspected += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lexical_confidence_and_expansion_limits() {
        let mut items: Vec<_> = (1..=100).map(|k| Candidate {
            lexical_rank: k, vector_rank: 101-k, bm25: 1.0/k as f64, similarity: 0.9,
            ..Candidate::default()
        }).collect();
        let prior = Blend::default();
        let report = assess(&items, prior, WINDOW);
        assert!(report.blend.lexical_weight > prior.lexical_weight);
        assert_eq!(report.expansion(true), Some(2 * WINDOW));
        assert_eq!(report.expansion(false), None);
        for c in &mut items { c.vector_rank = c.lexical_rank; }
        let clear = assess(&items, prior, WINDOW);
        assert_eq!(clear.blend.lexical_weight, prior.lexical_weight);
        assert_eq!(clear.expansion(true), None);
        for c in &mut items { c.vector_rank += 100; }
        let uncertain = assess(&items, prior, WINDOW);
        assert_eq!(uncertain.expansion(true), Some(MAX_DEPTH));
        assert_eq!(assess(&items, prior, MAX_DEPTH).expansion(true), None);
    }

    #[test]
    fn bounded_teacher_correction() -> Result<()> {
        let input = |weight| serde_json::json!({
            "format":"sift-confidence-v1", "coefficients":vec![weight; FEATURES]
        }).to_string();
        let m = Model::parse(input(0.8).as_bytes())?;
        assert_eq!(m.residual(&[1.0; FEATURES]), 0.25);
        assert!(Model::parse(input(1.1).as_bytes()).is_err());
        assert!(Model::parse(&vec![0; 4097][..]).is_err());
        Ok(())
    }

    #[test]
    fn unicode_query_coverage() {
        let terms = BTreeMap::from([("alpha".to_string(),1), ("الطاقة".to_string(),2)]);
        assert_eq!(coverage(&terms, "Beta α"), (0.0, 0.0));
        assert_eq!(coverage(&terms, "Alpha Alpha"), (0.5, 0.0));
        assert_eq!(coverage(&terms, "ALPHA and الطاقة"), (1.0, 0.5));
    }
}
