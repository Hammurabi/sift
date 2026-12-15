//! Ordinary Qwen4 BPE for counting, plus reversible web phrases for storage.
//! No model weights, normalization, special markers, downloads or global cache of input.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use flate2::read::ZlibDecoder;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    io::Read,
    sync::{atomic::{AtomicBool, Ordering}, OnceLock},
};

pub const VERSION: u8 = 1;
const BASE: usize = 248_044;
const EMPTY: u32 = u32::MAX;
static ENABLED: AtomicBool = AtomicBool::new(false);
pub fn configure(active: bool) {
    ENABLED.store(active, Ordering::Relaxed);
}
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

struct Dictionary {
    bytes: Vec<u8>,
    offsets: Vec<u32>,
    slots: Vec<u32>,
    phrases: HashMap<u32, Vec<(Vec<u32>, u32)>>,
    tables: usize,
    classes: usize,
}

fn dictionary() -> &'static Dictionary {
    static DICT: OnceLock<Dictionary> = OnceLock::new();
    DICT.get_or_init(|| Dictionary::load().expect("invalid bundled Qwen4 data"))
}

fn hash(s: &[u8]) -> usize {
    let h = s.iter().fold(2166136261u32, |v, b| (v ^ u32::from(*b)).wrapping_mul(16777619));
    (h ^ (h >> 16)) as usize
}

impl Dictionary {
    fn load() -> Result<Self> {
        let encoded = concat!(
            include_str!("../token-data/v1-00.b64"), include_str!("../token-data/v1-01.b64"),
            include_str!("../token-data/v1-02.b64"), include_str!("../token-data/v1-03.b64"),
            include_str!("../token-data/v1-04.b64"), include_str!("../token-data/v1-05.b64"),
            include_str!("../token-data/v1-06.b64"), include_str!("../token-data/v1-07.b64"),
        );
        let packed = STANDARD.decode(encoded.lines().collect::<String>())?;
        let mut bytes = Vec::with_capacity(3_952_368);
        ZlibDecoder::new(packed.as_slice()).take(4_000_000).read_to_end(&mut bytes)?;
        ensure!(bytes.len() == 3_952_368, "incomplete dictionary");
        let uint = |pos| u32::from_le_bytes(bytes[pos..pos+4].try_into().unwrap());
        let n = uint(4) as usize;
        ensure!(uint(0) as usize == BASE && (BASE..BASE+1024).contains(&n));
        let mut offsets = Vec::with_capacity(n+1);
        let mut p = 8;
        for _ in 0..n {
            offsets.push(p as u32);
            p += 1 + bytes[p] as usize;
        }
        offsets.push(p as u32);
        let mut phrases: HashMap<_, Vec<_>> = HashMap::new();
        for id in BASE..n {
            let len = bytes[p] as usize;
            p += 1;
            let ids: Vec<_> = (0..len).map(|i| uint(p+4*i)).collect();
            p += 4*len;
            phrases.entry(ids[0]).or_default().push((ids, id as u32));
        }
        for phrases in phrases.values_mut() {
            phrases.sort_by_key(|(words, _)| Reverse(words.len()));
        }
        let classes = p + 3*n;
        ensure!(classes + 0x110000 == bytes.len());
        let mut dict = Self { bytes, offsets, slots: vec![EMPTY; 1 << 19], phrases,
                              tables: p, classes };
        for id in 0..BASE {
            let mut pos = hash(dict.word(id)) & (dict.slots.len()-1);
            while dict.slots[pos] != EMPTY { pos = (pos+1) & (dict.slots.len()-1); }
            dict.slots[pos] = id as u32;
        }
        Ok(dict)
    }

    fn word(&self, id: usize) -> &[u8] {
        &self.bytes[self.offsets[id] as usize+1..self.offsets[id+1] as usize]
    }

    fn lookup(&self, part: &[u8]) -> Option<u32> {
        if part.len() > 128 { return None; }
        let mut pos = hash(part) & (self.slots.len()-1);
        loop {
            let id = self.slots[pos];
            if id == EMPTY { return None; }
            if self.word(id as usize) == part { return Some(id); }
            pos = (pos+1) & (self.slots.len()-1);
        }
    }

    // Equivalent to the seven alternatives in benchmarks/tokenizers.py.
    fn piece_len(&self, s: &str) -> usize {
        let class = |c:char| self.bytes[self.classes+c as usize];
        let newline = |c| matches!(c, '\r'|'\n');
        let word = |c| matches!(class(c), 1|2);
        let symbol = |c| class(c)==0;
        let mut chars = s.chars();
        let first = chars.next().unwrap();
        let second = chars.next();
        if first=='\'' {
            for ending in ["s","t","re","ve","m","ll","d"] {
                if s.as_bytes()[1..].get(..ending.len()).is_some_and(|b| b.eq_ignore_ascii_case(ending.as_bytes())) {
                    return 1+ending.len();
                }
            }
            if second==Some('ſ') { return 3; }
        }
        if word(first) || (!newline(first) && class(first)!=3 && second.is_some_and(word)) {
            let mut n=first.len_utf8();
            for c in s[n..].chars().take_while(|&c| word(c)) { n+=c.len_utf8(); }
            return n;
        }
        if class(first)==3 { return first.len_utf8(); }
        if symbol(first) || (first==' ' && second.is_some_and(symbol)) {
            let mut n=usize::from(first==' ');
            for c in s[n..].chars().take_while(|&c| symbol(c)) { n+=c.len_utf8(); }
            for c in s[n..].chars().take_while(|&c| newline(c)) { n+=c.len_utf8(); }
            return n;
        }
        let (mut n,mut last,mut line)=(0,0,0);
        for c in s.chars().take_while(|&c| class(c)==4) {
            last=n;
            n+=c.len_utf8();
            if newline(c) { line=n; }
        }
        if line>0 { line } else if n<s.len() && last>0 { last } else { n }
    }

