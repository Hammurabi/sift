//! Optional, local diversification of an already ranked result window.
//! No learned parameters, corpus-wide statistics or persistent extra index.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use url::Url;

const WINDOW: usize = 30;
const HOST_WEIGHT: f64 = 0.15;
const SEQUENCE_WEIGHT: f64 = 0.22;
const COPY_WEIGHT: f64 = 0.18;
const MIN_OVERLAP: usize = 5;
const RIDGE: f64 = 0.12;
const RANK_DECAY: f64 = 0.18;
const LOOKAHEAD: usize = 6;

// Work on Unicode characters. Split CJK runs into individual characters so
// matching a query does not depend on spaces in the original sentence.
fn words(s: &str) -> Vec<String> {
    let mut output = Vec::new();
    let mut word = String::new();
    for c in s.chars().take(4096).flat_map(char::to_lowercase) {
        match c as u32 {
            // Combining accents, Arabic vocalization and tatweel.
            0x300..=0x36f | 0x640 | 0x64b..=0x65f | 0x670 => continue,
            0x3040..=0x30ff | 0x3400..=0x9fff | 0xac00..=0xd7af | 0x20000..=0x323af => {
                if !word.is_empty() {
                    output.push(std::mem::take(&mut word));
                }
                if c.is_alphanumeric() {
                    output.push(c.to_string());
                }
            }
            _ if c.is_alphanumeric() => word.push(c),
            _ if !word.is_empty() => output.push(std::mem::take(&mut word)),
            _ => {}
        }
    }
    if !word.is_empty() {
        output.push(word);
    }
    output
}

struct Profile {
    terms: BTreeMap<String, f64>,
    matched: usize,
    host: Option<String>,
    spans: BTreeMap<u64, f64>,
    group: Option<usize>,
}

// The title may be generated from the excerpt. Avoid counting it twice
// when estimating syndication. Four consecutive words encode order and
// keep short, generic headlines from forming groups by themselves.
fn spans(words: &[String]) -> BTreeMap<u64, f64> {
    let mut out = BTreeMap::new();
    for span in words[..words.len().min(512)].windows(4) {
        let mut h = DefaultHasher::new();
        span.hash(&mut h);
        out.insert(h.finish(), 1.0);
    }
    out
}

fn assign_groups(docs: &mut [Profile]) {
    // Compare to a fixed representative instead of joining chains of
    // partially overlapping pages. Neither group membership nor the
    // capture time is evidence that any particular site authored the text.
    let mut assigned = 0;
    for i in 0..docs.len() {
        if docs[i].spans.len() < MIN_OVERLAP { continue; }
        for j in 0..i {
            if docs[j].group.is_some_and(|g| docs[..j].iter().any(|d| d.group == Some(g))) {
                continue;
            }
            let a = &docs[i].spans;
            let b = &docs[j].spans;
            let required = MIN_OVERLAP.max((3 * (a.len() + b.len())).div_ceil(8));
            if required > a.len().min(b.len()) { continue; }
            // Dice >= 0.75 and an absolute common-evidence threshold.
            if a.keys().filter(|key| b.contains_key(*key)).take(required).count() < required {
                continue;
            }
            let group = docs[j].group.unwrap_or_else(|| { assigned += 1; assigned });
            docs[j].group = Some(group);
            docs[i].group = Some(group);
            break;
        }
    }
}

fn profiles(query: &BTreeSet<String>, hits: &[(&str, &str, &str)]) -> Vec<Profile> {
    let mut docs = Vec::with_capacity(hits.len());
    let mut df = BTreeMap::<String, usize>::new();
    let mut occurrences = BTreeMap::<u64, usize>::new();
    for &(title, snippet, url) in hits {
        let mut terms = BTreeMap::<String, f64>::new();
        let body = words(snippet);
        let spans = spans(&body);
        for key in spans.keys() { *occurrences.entry(*key).or_default() += 1; }
        for (tokens, weight) in [(words(title), 2.0), (body, 1.0)] {
            for w in tokens {
                *terms.entry(w).or_default() += weight;
            }
        }
        let before = terms.len();
        terms.retain(|w, _| !query.contains(w));
        let matched = before - terms.len();
        for w in terms.keys() {
            *df.entry(w.clone()).or_default() += 1;
        }
        let host = Url::parse(url).ok().and_then(|u| {
            let name = u.host_str()?.trim_end_matches('.');
            Some(name.strip_prefix("www.").unwrap_or(name).to_ascii_lowercase())
        });
        docs.push(Profile { terms, matched, host, spans, group: None });
    }
    assign_groups(&mut docs);
    for doc in &mut docs {
        let mut sum = 0.0_f64;
        for (w, tf) in &mut doc.terms {
            let idf = 1.0 + ((hits.len() + 1) as f64 / (df[w] + 1) as f64).ln();
            *tf = (1.0 + tf.ln()) * idf;
            sum += *tf * *tf;
        }
        if sum > 0.0 {
            let scale = sum.sqrt().recip();
            for weight in doc.terms.values_mut() {
                *weight *= scale;
            }
        }
        let mut norm = 0.0;
        for (key, weight) in &mut doc.spans {
            *weight = 1.0 + ((hits.len() + 1) as f64 / (occurrences[key] + 1) as f64).ln();
            norm += *weight * *weight;
        }
        if norm > 0.0 {
            let scale = norm.sqrt().recip();
            for weight in doc.spans.values_mut() { *weight *= scale; }
        }
    }
    docs
}

