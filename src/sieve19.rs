//! Train one lexical support set for a cohort, then project its individual
//! runs onto exactly those axes. No search requests enter either pass.
//! The census can discard candidates. Published weights and document lengths
//! are counted on the original fields, never estimated from that census.
use crate::{atlas_file::Columns, atlas_source, store::Document, tokenize};
use anyhow::{ensure, Result};
use rusqlite::Connection;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

const GLOBAL: usize = 36_864;
const SCRIPT: usize = u16::MAX as usize - GLOBAL;
const PHRASES: usize = 3_072;
const CANDIDATES: usize = 1_700_000;
const LITERAL_BYTES: usize = 48 << 20;
const MAX_TOKENS: usize = 16 << 20;
const WEIGHT: [u32; 3] = [5, 25, 2];

// IDs are one-based. Zero is a hard boundary, including omitted words.
// A pair is [0,b,c]. A triple is [a,b,c]. They never share an identity.
type Gram = [u16; 3];
type Rows = Vec<(u32, u32)>;

#[derive(Default)]
struct Census {
    words: HashMap<Box<str>, (i64, u32)>,
    bytes: usize,
    documents: u32,
}

impl Census {
    fn record(&mut self, id: i64, doc: &Document) -> Result<()> {
        self.documents += 1;
        for field in [&doc.text, &doc.title, &doc.url] {
            for word in tokenize::stream_words(field)? {
                if word.is_empty() || word.len() > 128 { continue; }
                if let Some((last, df)) = self.words.get_mut(word.as_str()) {
                    if *last != id {
                        *last = id;
                        *df += 1;
                    }
                    continue;
                }
                // Atypical streams of distinct random identifiers cannot
                // grow the table without bound. Keep the high-support half
                // and let later terms compete for the available slots.
                if self.words.len() == CANDIDATES || self.bytes + word.len() > LITERAL_BYTES {
                    let mut mass: Vec<_> = self.words.values().map(|x| x.1).collect();
                    let mid = mass.len() / 2;
                    let threshold = *mass.select_nth_unstable(mid).1;
                    let mut bytes = 0;
                    self.words.retain(|key, (_, df)| {
                        if *df <= threshold { return false; }
                        bytes += key.len();
                        true
                    });
                    self.bytes = bytes;
                    // If the longest words also won the frequency contest,
                    // avoid an unbounded sequence of nearly empty sweeps.
                    if self.bytes + word.len() > LITERAL_BYTES { continue; }
                }
                self.bytes += word.len();
                self.words.insert(word.into_boxed_str(), (id, 1));
            }
        }
        Ok(())
    }

    fn select(self) -> Vocabulary {
        let mut words = self.words.into_iter().map(|(key, (_, df))| {
            let priority = if key.chars().all(char::is_alphabetic) {
                4
            } else {
                1
            };
            (Reverse(df * priority), Reverse(df), key)
        }).collect::<Vec<_>>();
        let mut out = Vocabulary { documents:self.documents, ..Vocabulary::default() };
        if words.len() <= GLOBAL + SCRIPT {
            words.sort_unstable();
            for (_, Reverse(df), key) in words { out.admit(key, df); }
            return out;
        }
        // First guarantee a global frequency head, independent of language.
        // Then divide the reserve among Unicode script pools. Equal ranks
        // compete on document frequency and UTF-8 bytes, never hash order.
        words.select_nth_unstable(GLOBAL);
        let mut tail = words.split_off(GLOBAL);
        words.sort_unstable();
        for (_, Reverse(df), key) in words { out.admit(key, df); }
        let mut pools = BTreeMap::<u32, Vec<_>>::new();
        for (priority, df, word) in tail.drain(..) {
            if !word.chars().all(char::is_alphabetic) {continue;}
            if let Some(c) = word.chars().find(|c| !c.is_ascii() && c.is_alphabetic()) {
                // Pool the large contiguous East Asian blocks as units.
                let script = match c as u32 {
                    0x3400..=0x9fff | 0x20000..=0x323af => 0x4e,
                    0xac00..=0xd7af => 0xac,
                    0x600..=0x6ff | 0x750..=0x77f | 0x870..=0x8ff => 0x06,
                    x => x >> 8,
                };
                pools.entry(script).or_default().push((priority, df, word));
            }
        }
        // Maximize diminishing returns mass/(1+seats)^2 using integer
        // cross-products. The square root limits domination by one script.
        let mut groups = Vec::new();
        for (_, mut group) in pools {
            if group.len() > SCRIPT {
                group.select_nth_unstable(SCRIPT);
                group.truncate(SCRIPT);
            }
            group.sort_unstable();
            let mass: u64 = group.iter().map(|x| 1 + x.1.0.ilog2() as u64).sum();
            groups.push((mass, 0u64, group.into_iter().peekable()));
        }
        for _ in 0..SCRIPT {
            let Some((_, n, rows)) = groups.iter_mut().filter(|x| x.2.len() != 0)
                .max_by(|a, b| {
                    let left = a.0 * (b.1 + 1).pow(2);
                    let right = b.0 * (a.1 + 1).pow(2);
                    left.cmp(&right)
                }) else {break;};
            let (_, Reverse(df), word) = rows.next().unwrap();
            out.admit(word, df);
            *n += 1;
        }
        out
    }
}

