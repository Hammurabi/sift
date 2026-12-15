//! Exact lexical retrieval over immutable positional runs. A query opens one
//! list at a time and keeps only verified phrase starts while intersecting.
//! The rank pass reuses compact frequency rows within its memory allowance.
use super::Disk;
use crate::matcher::{self, Atom, Expr};
use crate::query::{Candidate, Hit, Plan, Search, MAX_LIMIT, MAX_OFFSET, WINDOW};
use crate::{packed, store};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

type Positions = Vec<(u32, Vec<u32>)>;
type Rows = Vec<(u32, u32)>;
const FIELD: u32 = 30;
const OFFSET: u32 = (1 << FIELD) - 1;
const WEIGHT: [u32; 3] = [5, 25, 2];

// Collapse a run of the same word in a single pass. Two endpoints k-1
// apart in a strictly increasing list prove all intervening positions.
// The first index moves forward by one, so overlapping matches survive.
fn runs(rows: &mut Positions, k: usize) {
    if k <= 1 { return; }
    rows.retain_mut(|(_, positions)| {
        let mut len = 0;
        for i in k-1..positions.len() {
            let start = positions[i+1-k];
            let end = positions[i];
            if start >> FIELD == end >> FIELD && (end-start) as usize == k-1 {
                positions[len] = start;
                len += 1;
            }
        }
        positions.truncate(len);
        len != 0
    });
}

// A rotation aligns the low six bits of each required occurrence with
// a candidate phrase start. Collisions across fields and periods are
// possible. A nonempty mask always requires the exact coordinate check.
fn ring(positions: &[u32]) -> u64 {
    positions.iter().fold(0, |mask, &p| mask | (1u64 << (p & 63)))
}

fn intersect(starts: &mut Positions, other: &[(u32, Vec<u32>)], offset: u32) {
    let mut pending = other;
    starts.retain_mut(|(doc, candidates)| {
        if pending.first().is_some_and(|row| row.0 < *doc) {
            pending = &pending[pending.partition_point(|row| row.0 < *doc)..];
        }
        let Some((id, row)) = pending.first() else { return false };
        if *id != *doc { return false; }
        // A very rare anchor against one very long list is cheaper to
        // seek directly. The fingerprint helps on comparable short sets.
        if (2..=64).contains(&candidates.len()) && row.len() <= 64
            && ring(candidates) & ring(row).rotate_right(offset) == 0
        {
            return false;
        }
        let mut positions = row.as_slice();
        candidates.retain(|&start| {
            let Some(target) = start.checked_add(offset) else { return false };
            if start >> FIELD != target >> FIELD { return false; }
            if positions.len() >= 16 && positions[15] < target {
                positions = &positions[positions.partition_point(|&p| p < target)..];
            } else {
                while positions.first().is_some_and(|&p| p < target) {
                    positions = &positions[1..];
                }
            }
            positions.first() == Some(&target)
        });
        !candidates.is_empty()
    });
}

