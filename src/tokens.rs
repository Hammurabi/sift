//! Qwen4 token ids for storage: 248,044 vocabulary entries plus 120 web phrases.
//! Ids always turn back into exactly the bytes they came from.

use anyhow::{ensure, Context, Result};
use std::{cmp::Reverse, collections::{BinaryHeap, HashMap}};

const BASE: usize = 248_044;
const EMPTY: u32 = u32::MAX;

/// Layout of `bytes`: entry counts, length-prefixed words, phrases as id lists,
/// then one class per Unicode character.
pub struct Dictionary { pub bytes: Vec<u8>, at: Vec<u32>, slots: Vec<u32>, phrases: HashMap<u32, Vec<(Vec<u32>, u32)>>, classes: usize }

fn hash(s: &[u8]) -> usize {
    let h = s.iter().fold(2166136261u32, |v, b| (v ^ u32::from(*b)).wrapping_mul(16777619));
    (h ^ (h >> 16)) as usize
}

impl Dictionary {
    pub fn new(bytes: Vec<u8>) -> Result<Self> {
        let uint = |p: usize| bytes.get(p..p + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).context("short dictionary");
        let n = uint(4)? as usize;
        ensure!(uint(0)? as usize == BASE && (BASE..BASE + 1024).contains(&n), "wrong dictionary");
        let mut at = Vec::with_capacity(n + 1);
        let mut p = 8;
        for _ in 0..n { at.push(p as u32); p += 1 + *bytes.get(p).context("short dictionary")? as usize; }
        at.push(p as u32);
        let mut phrases: HashMap<u32, Vec<_>> = HashMap::new();
        for id in BASE..n {
            let len = *bytes.get(p).context("short dictionary")? as usize;
            let ids = (0..len).map(|i| uint(p + 1 + 4 * i)).collect::<Result<Vec<_>>>()?;
            p += 1 + 4 * len;
            phrases.entry(*ids.first().context("empty phrase")?).or_default().push((ids, id as u32));
        }
        for list in phrases.values_mut() { list.sort_by_key(|x| Reverse(x.0.len())); }
        ensure!(p + 0x110000 == bytes.len(), "wrong dictionary length");
        let mut d = Self { bytes, at, slots: vec![EMPTY; 1 << 19], phrases, classes: p };
        for id in 0..BASE {
            let mut i = hash(d.word(id as u32)) & (d.slots.len() - 1);
            while d.slots[i] != EMPTY { i = (i + 1) & (d.slots.len() - 1); }
            d.slots[i] = id as u32;
        }
        Ok(d)
    }

    pub fn len(&self) -> usize { self.at.len() - 1 }
    fn word(&self, id: u32) -> &[u8] { &self.bytes[self.at[id as usize] as usize + 1..self.at[id as usize + 1] as usize] }

    fn lookup(&self, part: &[u8]) -> Option<u32> {
        if part.len() > 128 { return None; }
        let mut i = hash(part) & (self.slots.len() - 1);
        loop {
            let id = self.slots[i];
            if id == EMPTY { return None; }
            if self.word(id) == part { return Some(id); }
            i = (i + 1) & (self.slots.len() - 1);
        }
    }

    /// Length of the next piece under Qwen4's own splitting rules.
    fn piece(&self, s: &str) -> usize {
        let class = |c: char| self.bytes[self.classes + c as usize];
        let newline = |c| matches!(c, '\r' | '\n');
        let word = |c| matches!(class(c), 1 | 2);
        let symbol = |c| class(c) == 0;
        let run = |from: usize, f: &dyn Fn(char) -> bool| from + s[from..].chars().take_while(|&c| f(c)).map(char::len_utf8).sum::<usize>();
        let mut chars = s.chars();
        let Some(first) = chars.next() else { return 0 };
        let second = chars.next();
        if first == '\'' {
            for end in ["s", "t", "re", "ve", "m", "ll", "d"] {
                if s.as_bytes()[1..].get(..end.len()).is_some_and(|b| b.eq_ignore_ascii_case(end.as_bytes())) { return 1 + end.len(); }
            }
            if second == Some('ſ') { return 3; }
        }
        if word(first) || !newline(first) && class(first) != 3 && second.is_some_and(word) { return run(first.len_utf8(), &word); }
        if class(first) == 3 { return first.len_utf8(); }
        if symbol(first) || first == ' ' && second.is_some_and(symbol) { return run(run(usize::from(first == ' '), &symbol), &newline); }
        let (mut n, mut last, mut line) = (0, 0, 0);
        for c in s.chars().take_while(|&c| class(c) == 4) {
            last = n;
            n += c.len_utf8();
            if newline(c) { line = n; }
        }
        if line > 0 { line } else if n < s.len() && last > 0 { last } else { n.max(first.len_utf8()) }
    }

