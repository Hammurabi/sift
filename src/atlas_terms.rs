//! Compile a bounded run directly from the accepted documents. The temporary
//! tape contains word IDs only. All unigrams and field postings are exact,
//! even for words that were too rare to enter the phrase dictionary.
use crate::{atlas_file::Columns, store::Document, tokenize};
use anyhow::{ensure, Result};
use std::cmp::Reverse;
use std::collections::{hash_map::Entry, BinaryHeap, HashMap};

type Rows = Vec<(u32, u32)>;
const WEIGHTS: [u32; 3] = [5, 25, 2]; // body, title, URL, in fifths
const MAX_WORDS: usize = 524_288;
const MAX_TOKENS: usize = 4 << 20;
const MAX_PHRASES: usize = 32_768;

#[inline]
fn append(rows: &mut Rows, doc: u32, weight: u32) {
    // At most MAX_TOKENS occurrences, each worth at most 25.
    if let Some((_, w)) = rows.last_mut().filter(|(d, _)| *d == doc) {
        *w += weight;
    } else {
        rows.push((doc, weight));
    }
}

pub(crate) fn build(docs: &[Document]) -> Result<(Vec<u32>, Columns)> {
    ensure!((1..=4096).contains(&docs.len()), "split atlas input");
    let mut ids = HashMap::<String, u32>::new();
    let mut postings = Vec::<Rows>::new();
    let mut fields = HashMap::<(usize, u32), Rows>::new();
    let mut lens = Vec::with_capacity(docs.len());
    let mut tape = Vec::new();
    let mut ends = Vec::with_capacity(3 * docs.len());
    for (doc, d) in docs.iter().enumerate() {
        let start = tape.len();
        for (f, field) in [&d.text, &d.title, &d.url].into_iter().enumerate() {
            let tokens = tokenize::stream_words(field)?;
            ensure!(tape.len() + tokens.len() <= MAX_TOKENS, "split atlas input");
            for word in tokens {
                let code = match ids.entry(word) {
                    Entry::Occupied(e) => *e.get(),
                    Entry::Vacant(e) => {
                        ensure!(postings.len() < MAX_WORDS, "split atlas input");
                        let code = postings.len() as u32;
                        postings.push(Vec::new());
                        e.insert(code);
                        code
                    }
                };
                append(&mut postings[code as usize], doc as u32, WEIGHTS[f]);
                if f != 0 {
                    append(fields.entry((f, code)).or_default(), doc as u32, WEIGHTS[f]);
                }
                tape.push(code);
            }
            ends.push(tape.len());
        }
        ensure!(tape.len() > start, "empty Atlas document");
        lens.push((tape.len() - start) as u32);
    }
    let mut words = vec![String::new(); ids.len()];
    for (word, code) in ids {
        words[code as usize] = word;
    }
    let mut out = phrases(&words, &postings, &tape, &ends);
    drop(tape);
    for ((field, i), rows) in fields {
        out.push((format!(":{field}{}", words[i as usize]), rows));
    }
    out.extend(words.into_iter().zip(postings));
    Ok((lens, out.into_iter().collect()))
}

