//! Pre-fold an immutable passage once. ASCII positions need no index. At
//! each non-ASCII scalar record where the next run of ASCII resumes in
//! all three coordinate spaces used by passage::excerpt_range.
use crate::passage::{self, LEN};
use std::borrow::Cow;
use std::ops::Range;

const MAX: usize = 16_384;
const NONE: usize = usize::MAX;

struct Mark {
    folded: u16,
    raw: u16,
    scalar: u16,
}

/// Keep with the immutable source string that owns the display bytes.
/// No anchor, passage choice or query data survives a call to range.
pub(super) struct Lead {
    source: usize,
    len: usize,
    trim: Range<usize>,
    chars: usize,
    folded: String,
    marks: Vec<Mark>,
}

impl Lead {
    pub(super) fn new(raw: &str) -> Self {
        let offset = raw.len() - raw.trim_start().len();
        let text = raw.trim();
        let mut lead = Self {
            source: raw.as_ptr() as usize,
            len: raw.len(),
            trim: offset..offset + text.len(),
            chars: 0,
            folded: String::new(),
            marks: Vec::new(),
        };
        if raw.len() > MAX || text.len() <= LEN { return lead; }
        if text.is_ascii() {
            lead.chars = text.len();
            lead.folded = text.to_ascii_lowercase();
            return lead;
        }
        lead.folded.reserve_exact(text.len());
        for (byte, ch) in text.char_indices() {
            lead.chars += 1;
            if let Some(c) = passage::fold(ch) { lead.folded.push(c); }
            if !ch.is_ascii() {
                // At most MAX/2 non-ASCII characters, each producing
                // at most four bytes. All three counters fit in u16.
                lead.marks.push(Mark {
                    folded: lead.folded.len() as u16,
                    raw: (byte + ch.len_utf8()) as u16,
                    scalar: lead.chars as u16,
                });
            }
        }
        lead.marks.shrink_to_fit();
        lead
    }

    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.folded.capacity()
            + self.marks.capacity() * std::mem::size_of::<Mark>()
    }

    // Only called at the first byte of a retained folded scalar. A
    // dropped accent can share this offset, so take the last correction.
    #[inline]
    fn index(&self, byte: usize) -> usize {
        let n = self.marks.partition_point(|m| m.folded as usize <= byte);
        if n == 0 { return byte; }
        let m = &self.marks[n-1];
        m.scalar as usize + byte - m.folded as usize
    }

    #[inline]
    fn byte(&self, index: usize) -> usize {
        let n = self.marks.partition_point(|m| m.scalar as usize <= index);
        if n == 0 { return index; }
        let m = &self.marks[n-1];
        m.raw as usize + index - m.scalar as usize
    }

    pub(super) fn range(&self, raw: &str, anchors: &[String]) -> Range<usize> {
        if raw.len() != self.len || raw.as_ptr() as usize != self.source
            || raw.len() > MAX || anchors.len() > 2 {
            return passage::excerpt_range(raw, anchors);
        }
        if self.chars <= LEN { return self.trim.clone(); }
        let text = &raw[self.trim.clone()];
        let mut patterns = [Pattern::default(), Pattern::default()];
        let mut n = 0;
        for anchor in anchors {
            let term = anchor.trim();
            let key = if term.is_ascii() {
                if term.len() > LEN { continue; }
                if term.as_bytes().iter().any(u8::is_ascii_uppercase) {
                    Cow::Owned(term.to_ascii_lowercase())
                } else { Cow::Borrowed(term) }
            } else {
                let key: String = term.chars().filter_map(passage::fold).take(LEN+1).collect();
                if key.chars().count() > LEN { continue; }
                Cow::Owned(key)
            };
            if key.is_empty() || n != 0 && key == patterns[0].key { continue; }
            let p = &mut patterns[n];
            p.weight = if key.chars().any(char::is_whitespace) { 2 } else { 1 };
            p.step = key.chars().next().unwrap().len_utf8();
            p.key = key;
            p.find(&self.folded, 0);
            n += 1;
        }
        let patterns = &mut patterns[..n];
        let mut best = (0,0);
        let mut score = (0,0,std::cmp::Reverse(usize::MAX));
        let mut events = 0;
        loop {
            let Some(end) = patterns.iter().map(|p| p.end).min().filter(|&v| v != NONE)
                else { break; };
            // Avoid restarting substring searches on dense repetitive
            // input. The original KMP has a linear adversarial bound.
            events += 1;
            if events > 64 { return passage::excerpt_range(raw, anchors); }
            let last = self.folded[..end].chars().next_back().unwrap().len_utf8();
            let right = self.index(end-last) + 1;
            // Deliberately use the next *raw* character on the right
            // and the previous *folded* one on the left, as in passage.
            let boundary = text[self.byte(right)..].chars().next().is_none_or(|c| !c.is_alphanumeric());
            let mut found = false;
            for p in patterns.iter_mut() {
                if p.end != end { continue; }
                let at = end - p.key.len();
                let start = self.index(at);
                if right - start <= LEN {
                    let interior = self.folded[..at].chars().next_back().is_some_and(char::is_alphanumeric);
                    let kind = if interior { 2 } else if boundary { 0 } else { 1 };
                    p.starts[kind] = Some(start);
                    found = true;
                }
                // A single whole-word hit wins immediately. Do not scan
                // the rest of a long passage for an unused successor.
                if n != 1 || p.starts[0].is_none() {
                    p.find(&self.folded, at + p.step);
                }
            }
            if !found { continue; }
            let (mut left, mut weight, mut covered) = (right,0,0);
            for p in patterns.iter() {
                for (start, value) in p.starts.iter().zip([4,2,1]) {
                    if let Some(start) = start.filter(|&s| right - s <= LEN) {
                        left = left.min(start);
                        weight += value * p.weight;
                        covered += 1;
                        break;
                    }
                }
            }
            let candidate = (weight, covered, std::cmp::Reverse(right-left));
            if candidate > score {
                score = candidate;
                best = (left,right);
                if n == 1 && patterns[0].starts[0].is_some() { break; }
            }
        }
        let before = (LEN - (best.1 - best.0)) / 3;
        let start = best.0.saturating_sub(before).min(self.chars-LEN);
        let left = self.byte(start);
        let span = &text[left..self.byte(start+LEN)];
        let offset = self.trim.start + left + span.len() - span.trim_start().len();
        offset..offset + span.trim().len()
    }
}