    /// Merge the pair with the lowest id first, as the original tokenizer does.
    fn merge(&self, b: &[u8], out: &mut Vec<u32>) {
        if let Some(id) = self.lookup(b) { out.push(id); return; }
        let n = b.len();
        let mut next: Vec<usize> = (1..=n + 1).collect();
        let mut prev: Vec<usize> = (0..=n).map(|i| i.wrapping_sub(1)).collect();
        let mut heap = BinaryHeap::new();
        let pair = |i: usize, next: &[usize]| {
            let j = next[i];
            if j >= n { return None; }
            self.lookup(&b[i..next[j]]).map(|rank| Reverse((rank, i, j, next[j])))
        };
        for i in 0..n - 1 { heap.extend(pair(i, &next)); }
        while let Some(Reverse((_, i, j, end))) = heap.pop() {
            if next[i] != j || next[j] != end { continue; }
            next[j] = usize::MAX;
            next[i] = end;
            prev[end] = i;
            if i > 0 { heap.extend(pair(prev[i], &next)); }
            heap.extend(pair(i, &next));
        }
        let mut i = 0;
        while i < n { out.push(self.lookup(&b[i..next[i]]).expect("every byte has an id")); i = next[i]; }
    }

    pub fn encode(&self, mut text: &str, out: &mut Vec<u32>) {
        let mut ids = Vec::with_capacity(text.len() / 4 + 8);
        while !text.is_empty() {
            let n = self.piece(text);
            self.merge(&text.as_bytes()[..n], &mut ids);
            text = &text[n..];
        }
        let mut i = 0;
        while i < ids.len() {
            let phrase = self.phrases.get(&ids[i]).and_then(|l| l.iter().find(|x| ids[i..].starts_with(&x.0)));
            let (n, id) = phrase.map_or((1, ids[i]), |x| (x.0.len(), x.1));
            out.push(id);
            i += n;
        }
    }

    pub fn decode(&self, ids: &[u32]) -> Result<String> {
        let mut b = Vec::with_capacity(ids.len() * 5);
        for &i in ids { b.extend_from_slice(self.word(i)); }
        String::from_utf8(b).context("damaged page text")
    }
}

#[cfg(test)]
mod tests {
    use crate::squeeze::model;

    #[test]
    fn ids_match_qwen4_and_turn_back_into_text() {
        let d = &model().words;
        let ids = |s: &str| { let mut v = vec![]; d.encode(s, &mut v); assert_eq!(d.decode(&v).unwrap(), s); v };
        assert_eq!(ids("the cat jumped across the fence."), [1719, 7993, 25174, 3808, 279, 23873, 13]);
        // The last id is one of the added phrases.
        assert_eq!(ids("بحث علمي عن المياه في العراق"), [152795, 156015, 14139, 151383, 177837, 248138]);
        assert_eq!(ids("中文 123.45"), [99986, 220, 16, 17, 18, 13, 19, 20]);
        assert_eq!(ids("we’ll go!\r\n  I've changed."), [868, 4548, 708, 0, 317, 220, 353, 2908, 5324, 13]);
        for s in ["", "\0", "\u{10ffff}", " \n\u{3000}أهلا १२३ 知識 😊\u{301}", "can't", "'ſ", &"a".repeat(10_000), &" ".repeat(10_000)] { ids(s); }
    }
}
