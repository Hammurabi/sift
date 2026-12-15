//! Sparse witnesses for a sealed range. All intervals are slices of the
//! original UTF-8 bytes. No normalized strings are emitted as quotations.
//! Rank the literal hits of each operand, then compete for space *across*
//! the range so a page with several strong matches can retain several spans.
use crate::{atlas_file::Columns, packed, store::Document, tokenize};
use anyhow::{ensure, Result};
use std::collections::HashMap;

// A charge for each start delta and length, in addition to the spelling.
// This bounds the input to the group compressor, not the final file size.
const BYTES_PER_ROW: usize = 166;
const MAX_SPANS: usize = 96;
const LEAD: usize = 36;

// Use exactly the boundaries in query::evidence. Cutting through a word
// would create fictitious literal matches at the edge of a quotation.
fn word(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(c, '\u{0300}'..='\u{036f}' | '\u{064b}'..='\u{065f}' | '\u{0670}')
}

pub(crate) fn display(text: &str) -> &str {
    if text.len() <= LEAD { return text; }
    let mut cut = LEAD;
    while !text.is_char_boundary(cut) { cut -= 1; }
    text[..cut].trim_end_matches(word)
}

#[derive(Clone, Copy)]
struct Hit {
    row: usize,
    start: usize,
    end: usize,
    merit: f64,
}

struct Axis<'a> {
    rows: &'a [(u32, u32)],
    cursor: usize,
    hits: Vec<Hit>,
    phrase: bool,
    global: Option<(u32, f64)>,
}

impl Axis<'_> {
    // The stream and each posting list both move in increasing page order.
    // Words found in the title or URL alone never acquire a body witness.
    fn observe(&mut self, mut hit: Hit, text: &str, norm: f64, boost: f64) {
        while self.cursor < self.rows.len() && (self.rows[self.cursor].0 as usize) < hit.row {
            self.cursor += 1;
        }
        let Some(&(row, weight)) = self.rows.get(self.cursor) else { return; };
        if row as usize != hit.row { return; }
        let raw = &text[hit.start..hit.end];
        // Unquoted matches admit ASCII case folding. For phrases prefer
        // exact lower-case text even if a capitalized copy occurs earlier.
        let case = if self.phrase && raw.chars().any(char::is_uppercase) { 0.25 } else { 1.0 };
        hit.merit = packed::saturation(weight, norm) * boost * case;
        if let Some(last) = self.hits.last_mut().filter(|h| h.row == hit.row) {
            if hit.merit > last.merit { *last = hit; }
        } else {
            self.hits.push(hit);
        }
    }
}

fn compare(a: &Hit, b: &Hit) -> std::cmp::Ordering {
    b.merit.total_cmp(&a.merit).then(a.row.cmp(&b.row))
        .then(a.start.cmp(&b.start)).then(a.end.cmp(&b.end))
}

