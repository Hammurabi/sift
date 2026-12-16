//! Complete unicode61 postings held exclusively by a live reader.
//! Construction uses one link per occurrence, with field restarts and
//! sparse document hints as in the 0.22a encoder. Only a packed vocabulary,
//! spelling bytes and the original adaptive gap streams survive the build.
//! Nothing here accepts a path or writes an auxiliary file.
use super::Doc;
use crate::{posting::{self, Posting}, tokenize};
#[cfg(test)]
use crate::store::Document;
use std::borrow::Cow;
use anyhow::{ensure, Result};
use std::collections::{hash_map::{Entry, RandomState}, HashMap};
use std::hash::BuildHasher;
use std::mem::size_of;

const FIELD: u32 = 30;
const STRIDE: usize = 64;
const END: u32 = u32::MAX;
const MAX_DOCS: usize = 1 << 16;
const MAX_TOKENS: usize = 1 << 24;
const MAX_WORDS: usize = 2_000_000;
const GROUP: usize = 12;

/// The low bits address the concatenated spelling and posting bytes.
/// The remaining high bits reject most misses before touching that buffer.
/// Every successful lookup still compares the complete spelling.
pub(super) struct Index {
    hash: RandomState,
    buckets: Box<[u32]>,
    slots: Box<[u32]>,
    address: u32,
    data: Box<[u8]>,
    docs: usize,
}

impl Index {
    // Recreate the body across the prefix boundary with no position gap.
    // The suffix already contains the canonical spellings, including
    // SQLite's length cap. Never feed it back through the tokenizer.
    pub(super) fn restore(docs: &[Doc], tails: &[Vec<u8>]) -> Result<(Self, Vec<u32>)> {
        ensure!(docs.len() == tails.len(), "positional prefix/suffix count mismatch");
        Self::assemble(docs.iter().zip(tails).map(|(d,tail)| {
            (d.display.as_str(), d.title.as_str(), d.url.as_str(), tail.as_slice())
        }))
    }

    #[cfg(test)]
    pub(super) fn build(docs: &[Document]) -> Result<(Self, Vec<u32>)> {
        Self::assemble(docs.iter().map(|d| {
            (d.text.as_str(), d.title.as_str(), d.url.as_str(), &[][..])
        }))
    }

    fn assemble<'a>(docs: impl ExactSizeIterator<Item=(&'a str,&'a str,&'a str,&'a [u8])>)
        -> Result<(Self, Vec<u32>)>
    {
        let n = docs.len();
        ensure!(n > 0, "empty positional shard");
        ensure!(n <= MAX_DOCS, "split large positional shard");
        // The suffix is contiguous and lives through the entire build.
        // Borrow it instead of allocating one String per occurrence.
        let mut chains = HashMap::<Cow<'a,str>, (u32, u32)>::new();
        let mut next = Vec::<u32>::new();
        let mut starts = Vec::with_capacity(n);
        let mut lens = Vec::with_capacity(n);
        let mut hints = Vec::<u16>::new();
        for (doc, (display,title,url,tail)) in docs.enumerate() {
            let mut fields = [0u32; 3];
            for (f, text) in [display, title, url].into_iter().enumerate() {
                fields[f] = next.len() as u32;
                let words = tokenize::stream_words(text)?;
                ensure!(words.len() <= MAX_TOKENS - next.len(), "split large positional tape");
                let remaining = MAX_TOKENS - next.len() - words.len();
                let mut add = |word: Cow<'a,str>| {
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
                };
                for word in words { add(Cow::Owned(word)); }
                if f==0 && !tail.is_empty() {
                    let suffix = std::str::from_utf8(tail)?;
                    // The final scalar of a clipped 32 KiB SQLite token
                    // can require up to three UTF-8 continuation bytes.
                    for (i,word) in suffix.split(' ').enumerate() {
                        ensure!(i < remaining, "split large positional tape");
                        ensure!(!word.is_empty() && word.len() <= 32771 && !word.as_bytes().contains(&0),
                                "invalid compact positional word");
                        add(Cow::Borrowed(word));
                    }
                }
                ensure!(chains.len() <= MAX_WORDS, "split large positional vocabulary");
            }
            let length = next.len() as u32 - fields[0];
            ensure!(length > 0, "empty positional document");
            lens.push(length);
            starts.push(fields);
            // The first document in each 64-token block is sufficient.
            // From there every offset needs at most 63 forward steps.
            hints.resize(next.len().div_ceil(STRIDE), doc as u16);
        }

