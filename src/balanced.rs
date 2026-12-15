//! Source-only quality estimates and the balanced lexical budget.
use super::{word_hash, words, Document, Term, GAP, SLOTS};
use std::cmp::Reverse;

fn fresh(bits: &mut [u64; 32], hash: u32) -> usize {
    let slot = hash as usize % 2048;
    let word = &mut bits[slot / 64];
    let mask = 1 << (slot % 64);
    let first = *word & mask == 0;
    *word |= mask;
    usize::from(first)
}

/// Estimate the amount of usable language, without DNS, host priors or
/// per-document model inference. Only source adapters may invoke this.
pub(super) fn estimate_quality(d: &mut Document) {
    if d.quality != 0.5 || !matches!(d.tier.as_str(), "auto" | "") {
        return;
    }
    let sample = super::super::prefix(&d.text, 16_384);
    let (mut unigrams, mut pairs) = ([0u64; 32], [0u64; 32]);
    let (mut unique, mut contexts, mut prose, mut count) = (0, 0, 0, 0);
    let mut previous = 0u32;
    for (_, word) in words(sample).take(256) {
        // Cap the contribution of long identifiers and embedded data.
        let mut letters = 0;
        let mut width = 0;
        for c in word.chars() {
            letters += usize::from(c.is_alphabetic());
            width += 1;
        }
        let hash = word_hash(word);
        unique += fresh(&mut unigrams, hash);
        contexts += fresh(&mut pairs, previous.rotate_left(13) ^ hash);
        previous = hash;
        prose += usize::from(letters * 3 >= width * 2 && width <= 64);
        count += 1;
    }
    let n = f64::from(count.max(1));
    let support = (n / 96.0).min(1.0);
    let diversity = (unique as f64 / (0.55 * n)).min(1.0);
    let variation = contexts as f64 / n;
    let language = prose as f64 / n;
    let stops = sample.chars().filter(|&c| matches!(c, '.' | '?' | '!' | '。' | '؟' | '！'))
        .take(3).count() as f64;
    let titled = d.title.split_whitespace().take(2).count() == 2;
    d.quality = 0.25 + support * (0.24 * diversity + 0.24 * variation
        + 0.14 * language + 0.02 * stops + if titled { 0.02 } else { 0.0 });
}

/// Keep the entire contiguous passage. Fill the remaining space with groups
/// of actual occurrences. Score by a log bucket for the surprisal of the
/// spelling, saturating TF with k=1.2, and price every occurrence plus a
/// worst-case gap. All arithmetic fits u64 under the 2 MiB input bound.
pub(super) fn lexical(text: &str, kept: &str, terms: &[Term], limit: usize) -> String {
    debug_assert!(kept.len() <= limit && limit < text.len());
    let begin = kept.as_ptr() as usize - text.as_ptr() as usize;
    let end = begin + kept.len();
    let mut free = limit.saturating_sub(kept.len());
    let samples = terms.iter().map(|t| t.frequency).sum::<usize>();
    let mut offers = Vec::with_capacity(terms.len());
    for t in terms {
        // A singleton in the passage adds nothing. For larger groups price
        // conservatively even if some occurrences are inside the passage.
        if t.frequency == 1 && (begin..end).contains(&t.start) {
            continue;
        }
        let cost = (t.end - t.start + GAP.len()) * t.frequency;
        if cost > free {
            continue;
        }
        let bits = (samples / t.frequency).ilog2() + 1;
        let tf = t.frequency as u64;
        let gain = 1024 * t.weight as u64 * u64::from(bits) * 5 * tf / (5 * tf + 6);
        offers.push((Reverse(gain / cost as u64), t.start, cost, t));
    }
    offers.sort_unstable_by_key(|&(score, start, ..)| (score, start));
    let mut chosen = [None; SLOTS];
    for (_, _, cost, t) in offers {
        if cost <= free {
            let word = &text[t.start..t.end];
            chosen[word_hash(word) as usize % SLOTS] = Some(word);
            free -= cost;
        }
    }

    // Read the source in order, without allocating a list of positions for
    // frequent words. Check the actual spelling after every hash lookup.
    let mut output = String::with_capacity(limit);
    let mut previous = 0;
    let mut emit = |start: usize, stop: usize| {
        if previous != 0 {
            output.push_str(if text[previous..start].chars().all(char::is_whitespace) {
                " "
            } else {
                GAP
            });
        }
        output.push_str(&text[start..stop]);
        previous = stop;
    };
    let mut pending = !kept.is_empty();
    for (at, word) in words(text) {
        if at >= begin && pending {
            emit(begin, end);
            pending = false;
        }
        if (begin..end).contains(&at) || word.len() > 128 {
            continue;
        }
        let slot = word_hash(word) as usize % SLOTS;
        if chosen[slot].is_some_and(|s| word.eq_ignore_ascii_case(s)) {
            emit(at, at + word.len());
        }
    }
    if pending {
        emit(begin, end);
    }
    debug_assert!(output.len() <= limit);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::density::{scan, select, Policy};

    #[test]
    fn quality_requires_both_support_and_variety() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let s = crate::store::Store::open(dir.path(), None)?;
        let mut d = Document {
            url: "https://example.org/coastal-study".into(),
            text: "A new survey of the northern coast recorded changes in ocean temperatures \
                across dozens of shallow inlets during the spring migration. The research team \
                compared daily observations from local fishing crews with readings collected by \
                instruments anchored near the seabed. Their analysis revealed a narrow band of \
                warmer water moving slowly westward as winds shifted at the beginning of April. \
                Several weeks later the same pattern appeared on satellite maps, providing an \
                independent check on the initial findings. Scientists plan to return next year \
                with additional sensors to determine how seasonal changes influence the movement \
                of fish along this stretch of coastline.".into(),
            ..Document::default()
        };
        let p = Policy { target: 4096, premium_percent: 100, balanced: false, impact: false };
        assert_eq!(select(&s.db, &d, p, 300, 0, 0)?.0, 1);
        estimate_quality(&mut d);
        assert!((0.8..=1.0).contains(&d.quality));
        for balanced in [false, true] {
            assert_eq!(select(&s.db, &d, Policy { balanced, ..p }, 300, 0, 0)?.0, 2);
        }
        for text in ["A short headline".into(), "Buy this product now. ".repeat(500)] {
            d.text = text;
            d.quality = 0.5;
            estimate_quality(&mut d);
            assert!(d.quality < 0.8);
        }
        d.quality = 0.87;
        estimate_quality(&mut d);
        assert_eq!(d.quality, 0.87);
        d.tier = "full".into();
        d.quality = 0.5;
        estimate_quality(&mut d);
        assert_eq!(d.quality, 0.5);
        Ok(())
    }

    #[test]
    fn selected_occurrences_survive_without_splicing_phrases() {
        let source = format!("AX7942 {}ocean survey {}ax7942 {}", "of ".repeat(240),
            "and ".repeat(100), "lunar ".repeat(60));
        let start = source.find("ocean survey").unwrap();
        let passage = &source[start..start + "ocean survey".len()];
        let (_, terms) = scan(&source, 192);
        let body = lexical(&source, passage, &terms, 128);
        assert_eq!(body.to_ascii_lowercase().matches("ax7942").count(), 2);
        assert!(body.contains(passage) && body.len() <= 128);
        assert_eq!(body.matches(GAP).count(), 2);
    }
}
