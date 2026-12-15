//! Find one contiguous passage in the retained display text. Matching uses a
//! normalized stream, but every character shown comes from the original text.
use std::cmp::Reverse;

pub(crate) const LEN: usize = 300;
const TERMS: usize = 8;

pub(crate) fn fold(c: char) -> Option<char> {
    if c.is_ascii() {
        return Some(c.to_ascii_lowercase());
    }
    match c {
        // Ignore combining accents, Arabic vocalization and tatweel for
        // matching. Dotted capital I lowers to i plus a combining dot.
        '\u{0300}'..='\u{036f}' | '\u{0640}' | '\u{064b}'..='\u{065f}' | '\u{0670}' => None,
        'ς' => Some('σ'),
        _ => c.to_lowercase().next(),
    }
}

struct Anchor {
    // KMP failure links bound work even on overlapping, repetitive input.
    pattern: Vec<(char, usize)>,
    matched: usize,
    phrase: bool,
    // Latest start by match type: whole word, prefix, interior substring.
    starts: [Option<usize>; 3],
}

impl Anchor {
    fn new(term: &str) -> Option<Self> {
        let mut pattern: Vec<(char, usize)> = Vec::with_capacity(term.len().min(LEN));
        let mut phrase = false;
        for c in term.trim().chars().filter_map(fold) {
            if pattern.len() == LEN {
                return None;
            }
            phrase |= c.is_whitespace();
            let mut k = pattern.last().map_or(0, |&(_, n)| n);
            while k > 0 && pattern[k].0 != c {
                k = pattern[k - 1].1;
            }
            if !pattern.is_empty() && pattern[k].0 == c {
                k += 1;
            }
            pattern.push((c, k));
        }
        if pattern.is_empty() {
            return None;
        }
        Some(Self { pattern, matched: 0, phrase, starts: [None; 3] })
    }

    fn advance(&mut self, c: char) -> bool {
        while self.matched > 0 && self.pattern[self.matched].0 != c {
            self.matched = self.pattern[self.matched - 1].1;
        }
        if self.pattern[self.matched].0 == c {
            self.matched += 1;
        }
        if self.matched < self.pattern.len() {
            return false;
        }
        self.matched = self.pattern[self.matched - 1].1;
        true
    }
}

fn best_span(text: &str, terms: &[String]) -> (usize, usize) {
    let mut anchors = Vec::<Anchor>::with_capacity(terms.len().min(TERMS));
    // A bit for each pattern that could start here. Ignore hash collisions
    // cheaply in advance() and always continue already active prefixes.
    let mut initial = [0u8; 256];
    for a in terms.iter().filter_map(|s| Anchor::new(s)) {
        if anchors.iter().any(|b| b.pattern == a.pattern) {
            continue;
        }
        initial[a.pattern[0].0 as usize & 255] |= 1 << anchors.len();
        anchors.push(a);
        if anchors.len() == TERMS {
            break;
        }
    }
    if anchors.is_empty() {
        return (0, 0);
    }

    let mut best = (0, 0);
    let mut score = (0, 0, Reverse(usize::MAX));
    let mut active = 0u8;
    // Map each normalized position to its original scalar index and boundary.
    let mut history = [(0, false); LEN];
    let mut position = 0usize;
    let mut boundary = true;
    let mut chars = text.chars().enumerate().peekable();
    while let Some((index, raw)) = chars.next() {
        let Some(c) = fold(raw) else { continue };
        history[position % LEN] = (index, boundary);
        position += 1;
        boundary = !c.is_alphanumeric();
        let end = index + 1;
        let mut mask = active | initial[c as usize & 255];
        active = 0;
        let mut found = false;
        while mask != 0 {
            let i = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let a = &mut anchors[i];
            if a.advance(c) {
                let (start, left) = history[(position - a.pattern.len()) % LEN];
                let right = chars.peek().is_none_or(|&(_, next)| !next.is_alphanumeric());
                let kind = if !left { 2 } else if right { 0 } else { 1 };
                if end - start <= LEN {
                    a.starts[kind] = Some(start);
                    found = true;
                }
            }
            if a.matched > 0 {
                active |= 1 << i;
            }
        }
        if !found {
            continue;
        }

        // For this right endpoint, use each distinct anchor's strongest
        // match once. Its latest occurrence gives the tightest such span.
        let mut start = end;
        let mut weight = 0;
        let mut covered = 0;
        for a in &anchors {
            for (hit, points) in a.starts.iter().zip([4, 2, 1]) {
                if let Some(p) = hit.filter(|&p| end - p <= LEN) {
                    start = start.min(p);
                    weight += if a.phrase { 2 * points } else { points };
                    covered += 1;
                    break;
                }
            }
        }
        let key = (weight, covered, Reverse(end - start));
        if key > score {
            score = key;
            best = (start, end);
            if anchors.len() == 1 && anchors[0].starts[0].is_some() {
                break;
            }
        }
    }
    best
}