// Keep only literal evidence. The score for a query is still calculated
// from the original lengths and exact weighted frequencies in the run.
pub(crate) fn select(
    docs: &[Document], lens: &[u32], columns: &Columns,
    vocabulary: &crate::sieve19::Vocabulary, ids: &[i64],
) -> Result<Vec<Vec<(usize, String)>>> {
    ensure!(docs.len() == ids.len() && docs.len() == lens.len() && docs.len() <= 4096, "invalid witness domain");
    if docs.is_empty() { return Ok(Vec::new()); }
    let mean = vocabulary.mean().unwrap_or_else(||
        lens.iter().map(|&n| n as f64).sum::<f64>() / docs.len() as f64);
    ensure!(mean > 0.0, "invalid witness lengths");
    let mut axes = Vec::new();
    let mut keys = HashMap::new();
    for (name, rows) in columns {
        if rows.is_empty() || name.starts_with(':') || name.len() > 96 { continue; }
        let phrase = name.starts_with('^');
        if !phrase && (!name.chars().all(char::is_alphabetic) || name.len() < 3) { continue; }
        keys.insert(name.as_str(), axes.len());
        axes.push(Axis { rows, cursor: 0, hits: Vec::new(), phrase, global: vocabulary.axis(name) });
    }
    let mut leads = Vec::with_capacity(docs.len());
    let mut phrase = String::new();
    for (id, (doc, &len)) in docs.iter().zip(lens).enumerate() {
        let body = doc.text.as_str();
        leads.push(display(body).len());
        let norm = 1.2 * (0.25 + 0.75 * len as f64 / mean);
        let boost = vocabulary.boost(ids[id]).unwrap_or(1.0 + 0.08 * doc.quality.clamp(0.0, 1.0));
        // Align unicode61 spellings to the independent literal verifier's
        // ranges. Where their token counts differ, use literal folding only.
        // An alignment is a selection hint, never a proof of a match.
        let normalized = if body.is_ascii() { Vec::new() } else { tokenize::stream_words(body)? };
        let mut raw = body.split(|c| !word(c)).filter(|s| !s.is_empty());
        let aligned = !normalized.is_empty() && normalized.len() == raw.clone().count();
        let mut previous = [(0usize, 0usize, String::new()), (0, 0, String::new())];
        for (i, token) in raw.by_ref().enumerate() {
            if token.len() > 96 {
                previous[0].2.clear();
                previous[1].2.clear();
                continue;
            }
            let start = token.as_ptr() as usize - body.as_ptr() as usize;
            let end = start + token.len();
            let key = if aligned { normalized[i].clone() } else { token.to_ascii_lowercase() };
            if let Some(&j) = keys.get(key.as_str()) {
                axes[j].observe(Hit { row:id, start, end, merit:0.0 }, body, norm, boost);
            }
            if !previous[1].2.is_empty() && &body[previous[1].1..start] == " " {
                for first in [1, 0] {
                    if first == 0 && (previous[0].2.is_empty()
                        || &body[previous[0].1..previous[1].0] != " ") { break; }
                    phrase.clear();
                    phrase.push('^');
                    for (_, _, name) in &previous[first..] {
                        phrase.push_str(name);
                        phrase.push(' ');
                    }
                    phrase.push_str(&key);
                    if let Some(&j) = keys.get(phrase.as_str()) {
                        axes[j].observe(Hit { row:id, start:previous[first].0, end, merit:0.0 },
                                        body, norm, boost);
                    }
                }
            }
            previous.swap(0, 1);
            previous[1] = (start, end, key);
        }
    }

    // Estimate the benefit of the next witness by document support,
    // declining reciprocal rank and spelling cost. Discount very short
    // function words and preserve some coverage for low-support scripts.
    let mut candidates = Vec::new();
    for mut axis in axes {
        if axis.hits.is_empty() { continue; }
        let df = axis.global.map(|(_, df)| df)
            .unwrap_or(axis.rows.len() as f64 * 4096.0 / docs.len() as f64);
        let support = (df / 10.0).min(1.0).sqrt() * (1.0 + (df / 10.0).max(1.0).ln() * 0.35);
        // Phrase axes become known only at the end of training. For
        // these, keep the local rank. A global pair winner can be deep
        // in either single-term list, so do not truncate those locally.
        if axis.global.is_none() {
            if axis.hits.len() > 32 {
                axis.hits.select_nth_unstable_by(32, compare);
                axis.hits.truncate(32);
            }
            axis.hits.sort_unstable_by(compare);
        }
        for (local, mut hit) in axis.hits.into_iter().enumerate() {
            if hit.end <= leads[hit.row] { continue; }
            let (rank, pairs) = axis.global.map_or((local, 0), |(code, _)|
                vocabulary.witness(code, ids[hit.row]));
            if rank >= crate::sieve19::DEPTH && pairs == 0 { continue; }
            let text = &docs[hit.row].text[hit.start..hit.end];
            let demand = if axis.phrase {
                let content = text.split(' ').filter(|s| s.len() >= 3).count();
                if content < 2 { support * 0.14 }
                else if text.chars().any(char::is_uppercase) { support * 0.15 }
                else { support.max(0.45) * 1.1 }
            } else if crate::sieve19::rtl(text) {
                support.max(0.85) * 1.9
            } else if !text.is_ascii() {
                support.max(0.46) * 1.35
            } else if text.len() <= 3 {
                support * 0.40
            } else {
                support
            };
            // Keep a plateau through the first result page, then decay
            // with rank. A witness shared by several competitive Boolean
            // intersections has additional value, with diminishing returns.
            let exposure = if axis.global.is_none() {
                1.0 / (rank as f64 + 2.0)
            } else {
                let single = 1.0 / (rank.max(9) as f64 + 3.0)
                    + 0.25 / (rank as f64 + 3.0);
                let joint = 0.18 * f64::from(pairs) / (2.0 + f64::from(pairs));
                single + joint
            };
            hit.merit = demand * exposure / (text.len() as f64 + 6.0).sqrt();
            candidates.push(hit);
        }
    }
    candidates.sort_unstable_by(compare);
    let mut remaining = docs.len() * BYTES_PER_ROW;
    let mut chosen: Vec<Vec<(usize, usize)>> = vec![vec![]; docs.len()];
    for h in candidates {
        if remaining < 4 { break; }
        let row = &mut chosen[h.row];
        if row.len() >= MAX_SPANS { continue; }
        if row.iter().any(|&(start, end)| start <= h.start && h.end <= end) { continue; }
        let price = h.end - h.start + 3;
        if price > remaining { continue; }
        remaining -= price;
        row.push((h.start, h.end));
    }
    let mut out = Vec::with_capacity(docs.len());
    for (mut ranges, doc) in chosen.into_iter().zip(docs) {
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut().filter(|x| x.1 + 1 >= start) {
                last.1 = last.1.max(end);
            } else { merged.push((start, end)); }
        }
        out.push(merged.into_iter().map(|(start,end)|
            (start,doc.text[start..end].to_owned())).collect());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_display_stops_at_whole_words() {
        assert_eq!(display("short entry"), "short entry");
        assert_eq!(display(&"a".repeat(90)), "");
        assert_eq!(display(&format!("title {}", "ب".repeat(40))), "title ");
        assert_eq!(display(&format!("title {}", "क".repeat(60))), "title ");
    }

    #[test]
    fn original_bytes_and_boundaries() -> Result<()> {
        let lead = "other ".repeat(20);
        let docs = vec![Document {
            text: format!("{lead}Prism Garden. جدا  jardín... prism garden. radioactivity!"),
            title:"orbit".into(), ..Document::default()
        }];
        let mut columns = Columns::new();
        for key in ["orbit", "جدا", "jardin", "^prism garden", "radio"] {
            columns.insert(key.into(), vec![(0, 5)]);
        }
        let spans = select(&docs, &[31], &columns, &crate::sieve19::Vocabulary::default(), &[1])?;
        let text = &docs[0].text;
        assert!(spans[0].iter().any(|(_,s)| s.contains("prism garden")));
        assert!(spans[0].iter().any(|(_,s)| s.contains("jardín")));
        assert!(spans[0].iter().any(|(_,s)| s.contains("جدا")));
        for (start,s) in &spans[0] {
            let end = *start + s.len();
            assert_eq!(s,&text[*start..end]);
            assert!(!text[..*start].chars().next_back().is_some_and(word));
            assert!(!text[end..].chars().next().is_some_and(word));
            assert!(!s.contains("orbit") && !s.contains("radio"));
        }
        Ok(())
    }
}
