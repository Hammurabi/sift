//! Exact unicode61 positions for one immutable range. The construction tape
//! is one u32 per occurrence. Its index is the absolute token ordinal and
//! its value is the next occurrence of the same word. Neither the tape nor
//! the build dictionary is needed when searching a published range.
//!
//! The on-disk list for each word reuses the positional engine's adaptive
//! field and document gap codes. This also lets ordinary queries read term
//! frequencies without reconstructing the phrase positions.
use super::super::Doc;
use crate::{posting::{self, Posting}, tokenize};
use anyhow::{ensure, Result};
use std::collections::{hash_map::Entry, HashMap};

const FIELD: u32 = 30;
const OFFSET: u32 = (1 << FIELD) - 1;
const STRIDE: usize = 64;
const END: u32 = u32::MAX;
const MAX_DOCS: usize = 1 << 16;
pub(super) const MAX_TOKENS: usize = 1 << 24;
pub(super) const MAX_WORDS: usize = 2_000_000;
type List = Vec<(u32, Vec<u32>)>;
type Lexicon = Vec<(String, Vec<u8>)>;

// A legacy first byte of 3 denotes one document and mixed field masks.
// A one-document list has a nonzero common field mask. Only the versioned
// split-stream codec can start with this byte. Keep all other 03 prefixes
// available to the grammar layer.
fn direct(raw: &[u8]) -> Result<()> {
    ensure!(!raw.is_empty() && (raw[0] != 3 || raw.starts_with(&[3, 255, 7])),
            "invalid direct position list tag");
    Ok(())
}

pub(super) fn build_count(docs: &[Doc], bodies: &[impl AsRef<str>]) -> Result<(Lexicon, Vec<u32>)> {
    ensure!((1..=MAX_DOCS).contains(&docs.len()) && docs.len()==bodies.len(),
            "invalid positional input extent");
    let mut chains = HashMap::<String, (u32, u32)>::new();
    let mut next = Vec::<u32>::new();
    let mut starts = Vec::with_capacity(docs.len());
    let mut lens = Vec::with_capacity(docs.len());
    let mut hints = Vec::<u16>::new();
    for (doc, (d, body)) in docs.iter().zip(bodies).enumerate() {
        let mut fields = [0u32; 3];
        for (f, text) in [body.as_ref(), d.title.as_str(), d.url.as_str()].into_iter().enumerate() {
            fields[f] = next.len() as u32;
            let words = tokenize::stream_words(text)?;
            ensure!(words.len() <= MAX_TOKENS - next.len(), "split large positional tape");
            for word in words {
                let at = next.len() as u32;
                next.push(END);
                match chains.entry(word) {
                    Entry::Vacant(slot) => { slot.insert((at, at)); }
                    Entry::Occupied(mut slot) => {
                        let tail = &mut slot.get_mut().1;
                        next[*tail as usize] = at;
                        *tail = at;
                    }
                }
            }
            ensure!(chains.len() <= MAX_WORDS, "split large positional vocabulary");
        }
        let length = next.len() as u32 - fields[0];
        ensure!(length > 0, "empty positional document");
        lens.push(length);
        starts.push(fields);
        // The hint covers the document containing the FIRST word of this
        // bucket. Any later word can walk forward at most STRIDE-1 rows.
        hints.resize(next.len().div_ceil(STRIDE), doc as u16);
    }
    let mut names = chains.into_iter().collect::<Vec<_>>();
    names.sort_unstable_by(|a,b| a.0.cmp(&b.0));
    let mut encoded = Vec::with_capacity(names.len());
    // Reuse document vectors across terms, especially the many singletons.
    let mut rows = Vec::<Posting>::new();
    for (word, (mut at, _)) in names {
        let mut used = 0;
        while at != END {
            let mut doc = hints[at as usize / STRIDE] as usize;
            while doc+1 < starts.len() && starts[doc+1][0] <= at { doc += 1; }
            let bounds = starts[doc];
            let end = bounds[0] + lens[doc];
            if used == rows.len() {
                rows.push(Posting { doc: 0, positions: Vec::new() });
            }
            let row = &mut rows[used];
            row.doc = doc as u32;
            row.positions.clear();
            used += 1;
            // Each field restarts its zero-based position. Coincident
            // boundaries for empty fields select the last matching field.
            while at < end {
                let f = usize::from(at >= bounds[1]) + usize::from(at >= bounds[2]);
                row.positions.push(((f as u32) << FIELD) | (at - bounds[f]));
                at = next[at as usize];
            }
        }
        let raw = posting::encode_ordered(&rows[..used], &lens)?;
        direct(&raw)?;
        encoded.push((word, raw));
    }
    Ok((encoded, lens))
}

// Compaction translates document ordinals but preserves all original field
// positions. No old length-dependent block bound may be carried forward.
pub(super) fn encode(rows: &[(u32, Vec<u32>)], n: usize) -> Result<Vec<u8>> {
    ensure!((1..=MAX_DOCS).contains(&n) && !rows.is_empty() && rows.len() <= n,
            "invalid positional merge extent");
    ensure!(rows.windows(2).all(|p| p[0].0 < p[1].0), "unordered positional merge");
    let mut posts = Vec::with_capacity(rows.len());
    for (doc, positions) in rows {
        ensure!((*doc as usize) < n && !positions.is_empty()
                && positions.windows(2).all(|p| p[0] < p[1])
                && positions.last().is_some_and(|p| *p >> FIELD < 3),
                "invalid merged positions");
        posts.push(Posting { doc: *doc, positions: positions.clone() });
    }
    let raw = posting::encode(&posts)?;
    direct(&raw)?;
    Ok(raw)
}