pub(crate) fn excerpt(text: &str, terms: &[String]) -> String {
    render(text, excerpt_range(text, terms))
}

pub(crate) fn render(text: &str, range: std::ops::Range<usize>) -> String {
    let mut out = String::with_capacity(range.len() + 6);
    if !text[..range.start].trim().is_empty() { out.push('…'); }
    out.push_str(&text[range.clone()]);
    if !text[range.end..].trim().is_empty() { out.push('…'); }
    out
}

/// Return UTF-8 byte offsets in the retained source. Decorations such as
/// leading and trailing ellipses are never part of a cited text span.
pub(crate) fn excerpt_range(raw: &str, terms: &[String]) -> std::ops::Range<usize> {
    let offset = raw.len() - raw.trim_start().len();
    let text = raw.trim();
    if text.len() <= LEN || text.chars().nth(LEN).is_none() {
        return offset..offset + text.len();
    }
    let (first, last) = best_span(text, terms);
    // Spend a third of the spare context before the evidence. Near the end
    // of the document slide back to use the remaining space.
    let start = first.saturating_sub((LEN - (last - first)) / 3);
    let mut chars = text.char_indices().skip(start);
    let mut left = chars.next().unwrap().0;
    let right = if let Some((byte, _)) = chars.nth(LEN - 1) {
        byte
    } else {
        left = text.char_indices().rev().nth(LEN - 1).unwrap().0;
        text.len()
    };
    let raw_span = &text[left..right];
    let start = offset + left + raw_span.len() - raw_span.trim_start().len();
    start..start+raw_span.trim().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snippet(text: &str, terms: &[&str]) -> String {
        let anchors: Vec<_> = terms.iter().map(|s| s.to_string()).collect();
        let out = excerpt(text, &anchors);
        assert!(out.chars().count() <= LEN + 2);
        assert!(text.contains(out.trim_matches('…')));
        out
    }

    #[test]
    fn distinct_evidence_beats_repeated_matches_and_wide_windows() {
        let gap = " unrelated ".repeat(45);
        let text = format!("{} {gap} solar {} storage {gap} Solar storage works {gap}",
                           "storage ".repeat(100), "detail ".repeat(25));
        let terms = ["storage", "solar", "storage", "STORAGE"];
        let out = snippet(&text, &terms);
        assert!(out.contains("Solar storage works"));
        assert!(out.starts_with('…') && out.ends_with('…'));
        assert_eq!(out, snippet(&text, &["solar", "storage"]));
    }

    #[test]
    fn prefer_whole_words_and_keep_phrases_together() {
        let text = format!("cartography {} car {} electric vehicle", "a".repeat(500), "b".repeat(500));
        assert!(snippet(&text, &["car"]).contains(" car "));
        assert!(snippet(&text, &["car", "electric vehicle"]).ends_with("electric vehicle"));
        assert!(snippet(&text, &["cartog"]).starts_with("cartography"));
    }

    #[test]
    fn multibyte_offsets_survive_diacritics_and_length_changing_folds() {
        let text = format!("{} İSTANBUL الطَّـاقة الشمسية {}", "İ".repeat(512), "🌿".repeat(1024));
        let out = snippet(&text, &["istanbul", "الطاقة الشمسية"]);
        assert!(out.contains("İSTANBUL الطَّـاقة الشمسية"));
        assert!(snippet(&text, &["الطاقة"]).contains("الطَّـاقة"));
    }

    #[test]
    fn missing_or_oversized_anchors_do_not_create_evidence() {
        assert_eq!(snippet("  short abstract  ", &["absent"]), "short abstract");
        let text = "x".repeat(4096);
        let lead = format!("{}…", "x".repeat(LEN));
        assert_eq!(snippet(&text, &[]), lead);
        assert_eq!(snippet(&text, &["", "absent", &"x".repeat(301)]), lead);
        assert_eq!(snippet(&text, &[&"x".repeat(LEN)]), lead);
    }

    #[test]
    fn overlapping_prefixes_and_distant_tail_matches() {
        let text = format!("{} {}ab", "a".repeat(16_384), "a".repeat(512));
        assert!(snippet(&text, &["aaaaaaaaaab"]).ends_with("ab"));
        let exact = "界".repeat(LEN);
        let text = format!("start {exact} end");
        assert_eq!(snippet(&text, &[&exact]), format!("…{exact}…"));
    }
}