#[derive(Default)]
pub(crate) struct Vocabulary {
    documents: u32,
    terms: HashMap<Box<str>, u16>,
    support: Vec<u32>,
    phrases: HashMap<Gram, usize>,
}

impl Vocabulary {
    fn admit(&mut self, word: Box<str>, df: u32) {
        self.support.push(df);
        self.terms.insert(word, self.support.len() as u16);
    }

    fn code(&self, word: &str) -> u16 {
        self.terms.get(word).copied().unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, word: &str) -> bool {
        self.df(word) != 0
    }

    #[cfg(test)]
    pub(crate) fn df(&self, word: &str) -> u32 {
        self.terms.get(word).map_or(0, |&i| self.support[i as usize - 1])
    }

    fn materialize_field(&self, code: u16) -> bool {
        // Large cohorts keep full title and URL in the primary record.
        // Query the originals on demand instead of duplicating both indexes.
        self.documents < 1024 && self.support[code as usize - 1] >= self.documents.div_ceil(400)
    }

    fn walk(&self, doc: &Document, mut emit: impl FnMut(usize, u16, Gram)) -> Result<u32> {
        let mut length = 0;
        for (f, field) in [&doc.text, &doc.title, &doc.url].into_iter().enumerate() {
            let (mut a, mut b) = (0, 0);
            for word in tokenize::stream_words(field)? {
                length += 1;
                let c = self.code(&word);
                if c != 0 {
                    emit(f, c, [0; 3]);
                    if b != 0 {
                        emit(f, 0, [0, b, c]);
                        if a != 0 { emit(f, 0, [a, b, c]); }
                    }
                }
                a = b;
                b = c;
            }
        }
        Ok(length)
    }

    pub(crate) fn train(db: &Connection, lo: i64, hi: i64) -> Result<Self> {
        let mut census = Census::default();
        atlas_source::load_range(db, lo, hi, None, |id, doc| census.record(id, &doc))?;
        let n = census.documents;
        let mut selected = census.select();
        let mut counts = HashMap::<Gram, u32>::new();
        let mut events = Vec::new();
        atlas_source::load_range(db, lo, hi, None, |_, doc| {
            events.clear();
            selected.walk(&doc, |_, code, gram| {
                if code == 0 { events.push(gram); }
            })?;
            events.sort_unstable();
            events.dedup();
            for &gram in &events {
                if let Some(count) = counts.get_mut(&gram) {
                    *count += 1;
                } else if counts.len() < CANDIDATES {
                    counts.insert(gram, 1);
                } else {
                    // Misra-Gries cancellation on document occurrences.
                    // An omitted gram remains a boundary in the final run.
                    counts.retain(|_, count| {
                        *count -= 1;
                        *count != 0
                    });
                }
            }
            Ok(())
        })?;
        drop(events);
        selected.choose_phrases(counts, n);
        Ok(selected)
    }

    fn choose_phrases(&mut self, counts: HashMap<Gram, u32>, documents: u32) {
        // Multiply support by a clipped association bonus. A phrase whose
        // components occur mainly together is more useful per posting than
        // the accidental product of several ubiquitous function words.
        let df = |i: u16| self.support[i as usize - 1] as u64;
        let mut lengths = vec![0; self.support.len()+1];
        for (word, &code) in &self.terms {
            lengths[code as usize] = word.chars().count();
        }
        let mut scores = counts.into_iter().map(|(key @ [a, b, c], count)| {
            let n = u64::from(documents);
            let d = u64::from(count);
            let lift = if a == 0 {
                (d * n) / (df(b) * df(c))
            } else {
                (d * n * n) / (df(a) * df(b) * df(c))
            };
            // A small number of ubiquitous grammatical phrases can cost
            // more bytes than thousands of specific collocations. Estimate
            // value per encoded posting, with a square-root support prior.
            let words = key.iter().filter(|&&w| lengths[w as usize]>=3).count();
            let gain = 2 + lift.max(1).ilog2().min(10);
            let affinity = if words>=2 { 4 } else { 1 };
            (Reverse(count.isqrt() * gain * affinity), Reverse(count), key)
        }).collect::<Vec<_>>();
        if scores.len() > PHRASES {
            scores.select_nth_unstable(PHRASES);
            scores.truncate(PHRASES);
        }
        scores.sort_unstable();
        self.phrases = scores.into_iter().enumerate()
            .map(|(i, (_, _, key))| (key, i)).collect();
    }
}

fn append(rows: &mut Rows, doc: u32, weight: u32) {
    if let Some((_, w)) = rows.last_mut().filter(|(i, _)| *i == doc) {
        *w += weight;
    } else {
        rows.push((doc, weight));
    }
}