        // Sorting by the upper hash bits makes each bucket a contiguous
        // run. Low bits are independent rejection tags in the slot array.
        let hash = RandomState::new();
        let count = chains.len().div_ceil(GROUP).next_power_of_two();
        let mut names = chains.into_iter().map(|(word, (head, _))| {
            (hash.hash_one(&*word), word, head)
        }).collect::<Vec<_>>();
        names.sort_unstable_by_key(|row| row.0);
        let mut buckets = vec![0u32; count + 1];
        let mut slots = Vec::<u32>::with_capacity(names.len()+1);
        let mut data = Vec::with_capacity(next.len());
        // Retain the largest per-document scratch vectors for the next
        // term. Singleton terms dominate the long tail of a web capture.
        let mut rows = Vec::<Posting>::new();
        for (key, word, first) in &names {
            let mut at = *first;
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
                // Coincident boundaries are empty fields. Selecting the
                // last matching start never joins a body to its title.
                while at < end {
                    let f = usize::from(at >= bounds[1]) + usize::from(at >= bounds[2]);
                    row.positions.push(((f as u32) << FIELD) | (at - bounds[f]));
                    at = next[at as usize];
                }
            }
            let raw = posting::encode_ordered(&rows[..used], &lens)?;
            ensure!(!word.is_empty() && !word.as_bytes().contains(&0), "invalid positional spelling");
            ensure!(data.len() as u64 + word.len() as u64 + 1 + raw.len() as u64 <= u32::MAX as u64,
                    "split large positional payload");
            buckets[Self::bucket(*key, count) + 1] += 1;
            slots.push(data.len() as u32);
            data.extend_from_slice(word.as_bytes());
            data.push(0);
            data.extend_from_slice(&raw);
        }
        slots.push(data.len() as u32);
        let address = u32::MAX >> (data.len() as u32).leading_zeros();
        for (slot, (key, _, _)) in slots.iter_mut().zip(names) {
            *slot |= key as u32 & !address;
        }
        for i in 1..buckets.len() {
            let previous = buckets[i-1];
            buckets[i] += previous;
        }
        Ok((Self {
            hash,
            buckets: buckets.into_boxed_slice(),
            slots: slots.into_boxed_slice(),
            address,
            data: data.into_boxed_slice(),
            docs: n,
        }, lens))
    }

    #[inline]
    fn bucket(key: u64, count: usize) -> usize {
        ((key as u128 * count as u128) >> 64) as usize
    }

    #[inline]
    fn get(&self, term: &str) -> Option<&[u8]> {
        // NUL is the unique spelling delimiter. Reject arbitrary callers
        // trying to use posting bytes as a suffix of the lookup key.
        let spelling = term.as_bytes();
        if spelling.is_empty() || spelling.contains(&0) { return None; }
        let hash = self.hash.hash_one(term);
        let bucket = Self::bucket(hash, self.buckets.len()-1);
        let start = self.buckets[bucket] as usize;
        let end = self.buckets[bucket+1] as usize;
        for i in start..end {
            let slot = self.slots[i];
            if (slot ^ hash as u32) & !self.address != 0 { continue; }
            let lo = (slot & self.address) as usize;
            let hi = (self.slots[i+1] & self.address) as usize;
            let row = &self.data[lo..hi];
            if row.get(spelling.len()) == Some(&0) && row.starts_with(spelling) {
                return Some(&row[spelling.len()+1..]);
            }
        }
        None
    }

    pub(super) fn length(&self, term: &str) -> usize {
        self.get(term).map_or(0, |raw| raw.len())
    }

    pub(super) fn lookup(&self, term: &str, lens: &[u32]) -> Result<Vec<(u32, Vec<u32>)>> {
        ensure!(lens.len() == self.docs, "positional shard length mismatch");
        let Some(raw) = self.get(term) else { return Ok(Vec::new()); };
        let posts = posting::decode(raw, self.docs)?;
        Ok(posts.into_iter().map(|p| (p.doc, p.positions)).collect())
    }

    pub(super) fn frequencies(&self, term: &str, lens: &[u32], field: Option<u32>)
        -> Result<Vec<(u32, u32)>>
    {
        ensure!(lens.len() == self.docs && field.is_none_or(|f| f < 3),
                "invalid positional frequency request");
        let Some(raw) = self.get(term) else { return Ok(Vec::new()); };
        posting::frequencies(raw, self.docs, field)
    }

    pub(super) fn bytes(&self) -> usize {
        size_of::<Self>() + 4 * (self.buckets.len() + self.slots.len()) + self.data.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn recovered_suffix_matches_full_input_in_each_field() -> Result<()> {
        let source = [
            Document { text: "Café école école الشرق and café".into(),
                title: "École plus".into(), url: "https://host/cafe".into(), ..Document::default() },
            Document { text: "alpha alpha".into(), url: "alpha".into(), ..Document::default() },
            Document { text: "untouched text".into(), title: "text".into(), ..Document::default() },
        ];
        let mut docs = Vec::new();
        let mut tails = Vec::new();
        for (d, display) in source.iter().zip(["Café école", "", "untouched text"]) {
            let words = tokenize::stream_words(&d.text)?;
            let lead = tokenize::stream_words(display)?;
            assert!(words.starts_with(&lead));
            tails.push(words[lead.len()..].join(" ").into_bytes());
            docs.push(Doc {display:display.into(),title:d.title.clone(),url:d.url.clone(),
                ..Doc::default()});
        }
        let (original, lengths) = Index::build(&source)?;
        let (restored, recovered) = Index::restore(&docs, &tails)?;
        assert_eq!(lengths, recovered);
        for word in ["cafe","ecole","الشرق","and","plus","https","host","alpha","untouched","text"] {
            assert_eq!(original.lookup(word, &lengths)?, restored.lookup(word, &recovered)?);
            for field in [None,Some(0),Some(1),Some(2)] {
                assert_eq!(original.frequencies(word, &lengths,field)?,
                           restored.frequencies(word, &recovered,field)?);
            }
        }
        assert_eq!(restored.lookup("ecole", &recovered)?, vec![(0, vec![1,2,1 << FIELD])]);
        assert_eq!(restored.lookup("alpha", &recovered)?, vec![(1, vec![0,1,2 << FIELD])]);
        Ok(())
    }

    #[test]
    fn malformed_suffix_is_rejected() {
        let docs = [Doc {display:"alpha".into(), ..Doc::default()}];
        assert!(Index::restore(&docs, &[]).is_err());
        for invalid in [b" a".to_vec(), b"a ".to_vec(), b"a  b".to_vec(),
                        b"a\0b".to_vec(), vec![0xff], vec![b'x';32772]] {
            assert!(Index::restore(&docs, &[invalid]).is_err());
        }
    }

    #[test]
    fn exact_field_positions_and_weighted_frequencies() -> Result<()> {
        let docs = [
            Document { text: "alpha alpha alpha beta".into(), title: "alpha alpha beta".into(),
                       url: "alpha/beta".into(), ..Document::default() },
            Document { url: "alpha/beta".into(), ..Document::default() },
            Document { text: "alpha".into(), title: "beta".into(), ..Document::default() },
        ];
        let (index, lens) = Index::build(&docs)?;
        assert_eq!(lens, [9, 2, 2]);
        assert_eq!(index.lookup("alpha", &lens)?, vec![
            (0, vec![0,1,2,1<<30,(1<<30)+1,2<<30]), (1, vec![2<<30]), (2, vec![0]),
        ]);
        assert_eq!(index.frequencies("alpha", &lens, None)?, [(0,67),(1,2),(2,5)]);
        assert_eq!(index.frequencies("alpha", &lens, Some(1))?, [(0,50)]);
        assert_eq!(index.frequencies("alpha", &lens, Some(2))?, [(0,2),(1,2)]);
        assert_eq!(index.frequencies("alpha", &lens, Some(0))?, [(0,15),(2,5)]);
        assert!(index.lookup("alpha", &lens[..2]).is_err());
        assert!(index.frequencies("alpha", &lens, Some(3)).is_err());
        Ok(())
    }

    #[test]
    fn reject_tag_collisions_by_exact_spelling() -> Result<()> {
        let docs = [Document { text: "café cafes cat café ca catfish".into(), ..Document::default() }];
        let (mut index, lens) = Index::build(&docs)?;
        assert_eq!(index.buckets.len(), 2);
        // Keep only addresses so all present and absent words have the
        // same tag, even on a new process with a different hash seed.
        for slot in &mut index.slots { *slot &= index.address; }
        index.address = u32::MAX;
        for miss in ["", "c", "caf", "cafez", "fish", "cat\0", "catf"] {
            assert_eq!(index.length(miss), 0);
            assert!(index.lookup(miss, &lens)?.is_empty());
        }
        assert_eq!(index.lookup("cafe", &lens)?, [(0,vec![0,3])]);
        assert_eq!(index.lookup("cafes", &lens)?, [(0,vec![1])]);
        assert_eq!(index.lookup("ca", &lens)?, [(0,vec![4])]);
        assert_eq!(index.lookup("catfish", &lens)?, [(0,vec![5])]);
        Ok(())
    }

    #[test]
    fn dense_and_sparse_lists_across_full_range() -> Result<()> {
        let rare = "x".repeat(1500);
        let mut docs = (0..4096).map(|i| Document {
            title: "جامعة بغداد".into(), url: format!("host/{i}"),
            text: "word ".repeat(i%93), ..Document::default()
        }).collect::<Vec<_>>();
        docs[777].text.push_str(&rare);
        let (index,lens) = Index::build(&docs)?;
        assert!(index.bytes() > index.length("word"));
        assert_eq!(index.lookup(&rare, &lens)?, [(777,vec![777%93])]);
        assert_eq!(index.frequencies("جامعة", &lens, None)?.len(), docs.len());
        let positions = index.lookup("word", &lens)?;
        let weights = index.frequencies("word", &lens, None)?;
        assert_eq!(positions.len(), docs.len()-docs.len().div_ceil(93));
        assert_eq!(positions.len(), weights.len());
        for ((doc, offsets), weight) in positions.into_iter().zip(weights) {
            assert_eq!(offsets, (0..doc%93).collect::<Vec<_>>());
            assert_eq!(weight, (doc, (doc%93)*5));
        }
        for i in 0..docs.len() {
            assert_eq!(index.lookup(&i.to_string(), &lens)?, [(i as u32,vec![(2<<30)+1])]);
        }
        Ok(())
    }
}