// Off-diagonal of a unit Gram kernel. Allocate squared feature norms
// independently per result and multiply amplitudes, preserving PSD even
// if only one of the two pages has a usable sequence or copy group.
// Missing text/host components have private axes.
fn similarity(a: &Profile, b: &Profile) -> f64 {
    let (small, large) = if a.terms.len() <= b.terms.len() {
        (&a.terms, &b.terms)
    } else {
        (&b.terms, &a.terms)
    };
    let dot: f64 = small.iter()
        .filter_map(|(w, x)| large.get(w).map(|y| x * y))
        .sum();
    let host = if a.host.is_some() && a.host == b.host { 1.0 } else { 0.0 };
    let sequence = |p: &Profile| if p.spans.len() >= MIN_OVERLAP { SEQUENCE_WEIGHT } else { 0.0 };
    let text = |p: &Profile| {
        1.0 - HOST_WEIGHT - sequence(p) - if p.group.is_some() { COPY_WEIGHT } else { 0.0 }
    };
    let ordered: f64 = if sequence(a) > 0.0 && sequence(b) > 0.0 {
        a.spans.iter().filter_map(|(k, x)| b.spans.get(k).map(|y| x * y)).sum()
    } else { 0.0 };
    let copied = if a.group.is_some() && a.group == b.group { COPY_WEIGHT } else { 0.0 };
    ((text(a) * text(b)).sqrt() * dot + SEQUENCE_WEIGHT * ordered
        + HOST_WEIGHT * host + copied) / (1.0 + RIDGE)
}

/// Return a permutation of input indexes. Keep the first hit fixed and only
/// change the first 30. Pass positive query terms without operator syntax.
/// Each greedy step adds log(prior) + log(conditional variance) to the
/// log determinant of diag(sqrt(prior)) * K * diag(sqrt(prior)).
pub fn order(query: &str, hits: &[(&str, &str, &str)]) -> Vec<usize> {
    order_with_groups(query, hits).0
}

