//! Evidence is verified against retained, undecorated strings. Searchable
//! positions can outlive their text. Never treat the positional match,
//! synthetic ellipses, a title or a description as a quotation of the body.
use super::{Expr, Literal, Plan};
use std::ops::Range;
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Span {
    start_byte: usize,
    end_byte: usize,
    text: String,
}

#[derive(Serialize)]
pub(super) struct Evidence {
    match_field: &'static str,
    excerpt_contains_match: bool,
    exact_phrase_verified: bool,
    pub(super) spans_cover_query: bool,
    body_digest: String,
    spans: Vec<Span>,
    #[serde(skip_serializing_if="Option::is_none")]
    source: Option<&'static str>,
}

impl Evidence {
    pub(super) fn rebase(&mut self, offset: usize) {
        self.source = Some("reference_passage");
        for span in &mut self.spans {
            span.start_byte += offset;
            span.end_byte += offset;
        }
    }
}

// A hit establishes the mandatory exclusions on its path through AND.
// Under OR it may have qualified through a different branch. The display
// reader has no branch-level match credits, so a NOT in such a branch
// cannot be certified by the presence of its positive words in an excerpt.
fn positive(expr: &Expr, mandatory: bool) -> u64 {
    match expr {
        Expr::Atom(i) => 1u64 << i,
        Expr::And(parts) => parts.iter().fold(0, |bits, e| bits | positive(e, mandatory)),
        Expr::Or(parts) => parts.iter().fold(0, |bits, e| bits | positive(e, false)),
        Expr::Not(include, _) if mandatory => positive(include, true),
        Expr::Not(_, _) => 0,
    }
}

fn proves(expr: &Expr, bits: u64, mandatory: bool) -> bool {
    match expr {
        Expr::Atom(i) => bits & (1u64 << i) != 0,
        Expr::And(parts) => parts.iter().all(|part| proves(part, bits, mandatory)),
        Expr::Or(parts) => parts.iter().any(|part| proves(part, bits, false)),
        Expr::Not(include, _) => mandatory && proves(include, bits, true),
    }
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c,'\u{0300}'..='\u{036f}' | '\u{064b}'..='\u{065f}' | '\u{0670}')
}

fn find(raw: &str, range: Range<usize>, literal: &Literal,
        folded: &mut Option<String>) -> Option<usize> {
    let hint = &literal.text;
    let slice = &raw[range.clone()];
    // Quotes require byte-identical spelling. Only unquoted terms allow
    // ASCII case insensitivity, which does not change UTF-8 byte offsets.
    let needle;
    let (hay, pattern) = if literal.quoted || !hint.bytes().any(|b| b.is_ascii_alphabetic()) {
        (slice, hint.as_str())
    } else {
        // Fold a given range lazily, once even if eight anchors miss.
        let relaxed = folded.get_or_insert_with(|| slice.to_ascii_lowercase());
        needle = hint.to_ascii_lowercase();
        (relaxed.as_str(), needle.as_str())
    };
    hay.match_indices(pattern).find_map(|(at, _)| {
        let start = at + range.start;
        let end = start + pattern.len();
        let left = !raw[..start].chars().next_back().is_some_and(word);
        let right = literal.prefix || !raw[end..].chars().next().is_some_and(word);
        (left && right).then_some(start)
    })
}

fn matches(plan: &Plan, include: u64, field: u32, text: &str, range: Range<usize>) -> u64 {
    let mut mask = 0;
    let mut folded = None;
    for (i,literal) in plan.literals.iter().enumerate() {
        if include & (1u64 << i) != 0 && literal.field.is_none_or(|required| required == field)
            && find(text, range.clone(), literal, &mut folded).is_some() {
            mask |= 1u64 << i;
        }
    }
    mask
}

fn centered(text: &str, start: usize, len: usize) -> Range<usize> {
    let left = text[..start].char_indices().rev().nth(59).map_or(0, |(i,_)| i);
    let end = start + len;
    let right = text[end..].char_indices().nth(119).map_or(text.len(), |(i,_)| end+i);
    left..right
}

