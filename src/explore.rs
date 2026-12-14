//! Optional, local diversification of an already ranked result window.
//! No learned parameters, corpus-wide statistics or persistent extra index.

use std::collections::{BTreeMap, BTreeSet};
use url::Url;

const WINDOW: usize = 30;
const HOST_WEIGHT: f64 = 0.15;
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
}

fn profiles(query: &BTreeSet<String>, hits: &[(&str, &str, &str)]) -> Vec<Profile> {
    let mut docs = Vec::with_capacity(hits.len());
    let mut df = BTreeMap::<String, usize>::new();
    for &(title, snippet, url) in hits {
        let mut terms = BTreeMap::<String, f64>::new();
        for (s, weight) in [(title, 2.0), (snippet, 1.0)] {
            for w in words(s) {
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
        docs.push(Profile { terms, matched, host });
    }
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
    }
    docs
}

// Off-diagonal of K = (0.85 * text_gram + 0.15 * host_gram + ridge * I)
// / (1 + ridge). The diagonal is one. Missing components get independent
// private axes, so two invalid URLs do not imply the same source.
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
    ((1.0 - HOST_WEIGHT) * dot + HOST_WEIGHT * host) / (1.0 + RIDGE)
}

/// Return a permutation of input indexes. Keep the first hit fixed and only
/// change the first 30. Pass positive query terms without operator syntax.
/// Each greedy step adds log(prior) + log(conditional variance) to the
/// log determinant of diag(sqrt(prior)) * K * diag(sqrt(prior)).
pub fn order(query: &str, hits: &[(&str, &str, &str)]) -> Vec<usize> {
    let n = hits.len().min(WINDOW);
    let terms: BTreeSet<_> = words(query).into_iter().collect();
    if n < 3 || terms.is_empty() {
        return (0..hits.len()).collect();
    }
    let docs = profiles(&terms, &hits[..n]);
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
    result
}

#[cfg(test)]
mod tests {
    use super::*;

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