// Build the exact projection for this run. Global ordinals are translated
// back to literal keys only for nonempty columns.
pub(crate) fn build(docs: &[Document], vocab: &Vocabulary) -> Result<(Vec<u32>, Columns)> {
    ensure!((1..=4096).contains(&docs.len()), "split atlas input");
    let mut terms = vec![Rows::new(); vocab.terms.len()];
    let mut grams = vec![Rows::new(); vocab.phrases.len()];
    let mut fields = HashMap::<(usize, u16), Rows>::new();
    let mut lengths = Vec::with_capacity(docs.len());
    let mut tokens = 0usize;
    for (i, doc) in docs.iter().enumerate() {
        let size = vocab.walk(doc, |f, code, gram| {
            if code != 0 {
                append(&mut terms[code as usize - 1], i as u32, WEIGHT[f]);
                // Title and URL remain exact on the source row. Duplicate
                // the field-specific weight only for high-support columns.
                if f != 0 && vocab.materialize_field(code) {
                    append(fields.entry((f, code)).or_default(), i as u32, WEIGHT[f]);
                }
            } else if let Some(&j) = vocab.phrases.get(&gram) {
                append(&mut grams[j], i as u32, WEIGHT[f]);
            }
        })?;
        ensure!(size > 0, "empty Atlas document");
        tokens += size as usize;
        ensure!(tokens <= MAX_TOKENS, "split atlas input");
        lengths.push(size);
    }
    let mut keys = vec![""; terms.len()];
    let mut columns = Columns::new();
    for (word, &code) in &vocab.terms {
        let j = code as usize - 1;
        keys[j] = word.as_ref();
        if !terms[j].is_empty() {
            columns.insert(word.to_string(), std::mem::take(&mut terms[j]));
        }
    }
    for ((field, code), rows) in fields {
        columns.insert(format!(":{field}{}", keys[code as usize - 1]), rows);
    }
    for (gram, &j) in &vocab.phrases {
        if grams[j].is_empty() { continue; }
        let mut key = String::from("^");
        for &code in gram {
            if code == 0 { continue; }
            if key.len() > 1 { key.push(' '); }
            key.push_str(keys[code as usize - 1]);
        }
        columns.insert(key, std::mem::take(&mut grams[j]));
    }
    Ok((lengths, columns))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_selected_weights_preserve_gaps_and_overlap() -> Result<()> {
        let mut v = Vocabulary { documents: 401, ..Vocabulary::default() };
        v.admit("alpha".into(), 2);
        v.admit("beta".into(), 1);
        for gram in [[0, 1, 2], [0, 2, 1], [0, 2, 2], [2, 2, 2]] {
            v.phrases.insert(gram, v.phrases.len());
        }
        let doc = Document {
            title: "Alpha Beta".into(),
            text: "alpha beta omitted alpha beta beta beta".into(),
            url: "https://alpha.test/beta".into(),
            ..Document::default()
        };
        let (lens, columns) = build(&[doc], &v)?;
        assert_eq!(lens, [13]);
        assert_eq!(columns["alpha"], [(0, 37)]);
        assert_eq!(columns["beta"], [(0, 47)]);
        assert_eq!(columns[":1alpha"], [(0, 25)]);
        assert_eq!(columns[":2alpha"], [(0, 2)]);
        assert!(!columns.contains_key(":1beta"));
        assert!(!columns.contains_key(":2beta"));
        assert_eq!(columns["^alpha beta"], [(0, 35)]);
        assert_eq!(columns["^beta beta"], [(0, 10)]);
        assert_eq!(columns["^beta beta beta"], [(0, 5)]);
        assert!(!columns.contains_key("^beta alpha"));
        assert!(!columns.contains_key("omitted"));
        Ok(())
    }

    #[test]
    fn count_pages_once_across_fields_and_keep_small_cohorts() -> Result<()> {
        let mut census = Census::default();
        for id in 1..=4 {
            census.record(id, &Document {
                title: "Green".into(), text: format!("green green القاهرة {id}"),
                url: "https://example.test/green".into(), ..Document::default()
            })?;
        }
        let v = census.select();
        assert_eq!(v.df("green"), 4);
        assert!(v.contains("القاهرة"));
        assert_eq!(v.df("4"), 1);
        assert_eq!(v.df("unknown"), 0);
        Ok(())
    }

    #[test]
    fn script_reserve_and_global_head_are_deterministic() {
        let make = |reverse: bool| {
            let mut census = Census { documents: 1000, ..Census::default() };
            for i in 0..GLOBAL+SCRIPT {
                let j = if reverse { GLOBAL+SCRIPT-i-1 } else { i };
                census.words.insert(format!("item{j}").into_boxed_str(), (1, 50));
            }
            for (w, n) in [("garden", 500), ("Ζωή", 1), ("شجرة", 2), ("熊", 1)] {
                census.words.insert(w.into(), (1, n));
            }
            census.select()
        };
        let a = make(false);
        let b = make(true);
        assert_eq!(a.terms, b.terms);
        assert!(a.terms.len() <= GLOBAL + SCRIPT);
        for w in ["garden", "Ζωή", "شجرة", "熊"] { assert!(a.contains(w)); }
    }
}