pub(super) fn decode(raw: &[u8], lens: &[u32]) -> Result<List> {
    direct(raw)?;
    let posts = posting::decode(raw, lens.len())?;
    let mut rows = Vec::with_capacity(posts.len());
    for post in posts {
        let length = lens[post.doc as usize];
        ensure!(!post.positions.is_empty() && post.positions.len() <= length as usize,
                "position count exceeds page length");
        // Even without per-field lengths, the sum of the three minimum
        // field lengths implied by one word cannot exceed the page norm.
        let mut ends = [0u32; 3];
        for &position in &post.positions {
            let field = (position >> FIELD) as usize;
            let offset = position & OFFSET;
            ensure!(field < 3 && offset >= ends[field] && offset < length,
                    "invalid field position");
            ends[field] = offset + 1;
        }
        ensure!(ends.iter().sum::<u32>() <= length, "positional fields exceed page length");
        rows.push((post.doc, post.positions));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher::{self, Atom};

    #[test]
    fn exact_counts_preserve_field_boundaries_and_overlap() -> Result<()> {
        let docs = [
            Doc { title: "alpha alpha beta".into(), url: "alpha/beta".into(), ..Doc::default() },
            Doc { url: "alpha/beta".into(), ..Doc::default() },
            Doc { title: "beta".into(), ..Doc::default() },
        ];
        let bodies = ["alpha alpha alpha beta".into(), String::new(), "alpha".into()];
        let (lex, lens) = build_count(&docs, &bodies)?;
        assert_eq!(lens, [9, 2, 2]);
        assert_eq!(lex.len(), 2);
        assert_eq!(lex[0].0, "alpha");
        assert_eq!(decode(&lex[0].1, &lens)?, vec![
            (0, vec![0,1,2,1<<30,(1<<30)+1,2<<30]), (1, vec![2<<30]), (2, vec![0])
        ]);
        let counts = |phrase: &str, field| -> Result<_> {
            let atom = Atom { terms: tokenize::words(phrase)?, field, prefix:false };
            matcher::frequencies(&atom, &lens, &mut |key,_| {
                let (_,bytes) = lex.iter().find(|(w,_)| w==key).unwrap();
                posting::decode(bytes, lens.len())
            })
        };
        assert_eq!(counts("alpha beta",None)?, [(0,32),(1,2)]);
        assert_eq!(counts("alpha alpha",None)?, [(0,35)]);
        assert_eq!(counts("alpha alpha alpha beta",None)?, [(0,5)]);
        assert_eq!(counts("alpha beta",Some(1))?, [(0,25)]);
        assert_eq!(counts("alpha beta",Some(2))?, [(0,2),(1,2)]);
        assert!(counts("beta alpha",None)?.is_empty());
        Ok(())
    }

    #[test]
    fn full_vocabulary_dense_and_sparse_ranges() -> Result<()> {
        let rare = "x".repeat(1500);
        let docs = (0..1100).map(|i| Doc {
            title: "Café".into(), url: format!("host/{i}"), ..Doc::default()
        }).collect::<Vec<_>>();
        let mut bodies = (0..docs.len()).map(|i| "word ".repeat(i%93)).collect::<Vec<_>>();
        bodies[777].push_str(&rare);
        let (lex,lens) = build_count(&docs, &bodies)?;
        assert!(lex.windows(2).all(|p| p[0].0 < p[1].0));
        let find = |word:&str| -> Result<List> {
            let (_,raw) = lex.iter().find(|(s,_)|s==word).unwrap();
            let rows = decode(raw, &lens)?;
            assert_eq!(decode(&encode(&rows,docs.len())?, &lens)?,rows);
            Ok(rows)
        };
        assert_eq!(find(&rare)?,[(777,vec![777%93])]);
        assert_eq!(find("cafe")?.len(), docs.len());
        let repeated=find("word")?;
        assert_eq!(repeated.len(), docs.len()-docs.len().div_ceil(93));
        for (doc, offsets) in repeated {
            assert_eq!(offsets,(0..doc%93).collect::<Vec<_>>());
        }
        Ok(())
    }

    #[test]
    fn malformed_extents_and_positions_are_refused() -> Result<()> {
        assert!(decode(&[], &[1]).is_err());
        assert!(decode(&[3,0], &[1]).is_err());
        assert!(encode(&[(0,vec![])],1).is_err());
        assert!(encode(&[(1,vec![0])],1).is_err());
        assert!(encode(&[(0,vec![3<<30])],1).is_err());
        assert!(encode(&[(0,vec![1,1])],1).is_err());
        assert!(encode(&[(0,vec![1]),(0,vec![2])],2).is_err());
        let raw = encode(&[(0,vec![3,(1<<30)+2])],1)?;
        assert!(decode(&raw, &[6]).is_err());
        assert!(decode(&raw[..raw.len()-1], &[7]).is_err());
        assert_eq!(decode(&raw, &[7])?,[(0,vec![3,(1<<30)+2])]);
        Ok(())
    }
}
