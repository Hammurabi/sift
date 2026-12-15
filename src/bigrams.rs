//! Compile exact two-token phrase frequencies from sealed positional lists.
//! The first pass counts distinct documents. Only winning pairs get posting
//! vectors in the second pass. Keep the same read snapshot for both passes.
use super::{read_list, Map};
use crate::sharing;
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

const MAX_TERMS: usize = 16_384;
const MAX_PAIRS: usize = 3_600_000;
const MAX_OUTPUT: usize = 8_000_000;
const WEIGHTS: [u32; 3] = [5, 25, 2];
type Pair = (u16, u16);
type List = ((usize, usize), Vec<(u32, u32)>);

// Keep absolute FTS coordinates, including the two field bits. Dropping an
// out-of-vocabulary position must leave a hole, not create a new adjacency.
fn visit(db: &Connection, terms: &[(String, u64)], enabled: &[bool],
         mut emit: impl FnMut(Pair, u32, u32) -> Result<()>) -> Result<()> {
    let mut query = db.prepare("SELECT seg FROM packed_segments ORDER BY hi")?;
    let mut segments = query.query([])?;
    let mut previous = 0i64;
    while let Some(row) = segments.next()? {
        let seg: i64 = row.get(0)?;
        let map = Map::immutable(db, seg, false)?;
        ensure!(seg > 0 && map.ids[0] > previous, "overlapping packed segments");
        let reader = sharing::Reader::new(seg, map.ids.len());
        // Map validation bounds the sum to MAX_TOKENS (2^22) per segment.
        // Each (position, term) occupies eight bytes, at most 32 MiB total.
        let mut positions: Vec<Vec<(u32, u16)>> = map.lengths.iter()
            .map(|&len| Vec::with_capacity(len as usize)).collect();
        for (i, (term, _)) in terms.iter().enumerate() {
            if !enabled[i] { continue; }
            for hit in read_list(db, seg, None, &reader, term, false)? {
                let slot = hit.doc as usize;
                let tokens = positions.get_mut(slot).context("invalid pair posting slot")?;
                let length = map.lengths[slot];
                ensure!(hit.positions.len() <= length as usize - tokens.len(),
                        "excess pair positions");
                for pos in hit.positions {
                    ensure!(pos >> 30 < 3 && (pos & 0x3fff_ffff) < length, "invalid pair position");
                    tokens.push((pos, i as u16));
                }
            }
        }
        // A physically permuted segment or a gap in the ID sequence must
        // retain the same public zero-based ordinals as the score columns.
        for slot in map.external_order() {
            previous = map.ids[slot];
            let doc = u32::try_from(previous)? - 1;
            let tokens = &mut positions[slot];
            tokens.sort_unstable();
            for pair in tokens.windows(2) {
                let [(p, a), (q, b)] = [pair[0], pair[1]];
                ensure!(p < q, "duplicate term coordinate");
                if p + 1 == q && p >> 30 == q >> 30 {
                    emit((a, b), doc, WEIGHTS[(p >> 30) as usize])?;
                }
            }
        }
    }
    Ok(())
}