pub(super) fn inspect(plan: &Plan, main: Range<usize>, title: &str, url: &str,
                      text: &str, tier: &str, body_digest: String, strict: bool) -> Option<Evidence> {
    let included = plan.expression.as_ref().map_or(0, |expr| positive(expr, true));
    let covered = |bits| plan.expression.as_ref().is_some_and(|expr| proves(expr, bits, true));
    // The 1,536-byte passage cutoff can retreat three bytes to keep
    // UTF-8 valid. Never mistake a clipped final token for a whole word.
    let verified = if tier == "passage" && text.len() >= 1533 {
        text.trim_end_matches(word)
    } else { text };
    let main_end = main.end.min(verified.len());
    let primary = matches(plan, included, 0, text, main.start.min(main_end)..main_end);
    let mut body = primary;
    let mut spans = vec![main];
    let mut phrase = 0u64;
    let mut attempts = 0;
    let mut folded = None;
    // At most three distinct, non-overlapping pieces. Bound full-text
    // probes for misses, including a disjunction with many alternatives.
    for (i, literal) in plan.literals.iter().enumerate() {
        let bit = 1u64 << i;
        if included & bit == 0 || literal.field.is_some() { continue; }
        if literal.quoted { phrase |= bit; }
        if spans.len() == 3 || attempts >= 8 || body & bit != 0 { continue; }
        attempts += 1;
        if let Some(offset) = find(text, 0..verified.len(), literal, &mut folded) {
            let mut additional = centered(verified, offset, literal.text.len());
            // Keep a nearby match even when just the padding overlaps.
            for previous in &spans {
                if previous.end <= offset { additional.start = additional.start.max(previous.end); }
                if previous.start >= offset + literal.text.len() {
                    additional.end = additional.end.min(previous.start);
                }
            }
            if spans.iter().any(|s| s.start < additional.end && additional.start < s.end) { continue; }
            body |= matches(plan, included, 0, text, additional.clone());
            spans.push(additional);
        }
    }

    // Compact records may contain a publisher description in place of
    // retained body text. Existing rows cannot disambiguate those sources.
    let retained_body = matches!(tier,"full" | "passage");
    let spans_cover_query = retained_body && covered(body);
    if strict && !spans_cover_query { return None; }
    let match_field = if spans_cover_query { "body" }
        else if covered(matches(plan,included,1,title,0..title.len())) { "title" }
        else if covered(matches(plan,included,2,url,0..url.len())) { "url" }
        else if !retained_body && covered(body) { "summary" }
        else { "unverified" };
    Some(Evidence {
        source: None,
        match_field,
        excerpt_contains_match: retained_body && covered(primary),
        exact_phrase_verified: spans_cover_query && phrase != 0 && body & phrase == phrase,
        spans_cover_query,
        body_digest,
        spans: spans.into_iter().filter(|r| !r.is_empty()).map(|r| Span {
            start_byte: r.start,
            end_byte: r.end,
            text: text[r].to_owned(),
        }).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::Search;

    #[test]
    fn optional_exclusions_cannot_certify_a_different_branch() -> anyhow::Result<()> {
        fn check(q: &str, body: &str, title: &str, strict: bool) -> anyhow::Result<Option<Evidence>> {
            let plan = Plan::parse(&Search { q: q.into(), lexical: true, ..Search::default() })?;
            Ok(inspect(&plan, 0..body.len(), title, "", body, "full", "digest".into(), strict))
        }

        // Only the title matches the second branch. A quotation can omit
        // beta even when the indexed document contains it elsewhere.
        for body in ["alpha beta", "alpha"] {
            let q = "(alpha -beta) OR gamma";
            let proof = check(q, body, "gamma", false)?.unwrap();
            assert_eq!(proof.match_field, "title");
            assert!(!proof.excerpt_contains_match && !proof.spans_cover_query);
            assert!(check(q, body, "gamma", true)?.is_none());
            assert!(check("((alpha -beta) AND delta) OR gamma",
                          &format!("{body} delta"), "gamma", true)?.is_none());
        }

        // A direct alternative still qualifies. So do mandatory exclusions
        // enforced by retrieval, including one applied to an entire union.
        for (q, body) in [
            ("(alpha -beta) OR gamma", "alpha beta gamma"),
            ("alpha -beta", "alpha"),
            ("(alpha OR gamma) -beta", "gamma"),
            ("(alpha -beta) AND delta", "alpha delta"),
        ] {
            let proof = check(q, body, "", true)?.unwrap();
            assert!(proof.spans_cover_query && proof.excerpt_contains_match, "{q}");
        }
        Ok(())
    }
}