// Three nonzero u16 word codes, one zero for the missing first word of
// a pair. The low sixteen bits hold a 12-bit ordinal and two field bits.
// Sorting these integers groups all occurrences without allocating a
// string, hash entry or posting list for any discarded phrase.
fn phrases(words: &[String], postings: &[Rows], tape: &[u32], ends: &[usize])
    -> Vec<(String, Rows)>
{
    let docs = ends.len() / 3;
    // A one-document edit should still carry its short literal phrases.
    // On larger runs a phrase must occur in at least two distinct pages.
    let support = if docs <= 16 { 1 } else { 2 };
    let mut vocabulary: Vec<usize> = (0..words.len()).filter(|&i| {
        postings[i].len() >= support && words[i].len() <= 128
    }).collect();
    let limit = u16::MAX as usize;
    if vocabulary.len() > limit {
        vocabulary.select_nth_unstable_by_key(limit, |&i| (Reverse(postings[i].len()), i));
        vocabulary.truncate(limit);
    }
    let mut code = vec![0u16; words.len()];
    for (c, &i) in vocabulary.iter().enumerate() {
        code[i] = (c + 1) as u16;
    }
    let mut events = Vec::with_capacity(2 * tape.len());
    let mut start = 0;
    for (k, &end) in ends.iter().enumerate() {
        let tag = ((k / 3) << 2 | (k % 3)) as u64;
        let (mut a, mut b) = (0u64, 0u64);
        for &id in &tape[start..end] {
            let c = u64::from(code[id as usize]);
            if b != 0 && c != 0 {
                let pair = b << 32 | c << 16 | tag;
                events.push(pair);
                if a != 0 { events.push(a << 48 | pair); }
            }
            // A word outside the phrase vocabulary still takes a position.
            a = b;
            b = c;
        }
        start = end;
    }
    drop(code);
    events.sort_unstable();
    let word = |x: u16| words[vocabulary[usize::from(x) - 1]].as_str();
    let parts = |v: u64| [(v >> 48) as u16, (v >> 32) as u16, (v >> 16) as u16];
    let mut keep = BinaryHeap::new();
    let mut i = 0;
    while i < events.len() {
        let first = i;
        let key = events[i] >> 16;
        let mut df = 1u32;
        i += 1;
        while i < events.len() && events[i] >> 16 == key {
            df += u32::from(events[i] >> 2 != events[i - 1] >> 2);
            i += 1;
        }
        if df < support as u32 { continue; }
        let bytes = parts(events[first]).into_iter().filter(|&v| v != 0)
            .map(|v| word(v).len() as u32 + 1).sum::<u32>();
        // DF per estimated dictionary + posting byte. Fixed point and
        // occurrence offset ties make the result independent of hash seeds.
        let cost = 8 + bytes + 2 * df;
        let priority = (df << 18) / cost;
        let candidate = (Reverse(priority), first as u32, i as u32, cost);
        if keep.len() < MAX_PHRASES {
            keep.push(candidate);
        } else if candidate < *keep.peek().unwrap() {
            *keep.peek_mut().unwrap() = candidate;
        }
    }
    let mut budget = (docs as u32 * 512).clamp(8 << 10, 2 << 20);
    let mut output = Vec::with_capacity(keep.len());
    for (_, from, to, cost) in keep.into_sorted_vec() {
        if cost > budget { continue; }
        budget -= cost;
        let group = &events[from as usize..to as usize];
        let [a, b, c] = parts(group[0]);
        let name = if a == 0 {
            format!("^{} {}", word(b), word(c))
        } else {
            format!("^{} {} {}", word(a), word(b), word(c))
        };
        let mut rows = Vec::new();
        for &e in group {
            append(&mut rows, u32::from(e as u16) >> 2, WEIGHTS[(e & 3) as usize]);
        }
        output.push((name, rows));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compile15, matcher::{self, Atom}, posting::Posting};

    #[test]
    fn exact_frequencies_match_the_positional_reader() -> Result<()> {
        let doc = |body: &str, title: &str| Document {
            text: body.into(), title: title.into(),
            url: "https://example.test/alpha/beta".into(), ..Document::default()
        };
        let docs = [doc("alpha beta alpha beta beta beta café الطاقة", "Alpha Beta"),
                    doc("alpha beta beta beta", "café Alpha")];
        let (lens, columns) = build(&docs)?;
        let mut reference = HashMap::<String, Vec<Posting>>::new();
        for (id, d) in docs.iter().enumerate() {
            let mut n = 0;
            for (f, field) in [&d.text, &d.title, &d.url].into_iter().enumerate() {
                for (i, w) in tokenize::stream_words(field)?.into_iter().enumerate() {
                    let entries = reference.entry(w).or_default();
                    if entries.last().is_none_or(|p| p.doc != id as u32) {
                        entries.push(Posting { doc: id as u32, positions: vec![] });
                    }
                    entries.last_mut().unwrap().positions.push((f as u32) << 30 | i as u32);
                    n += 1;
                }
            }
            assert_eq!(lens[id], n);
        }
        for (q, field) in [("alpha", None), ("alpha", Some(1)), ("beta", Some(2)),
            ("alpha beta", None), ("beta beta", None), ("beta beta beta", None),
            ("CAFE", None), ("الطاقة", None)] {
            let atom = Atom { terms: tokenize::words(q)?, field, prefix: false };
            let key = compile15::key(&atom.terms, field).unwrap();
            let expected = matcher::frequencies(&atom, &lens, &mut |w, _|
                Ok(reference.get(w).cloned().unwrap_or_default()))?;
            assert_eq!(columns[&key], expected);
        }
        assert!(!columns.contains_key("^beta https"));
        Ok(())
    }

    #[test]
    fn rare_words_are_exact_and_never_erase_phrase_gaps() -> Result<()> {
        let long = "x".repeat(1000);
        let mut docs = vec![Document {
            text: format!("start {long} end"), title: "title".into(),
            url: "https://example.test/".into(), ..Document::default()
        }; 17];
        docs[16].text = "start singleton end".into();
        docs[16].title = "123456".into();
        let (_, cols) = build(&docs)?;
        assert_eq!(cols[&long].len(), 16);
        assert_eq!(cols["singleton"], [(16, 5)]);
        assert_eq!(cols[":1123456"], [(16, 25)]);
        assert!(!cols.contains_key("^start end"));
        assert!(!cols.contains_key("^end title"));
        Ok(())
    }
}