#[derive(Default)]
struct Pattern<'a> {
    key: Cow<'a,str>,
    end: usize,
    step: usize,
    weight: usize,
    starts: [Option<usize>;3],
}

impl Pattern<'_> {
    fn find(&mut self, text: &str, from: usize) {
        self.end = text[from..].find(self.key.as_ref()).map_or(NONE, |i| from+i+self.key.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &str, anchors: &[&str]) {
        let lead = Lead::new(text);
        let keys = anchors.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(lead.range(text, &keys), passage::excerpt_range(text, &keys), "{keys:?}");
        assert!(lead.bytes() <= 100_000);
    }

    #[test]
    fn exact_original_boundaries_and_fallbacks() {
        let text = format!("   {} café İSTANBUL العربية الطَّـاقة σς {} A\u{301}Bêc {}", " ".repeat(9),
                           "abcde ".repeat(100), "🌱".repeat(301));
        for terms in [&["istanbul", "الطاقة"][..], &["ΣΣ","abc"], &["abêc"], &["🌱"], &["ا", "é"],
                      &["abc", "ABC"], &["\u{301}", " "], &["absent"], &["abc","abcde","café"], &[]] {
            check(&text, terms);
        }
        for n in [0,1,299,300,301,1536,16384,16385] {
            check(&"a".repeat(n), &["aaaaa","aaa"]);
            check(&"界".repeat(n), &["界界"]);
        }
        check(&format!("{} {}", "x ".repeat(340), "q".repeat(301)), &[&"q".repeat(301)]);
    }

    #[test]
    fn overlapping_literals_match_reference_scalar_windows() {
        let mut seed = 23u32;
        let mut draw = |n:usize| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed as usize >> 8) % n
        };
        let vocab = [" ", "beta ", "car", "cartography", "ab", "abc", "b", "é", "Σ", "ς",
                     "İ", "😀", "\u{301}", "A", "ا", "ـ", "中", "　", "z"];
        for i in 0..400 {
            let n = if i%2 == 0 { 7 } else { vocab.len() };
            let mut text = String::new();
            for _ in 0..600 { text.push_str(vocab[draw(n)]); }
            let a = format!("{}{}", vocab[draw(n)], vocab[draw(n)]);
            let b = vocab[draw(n)];
            check(&text, &[&a,b]);
            check(&text, &[&a]);
        }
    }
}