/// Return descending global document frequency, with ties in vocabulary
/// index order. Count overlapping matches and sum fields in fifths, like
/// matcher::frequencies. A pair must occur in at least two documents.
pub(crate) fn frequent_pairs(db: &Connection, terms: &[(String, u64)], limit: usize)
    -> Result<Vec<List>> {
    if limit == 0 || terms.is_empty() { return Ok(Vec::new()); }
    ensure!(terms.len() <= MAX_TERMS, "pair vocabulary exceeds 16384 terms");
    let mut seen = HashSet::new();
    ensure!(terms.iter().all(|(term, _)| !term.is_empty() && seen.insert(term)),
            "duplicate or empty pair term");
    let _snapshot = db.is_autocommit().then(|| db.unchecked_transaction()).transpose()?;
    ensure!(super::active(db)? && db.query_row(
        "SELECT pending=0 AND stale=0 FROM packed_state WHERE id=1", [], |r| r.get::<_, bool>(0))?,
        "pair compiler requires a fully packed reference");

    let mut enabled = vec![true; terms.len()];
    let mut counts = HashMap::<Pair, (u32, u32)>::new();
    visit(db, terms, &enabled, |pair, doc, _| {
        let (last, df) = counts.entry(pair).or_insert((u32::MAX, 0));
        if *last != doc {
            *last = doc;
            *df += 1;
        }
        ensure!(counts.len() <= MAX_PAIRS, "too many distinct pairs, partition the reference");
        Ok(())
    })?;
    let mut winners: Vec<_> = counts.into_iter()
        .filter_map(|(pair, (_, df))| (df >= 2).then_some((Reverse(df), pair))).collect();
    if winners.len() > limit {
        winners.select_nth_unstable(limit);
        winners.truncate(limit);
    }
    if winners.is_empty() { return Ok(Vec::new()); }
    winners.sort_unstable();
    let entries: u64 = winners.iter().map(|(Reverse(df), _)| u64::from(*df)).sum();
    ensure!(entries <= MAX_OUTPUT as u64 && winners.len() <= 131_072,
            "too many pair postings, reduce the pair limit");

    enabled.fill(false);
    let mut indices = HashMap::new();
    let mut lists = Vec::with_capacity(winners.len());
    for &(Reverse(df), (a, b)) in &winners {
        indices.insert((a, b), lists.len());
        let key = (a as usize, b as usize);
        enabled[key.0] = true;
        enabled[key.1] = true;
        lists.push((key, Vec::<(u32, u32)>::with_capacity(df as usize)));
    }
    visit(db, terms, &enabled, |pair, doc, weight| {
        if let Some(&i) = indices.get(&pair) {
            let rows = &mut lists[i].1;
            if let Some((_, tf)) = rows.last_mut().filter(|(id, _)| *id == doc) {
                // At most 25 * MAX_TOKENS per document.
                *tf += weight;
            } else {
                rows.push((doc, weight));
            }
        }
        Ok(())
    })?;
    for ((_, rows), (Reverse(df), _)) in lists.iter().zip(winners) {
        ensure!(rows.len() == df as usize, "pair document frequency changed");
    }
    Ok(lists)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{packed::rollover, store::{Document, Store}};

    fn page(id: usize, body: &str) -> Document {
        Document {
            url: format!("https://pages.example/alpha/beta/{id}"),
            title: "alpha beta".into(),
            text: body.into(),
            timestamp: 100,
            ..Default::default()
        }
    }

    #[test]
    fn global_df_preserves_gaps_fields_overlaps_and_ties() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path(), None)?;
        store.put_batch(vec![
            page(1, "red red red gap blue one alpha alpha alpha beta one beta alpha"),
            page(2, "obsolete record"),
            page(3, "red gap blue three alpha alpha beta three beta alpha"),
            page(4, "red gap blue four alpha extra beta"),
        ])?;
        assert!(store.remove(&page(2, "").url)?);
        let words = vec![("beta".into(), 3), ("alpha".into(), 3),
                         ("red".into(), 3), ("blue".into(), 3)];
        assert_eq!(rollover(&store.db, 3, false)?, 2);
        assert!(frequent_pairs(&store.db, &words, 4).is_err());
        assert_eq!(rollover(&store.db, i64::MAX, false)?, 1);
        // "red red" repeats within a single document and "red blue" has
        // an omitted intervening word. Neither qualifies. The final page
        // contributes "alpha beta" only from its title and URL.
        let all = frequent_pairs(&store.db, &words, 20)?;
        assert_eq!(all, vec![
            ((1, 0), vec![(0, 32), (2, 32), (3, 27)]),
            ((0, 1), vec![(0, 5), (2, 5)]),
            ((1, 1), vec![(0, 10), (2, 5)]),
        ]);
        assert_eq!(frequent_pairs(&store.db, &words, 2)?, all[..2]);
        assert!(frequent_pairs(&store.db, &words, 0)?.is_empty());
        assert!(store.remove(&page(1, "").url)?);
        assert!(frequent_pairs(&store.db, &words, 4).is_err());
        Ok(())
    }
}