/// The second vector follows input order, so callers can annotate hits
/// before permuting or paginating. Group labels are local to this window.
pub fn order_with_groups(query: &str, hits: &[(&str, &str, &str)])
    -> (Vec<usize>, Vec<Option<usize>>) {
    let n = hits.len().min(WINDOW);
    let terms: BTreeSet<_> = words(query).into_iter().collect();
    let mut labels = vec![None; hits.len()];
    if n < 2 || terms.is_empty() {
        return ((0..hits.len()).collect(), labels);
    }
    let docs = profiles(&terms, &hits[..n]);
    for (label, doc) in labels.iter_mut().zip(&docs) { *label = doc.group; }
    let mut chosen = [false; WINDOW];
    let mut factor = [[0.0_f64; WINDOW]; WINDOW];
    let mut variance = [1.0_f64; WINDOW];
    let mut result = Vec::with_capacity(hits.len());
    for step in 0..n {
        let first = (0..n).find(|&i| !chosen[i]).unwrap();
        let mut best = first;
        if step != 0 {
            // Keep an off-topic outlier from winning solely by orthogonality.
            // An empty or query-only excerpt cannot earn a promotion.
            let minimum = terms.len().div_ceil(2).max(docs[first].matched);
            let gain = |i: usize| {
                let coverage = docs[i].matched as f64 / terms.len() as f64;
                -RANK_DECAY * i as f64 + (0.5 + 0.5 * coverage).ln() + variance[i].ln()
            };
            for i in first + 1..n.min(first + LOOKAHEAD + 1) {
                if !chosen[i] && docs[i].matched >= minimum && !docs[i].terms.is_empty()
                    && gain(i) > gain(best)
                {
                    best = i;
                }
            }
        }
        chosen[best] = true;
        result.push(best);
        // Pivoted Cholesky update. Never compute a determinant or inverse.
        let pivot = variance[best].sqrt();
        for i in 0..n {
            if chosen[i] {
                continue;
            }
            let projection: f64 = factor[i][..step].iter().zip(&factor[best][..step])
                .map(|(a, b)| a * b).sum();
            let coefficient = (similarity(&docs[i], &docs[best]) - projection) / pivot;
            factor[i][step] = coefficient;
            variance[i] = (variance[i] - coefficient * coefficient)
                .clamp(RIDGE / (1.0 + RIDGE), 1.0);
        }
    }
    result.extend(n..hits.len());
    (result, labels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syndicated_copies_share_a_label_and_are_diversified() {
        let common = "A solar farm in the desert reopened after two years of repairs today";
        let hits = [
            ("Solar farm", common, "https://a.example"),
            ("Solar news", "A solar farm in the desert reopened after two years of repairs today Tuesday", "https://b.example"),
            ("Solar research", "An independent technical survey examines the long term durability of panels", "https://c.example"),
        ];
        let (ranked, groups) = order_with_groups("solar", &hits);
        assert_eq!(ranked, [0, 2, 1]);
        assert_eq!(groups, [Some(1), Some(1), None]);
        assert_eq!(order_with_groups("solar", &hits[..2]).1, [Some(1), Some(1)]);
    }

    #[test]
    fn labels_require_order_and_substantial_evidence() {
        let hits = [
            ("Solar", "one two three four five six seven eight nine ten", ""),
            ("Solar", "ten nine eight seven six five four three two one", ""),
            ("Solar", "one two three four", ""),
            ("Solar", "one two three four", ""),
        ];
        assert_eq!(order_with_groups("solar", &hits).1, [None; 4]);
    }

    #[test]
    fn a_new_relevant_angle_beats_a_mirror() {
        let hits = [
            ("Solar storage", "Lithium battery costs", "https://a.example/1"),
            ("Solar storage", "Lithium battery costs", "https://mirror.example/2"),
            ("Solar storage", "Pumped hydro reservoirs", "https://b.example/3"),
        ];
        assert_eq!(order("solar storage", &hits), [0, 2, 1]);
    }

    #[test]
    fn later_choices_account_for_all_earlier_pivots() {
        let hits = [
            ("Storage", "Pumped reservoirs", "https://a.example"),
            ("Storage", "Battery costs", "https://b.example"),
            ("Storage", "Battery costs", "https://c.example"),
            ("Storage", "Thermal salts", "https://d.example"),
        ];
        assert_eq!(order("storage", &hits), [0, 1, 3, 2]);
    }

    #[test]
    fn novelty_alone_cannot_promote_weak_hits() {
        let hits = [
            ("Solar storage", "Lithium", "https://a.example"),
            ("Solar storage", "Lithium", "https://www.a.example"),
            ("Solar eclipse", "Astronomy calendar", "https://b.example"),
            ("Weather", "Wind forecast", "https://c.example"),
            ("Solar storage", "", ""),
        ];
        assert_eq!(order("solar storage", &hits), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn unicode_and_invalid_hosts() {
        for (q, first, other) in [
            ("تخزين الطاقة", "تَخزين الطاقة بالبطاريات", "تخزين الطاقة بالمياه"),
            ("太陽光", "太陽光電池", "太陽光発熱"),
        ] {
            let hits = [(first, "", "?"), (first, "", "?"), (other, "", "")];
            assert_eq!(order(q, &hits), [0, 2, 1]);
        }
    }

    #[test]
    fn complete_and_repeatable_even_with_singular_inputs() {
        let hit = ("solar power", "battery", "https://example.org");
        assert!(order("solar", &[]).is_empty());
        assert_eq!(order("solar", &[hit]), [0]);
        assert_eq!(order("solar", &[hit, hit]), [0, 1]);
        assert_eq!(order("...", &[hit; 3]), [0, 1, 2]);
        assert_eq!(order("solar", &[("", "", ""); 4]), [0, 1, 2, 3]);
        let mut hits = [hit; 40];
        hits[4] = ("solar power", "inverter", "https://b.example");
        hits[30] = ("solar power", "photovoltaics", "https://c.example");
        let mut sorted = order("solar", &hits);
        assert_eq!(sorted, order("solar", &hits));
        assert_eq!(sorted[0], 0);
        assert_eq!(&sorted[30..], &(30..40).collect::<Vec<_>>()[..]);
        sorted.sort_unstable();
        assert_eq!(sorted, (0..40).collect::<Vec<_>>());
    }
}