    // Leftmost minimum rank. The heap has at most three insertions per
    // byte. Merging invalidates only its two neighboring edges.
    fn piece(&self, b:&[u8], out:&mut Vec<u32>) {
        if let Some(id)=self.lookup(b) { out.push(id); return; }
        let n=b.len();
        let mut next:Vec<usize>=(1..=n+1).collect();
        let mut prev:Vec<usize>=(0..=n).map(|i| i.wrapping_sub(1)).collect();
        let mut heap = BinaryHeap::new();
        let candidate = |i:usize, next:&[usize]| {
            let j=next[i];
            if j>=n { return None; }
            let end=next[j];
            self.lookup(&b[i..end]).map(|rank| Reverse((rank,i,j,end)))
        };
        for i in 0..n-1 {
            if let Some(edge)=candidate(i,&next) { heap.push(edge); }
        }
        while let Some(Reverse((_,i,j,end)))=heap.pop() {
            if next[i]!=j || next[j]!=end { continue; }
            next[j]=usize::MAX;
            next[i]=end;
            prev[end]=i;
            if i>0 {
                if let Some(edge)=candidate(prev[i],&next) { heap.push(edge); }
            }
            if let Some(edge)=candidate(i,&next) { heap.push(edge); }
        }
        let mut i=0;
        while i<n {
            out.push(self.lookup(&b[i..next[i]]).expect("missing byte symbol"));
            i=next[i];
        }
    }
}

/// Qwen4 ordinary text only. Chat templates and special IDs are caller policy.
pub fn base_encode(mut text: &str) -> Vec<u32> {
    let d=dictionary();
    let mut out=Vec::with_capacity(text.len()/4+8);
    while !text.is_empty() {
        let n=d.piece_len(text);
        debug_assert!(n>0);
        d.piece(&text.as_bytes()[..n],&mut out);
        text=&text[n..];
    }
    out
}

pub(crate) fn encode(text:&str) -> Vec<u32> {
    let d=dictionary();
    let mut out=base_encode(text);
    let (mut read,mut write)=(0,0);
    while read<out.len() {
        let id=out[read];
        let phrase=d.phrases.get(&id).and_then(|list| list.iter().find(|(p,_)| out[read..].starts_with(p)));
        let (n,id)=phrase.map_or((1,id), |(p,id)| (p.len(),*id));
        out[write]=id;
        read+=n;
        write+=1;
    }
    out.truncate(write);
    out
}

pub(crate) fn decode(ids:&[u32],expected:usize) -> Result<String> {
    let d=dictionary();
    let mut bytes=Vec::with_capacity(expected.min(1536));
    for &id in ids {
        ensure!((id as usize)<d.offsets.len()-1,"unknown storage token");
        bytes.extend_from_slice(d.word(id as usize));
        ensure!(bytes.len()<=expected,"storage token overflow");
    }
    ensure!(bytes.len()==expected,"short storage token stream");
    String::from_utf8(bytes).context("invalid display encoding")
}

pub(crate) fn lengths(lang:usize) -> &'static [u8] {
    let d=dictionary();
    let n=d.offsets.len()-1;
    let p=d.tables+lang*n;
    &d.bytes[p..p+n]
}

pub(crate) fn language(text:&str) -> usize {
    let mut arabic=0;
    let mut symbols=0;
    for c in text.chars() {
        match c {
            '\u{0600}'..='\u{06ff}'|'\u{0750}'..='\u{077f}'|'\u{08a0}'..='\u{08ff}'=>arabic+=1,
            '0'..='9'|'/'|':'|'='|'?'|'&'|'_'|'#'=>symbols+=1,
            _=>{}
        }
    }
    if arabic*6>text.len() {1} else if symbols*6>text.len() {2} else {0}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qwen4_vectors() {
        for (text, expected) in [
            ("the cat jumped across the fence.",vec![1719,7993,25174,3808,279,23873,13]),
            ("بحث علمي عن المياه في العراق",vec![152795,156015,14139,151383,177837,74631,160022]),
            ("中文 123.45",vec![99986,220,16,17,18,13,19,20]),
            ("we’ll go!\r\n  I've changed.",vec![868,4548,708,0,317,220,353,2908,5324,13]),
        ] {
            assert_eq!(base_encode(text),expected);
            assert_eq!(decode(&encode(text),text.len()).unwrap(),text);
        }
    }

    #[test]
    fn all_unicode_classes_and_repetitions() {
        for s in [" \n\u{3000}أهلا १२३ 知識 😊\u{301}", "\0", "\u{10ffff}", "", "can't",
                  &"a".repeat(10000), &" ".repeat(10000), "https://www.example.com/news/"] {
            assert_eq!(decode(&encode(s),s.len()).unwrap(),s);
        }
        assert!(encode("Read more about the research paper").iter().any(|&id| id>=BASE as u32));
        assert!(decode(&[u32::MAX],0).is_err());
    }
}