fn frequencies(
    atom: &Atom,
    mask: &[u8],
    docs: usize,
    mut cost: impl FnMut(&str) -> Result<usize>,
    mut read: impl FnMut(&str) -> Result<Positions>,
) -> Result<Rows> {
    ensure!(!atom.prefix && atom.field.is_none_or(|f| f < 3), "unsupported positional operand");
    ensure!(mask.is_empty() || mask.len() == docs.div_ceil(8), "invalid withdrawal mask");
    let mut order = Vec::new();
    let mut i = 0;
    while i < atom.terms.len() {
        let word = &atom.terms[i];
        let mut end = i+1;
        while end < atom.terms.len() && atom.terms[end] == *word { end += 1; }
        let size = if i == 0 && end == atom.terms.len() { 0 } else { cost(word)? };
        order.push((size, u32::try_from(i)?, end-i, word));
        i = end;
    }
    // Encoded extent is a local rarity estimate only. A missing term
    // must be confirmed by an actual dictionary lookup.
    order.sort_unstable_by_key(|&(size, offset, _, _)| (size, offset));
    let mut starts = Vec::new();
    for (j, (_, offset, count, word)) in order.into_iter().enumerate() {
        let mut rows = read(word)?;
        ensure!(rows.last().is_none_or(|r| (r.0 as usize) < docs), "posting beyond exact run");
        if rows.is_empty() { return Ok(Vec::new()); }
        runs(&mut rows, count);
        if j == 0 {
            rows.retain_mut(|(doc, positions)| {
                let d = *doc as usize;
                if !mask.is_empty() && mask[d/8] & (1 << (d%8)) != 0 { return false; }
                if offset != 0 || atom.field.is_some() {
                    positions.retain_mut(|p| {
                        if atom.field.is_some_and(|field| field != (*p >> FIELD))
                            || (*p & OFFSET) < offset
                        { return false; }
                        *p -= offset;
                        true
                    });
                }
                !positions.is_empty()
            });
            starts = rows;
        } else {
            intersect(&mut starts, &rows, offset);
        }
        if starts.is_empty() { return Ok(Vec::new()); }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (doc, positions) in starts {
        let mut weight = 0u64;
        for p in positions {
            weight += u64::from(*WEIGHT.get((p >> FIELD) as usize).context("invalid posting field")?);
        }
        out.push((doc, weight.try_into()?));
    }
    Ok(out)
}

fn columns(segment: &Disk, mask: &[u8], atoms: &[Atom]) -> Result<Vec<Rows>> {
    let n = segment.ids.len();
    ensure!(mask.is_empty() || mask.len() == n.div_ceil(8), "invalid withdrawal mask");
    atoms.iter().map(|atom| {
        if let [word] = atom.terms.as_slice() {
            // Decode weights directly, avoiding allocation of one position
            // vector per matching document on the common single-word path.
            let mut rows = segment.frequencies(word, atom.field)?;
            ensure!(rows.last().is_none_or(|r| (r.0 as usize) < n), "posting beyond exact run");
            if !mask.is_empty() {
                rows.retain(|&(d, _)| mask[d as usize/8] & (1 << (d%8)) == 0);
            }
            return Ok(rows);
        }
        frequencies(atom, mask, n, |word| segment.frequency(word), |word| segment.lookup(word))
    }).collect()
}

#[derive(Clone, Copy)]
struct Point {
    id: i64,
    score: f64,
    segment: usize,
    doc: u32,
}

fn cmp(a: &Point, b: &Point) -> Ordering {
    b.score.total_cmp(&a.score).then(a.id.cmp(&b.id))
}

// Apply the same lexical cut as the positional engine before metadata
// boosts. After each reduction, a point below the last retained (score,
// stable ID) cannot enter that window even if later runs tie its score.
fn trim(best: &mut Vec<Point>) -> Option<Point> {
    if best.len() < WINDOW { return None; }
    let bound = *best.select_nth_unstable_by(WINDOW-1, cmp).1;
    best.truncate(WINDOW);
    Some(bound)
}

fn rank(
    segments: &[Arc<Disk>],
    masks: &[Vec<u8>],
    docs: u64,
    tokens: u64,
    atoms: &[Atom],
    expr: &Expr,
) -> Result<Vec<Point>> {
    ensure!(segments.len() == masks.len(), "wrong number of exact masks");
    if docs == 0 { return Ok(Vec::new()); }
    ensure!(tokens > 0 && atoms.len() <= 64, "invalid exact search inputs");
    let mut df = vec![0u64; atoms.len()];
    let mut saved = BTreeMap::new();
    let mut budget = crate::memory::scoring_bytes().min(16 << 20);
    for (i, segment) in segments.iter().enumerate() {
        ensure!(segment.ids.len() == segment.lens.len() && segment.ids.len() == segment.signals.len(),
                "invalid exact rank directory");
        let lists = columns(segment, &masks[i], atoms)?;
        let mut bytes = 96 + lists.capacity() * std::mem::size_of::<Rows>();
        for (total, rows) in df.iter_mut().zip(&lists) {
            *total += rows.len() as u64;
            bytes += rows.capacity() * std::mem::size_of::<(u32, u32)>();
        }
        if bytes <= budget {
            budget -= bytes;
            saved.insert(i, lists);
        }
    }
    ensure!(df.iter().all(|&n| n <= docs), "overlapping exact runs");
    let idf = df.into_iter().map(|n| packed::inverse_frequency(docs, n)).collect::<Vec<_>>();
    let avg = tokens as f64 / docs as f64;
    let mut best = Vec::with_capacity(2 * WINDOW);
    let mut tail: Option<Point> = None;
    for (i, segment) in segments.iter().enumerate() {
        let mut lists = match saved.remove(&i) {
            Some(data) => data,
            None => columns(segment, &masks[i], atoms)?,
        };
        let mut score = |doc: u32, frequencies: &[(usize, u32)]| {
            let d = doc as usize;
            let penalty = 1.2 * (0.25 + 0.75 * segment.lens[d] as f64 / avg);
            let lexical = frequencies.iter().map(|&(j, tf)| idf[j] * packed::saturation(tf, penalty)).sum();
            let point = Point { id: segment.ids[d], score: lexical, segment: i, doc };
            if tail.is_some_and(|bound| cmp(&point, &bound) != Ordering::Less) { return; }
            best.push(point);
            if best.len() == 2 * WINDOW { tail = trim(&mut best); }
        };
        if atoms.len() == 1 && matches!(expr, Expr::Atom(0)) {
            for &(doc, weight) in &lists[0] { score(doc, &[(0, weight)]); }
        } else {
            // The common evaluator handles nested exclusions and restricts
            // score credit to complete matching branches of a disjunction.
            let matches = matcher::evaluate_with(atoms, expr, &segment.lens,
                |_, _| bail!("unexpected secondary lookup"), |a| {
                    let j = atoms.iter().position(|v| v == a).context("unknown exact atom")?;
                    Ok(Some(std::mem::take(&mut lists[j])))
                })?;
            for hit in matches.hits { score(hit.doc, &hit.frequencies); }
        }
    }
    trim(&mut best);
    let now = store::now();
    for point in &mut best {
        let (timestamp, quality, seo, pagerank) = segments[point.segment].signals[point.doc as usize];
        let candidate = Candidate { timestamp, quality, seo, pagerank, ..Candidate::default() };
        point.score *= candidate.boost(now);
    }
    best.sort_unstable_by(cmp);
    Ok(best)
}

pub(super) fn search(
    segments: &[Arc<Disk>],
    masks: &[Vec<u8>],
    docs: u64,
    tokens: u64,
    q: &Search,
) -> Result<Value> {
    let start = Instant::now();
    let limit = if q.limit == 0 { 10 } else { q.limit };
    ensure!(limit <= MAX_LIMIT && q.offset <= MAX_OFFSET, "limit <= 100 and offset <= 1000");
    let end = q.offset + limit;
    let plan = Plan::parse(q)?;
    let supported = plan.filters.is_empty() && !plan.recent && q.vector.is_none() && !q.explore
        && !plan.literals.iter().any(|a| a.prefix)
        && (q.lexical || (std::env::var_os("SIFT_EMBED_URL").is_none()
            && std::env::var_os("SIFT_RERANK_URL").is_none()));
    let mut warnings = Vec::new();
    let points = match &plan.expression {
        Some(expr) if supported => rank(segments, masks, docs, tokens, &plan.atoms()?, expr)?,
        _ => {
            warnings.push("This query requires capabilities absent from the exact lexical snapshot.");
            Vec::new()
        }
    };
    let mut anchors = plan.terms.clone();
    if q.arabic { anchors.extend(plan.literals.iter().map(|l| l.text.to_lowercase())); }
    anchors.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut hits = Vec::with_capacity(limit);
    let mut verified = 0;
    for p in points.iter().skip(if q.evidence_only { 0 } else { q.offset }) {
        if !q.evidence_only && hits.len() == limit { break; }
        let d = segments[p.segment].document(p.doc)?;
        let (proof, snippet) = super::super::excerpt(&d, &plan, &anchors,
            q.evidence || q.evidence_only, q.evidence_only, false);
        if q.evidence_only {
            if proof.is_none() { continue; }
            verified += 1;
            if verified > end { break; }
            if verified <= q.offset { continue; }
        }
        hits.push(Hit {
            id: p.id, url: d.url, title: d.title, lang: d.lang, tier: d.tier,
            timestamp: d.timestamp, score: p.score, seo: d.seo, pagerank: d.pagerank,
            snippet, evidence: proof, source_group: None,
        });
    }
    let more = if q.evidence_only { verified > end } else { points.len() > end };
    Ok(json!({
        "engine":"atlas-balanced", "phrase_exact":warnings.is_empty(),
        "partial":!warnings.is_empty(), "query":q.q, "results":hits, "limit":limit,
        "offset":q.offset, "candidates":points.len(), "has_more":more && end<=MAX_OFFSET,
        "window_limited":more && end>MAX_OFFSET, "semantic":false, "reranked":false,
        "explore":false, "warnings":warnings, "elapsed_ms":start.elapsed().as_secs_f64()*1000.0
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::posting::Posting;

    fn atom(words: &str, field: Option<u32>) -> Atom {
        Atom { terms: words.split_whitespace().map(str::to_owned).collect(), field, prefix: false }
    }

    #[test]
    fn exact_cross_field_and_cyclic_collisions() -> Result<()> {
        let phrase = atom("new york city", None);
        let title = 1u32 << FIELD;
        let url = 2u32 << FIELD;
        let mut order = Vec::new();
        let hits = frequencies(&phrase, &[0b10], 5, |word| Ok(if word == "york" {1} else {30}), |word| {
            order.push(word.to_owned());
            Ok(match word {
                "new" => vec![(0, vec![0, title, url]), (1, vec![0]), (2, vec![0]),
                              (3, vec![0, 100]), (4, vec![OFFSET])],
                "york" => vec![(0, vec![1, title+1, url+1]), (1, vec![1]), (2, vec![1]),
                               (3, vec![1, 101]), (4, vec![title])],
                "city" => vec![(0, vec![2, title+2, url+2]), (1, vec![2]), (2, vec![title+2]),
                               (3, vec![66, 166]), (4, vec![title+1])],
                _ => unreachable!(),
            })
        })?;
        assert_eq!(order[0], "york");
        assert_eq!(hits, vec![(0, 32)]);
        Ok(())
    }

    #[test]
    fn repeated_overlapping_terms_and_no_4096_limit() -> Result<()> {
        let q = atom("a a a a a", Some(1));
        let title = 1u32 << FIELD;
        let hits = frequencies(&q, &[], 5001, |_| Ok(1), |_| {
            let mut rows: Positions = (0..5000).map(|d| (d, vec![0, 1, 2, 3, 4])).collect();
            rows.push((5000, (title..title+7).collect()));
            Ok(rows)
        })?;
        assert_eq!(hits, vec![(5000, 75)]);
        Ok(())
    }

    #[test]
    fn arbitrary_offsets_match_reference_positions() -> Result<()> {
        let mut seed = 0x22u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 27
        };
        let vocab = ["river", "river", "city", "a", "علم", "語", "word", "new"];
        let mut terms: BTreeMap<&str, Positions> = BTreeMap::new();
        let mut queries = Vec::new();
        for doc in 0..16u32 {
            for field in 0..3 {
                let mut stream = Vec::new();
                for offset in 0..150u32 {
                    let word = vocab[random() as usize % vocab.len()];
                    stream.push(word);
                    let rows = terms.entry(word).or_default();
                    if rows.last().is_none_or(|r| r.0 != doc) { rows.push((doc, Vec::new())); }
                    rows.last_mut().unwrap().1.push((field << FIELD) | offset);
                }
                let lo = random() as usize;
                for size in [1, 2, 3, 12, 72] {
                    let text = stream[lo..lo+size].join(" ");
                    queries.push(atom(&text, None));
                    queries.push(atom(&text, Some(field)));
                }
            }
        }
        let lengths = [450; 16];
        for q in queries {
            let expected = matcher::frequencies(&q, &lengths, &mut |word, _| {
                Ok(terms[word].iter().map(|(doc, pos)| Posting {
                    doc: *doc, positions: pos.clone()
                }).collect())
            })?;
            let actual = frequencies(&q, &[], 16, |_| Ok(random() as usize), |word| {
                Ok(terms[word].clone())
            })?;
            assert_eq!(actual, expected, "{q:?}");
        }
        Ok(())
    }

    #[test]
    fn pruning_preserves_tied_ids() {
        let mut points = Vec::new();
        let mut bound: Option<Point> = None;
        for id in (1..=15_000).rev() {
            let p = Point { id, score: 1.0, segment: 0, doc: id as u32 };
            if bound.is_some_and(|b| cmp(&p, &b) != Ordering::Less) { continue; }
            points.push(p);
            if points.len() == 2*WINDOW { bound = trim(&mut points); }
        }
        trim(&mut points);
        points.sort_unstable_by(cmp);
        assert!(points.iter().map(|p| p.id).eq(1..=WINDOW as i64));
    }
}
