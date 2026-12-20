//! Lossless page codec.
//!
//! A page becomes Qwen4 token ids. Each id is a path through a Shannon-Fano
//! tree whose halves hold tokens used in similar places. Every step on a path
//! is arithmetic coded with a probability mixed from fixed statistics of the
//! preceding tokens and from what this page itself has shown so far.
//! All arithmetic is on integers, so every machine decodes the same text.

use crate::tokens::Dictionary;
use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;
use std::{borrow::Cow, sync::OnceLock};

/// Type, heading and text of every passage, in page order.
pub type Part = (u64, String, String);
pub type Parts = Vec<Part>;

pub const LEAF: u32 = 1 << 31;
pub const STATIC: usize = 6;
pub const LOCAL: usize = 4;
pub const STATES: usize = 1 + STATIC + LOCAL + 1;
pub const INPUTS: usize = STATES;
pub const SETS: usize = 3;
pub const CHOICES: usize = 1024;
pub const LIMIT: i32 = 2815;
const WAYS: usize = 8;
const MATCH: usize = 1 + STATIC + LOCAL;
const LONGEST: usize = 1 << 21;
const PLAIN: u8 = 255;
const SPLIT: u8 = 254;
/// Text bytes after which a long page continues in a new piece, so that a
/// search never has to read far to show one passage.
const PIECE: usize = 16_000;
pub const LANGS: [&str; 31] = ["en", "ar", "fr", "de", "es", "it", "pt", "ru", "zh", "ja", "ko", "tr", "fa", "nl", "pl", "sv", "no", "da", "fi", "cs", "el", "he", "hu", "id",
    "ro", "uk", "vi", "hi", "ku", "ckb", "ur"];

#[derive(Clone)]
pub struct Tree { pub child: Vec<[u32; 2]>, pub group: Vec<u32>, at: Vec<u32>, path: Vec<u32> }

impl Tree {
    pub fn new(child: Vec<[u32; 2]>, symbols: usize) -> Result<Self> {
        let mut paths = vec![vec![]; symbols];
        let mut group = vec![0; child.len()];
        // Node, steps to it, then its three-level subtree and position in that:
        // 0 for the root, 1 and 2 below it, 3 to 6 below those.
        let mut todo = vec![(0u32, vec![], 0u32, 0u32)];
        let mut seen = 0;
        while let Some((n, steps, root, slot)) = todo.pop() {
            seen += 1;
            ensure!(seen <= child.len() && steps.len() < 64, "damaged page model");
            group[n as usize] = root << 3 | slot;
            for (bit, &c) in child[n as usize].iter().enumerate() {
                let mut steps: Vec<u32> = steps.clone();
                steps.push(n << 1 | bit as u32);
                if c & LEAF != 0 { *paths.get_mut((c ^ LEAF) as usize).context("damaged page model")? = steps; continue; }
                ensure!((c as usize) < child.len(), "damaged page model");
                todo.push(if slot > 2 { (c, steps, c, 0) } else { (c, steps, root, slot * 2 + 1 + bit as u32) });
            }
        }
        ensure!(paths.iter().all(|p| !p.is_empty()), "damaged page model");
        let (mut at, mut path) = (vec![0], vec![]);
        for p in paths { path.extend(p); at.push(path.len() as u32); }
        Ok(Self { child, group, at, path })
    }
    /// Steps to a symbol, each as node * 2 + direction.
    #[inline] pub fn of(&self, s: u32) -> &[u32] { &self.path[self.at[s as usize] as usize..self.at[s as usize + 1] as usize] }
}

#[inline] pub fn fold(a: u64, b: u64) -> u64 { let x = (a ^ b).wrapping_mul(0x9E37_79B9_7F4A_7C15); x ^ (x >> 29) }
#[inline] fn scramble(x: u64) -> u64 { let x = x.wrapping_mul(0xD6E8_FEB8_6659_FD93); (x ^ (x >> 32)).wrapping_mul(0xD6E8_FEB8_6659_FD93) }
const SLOT: [u64; 8] = [0, 0x1a35, 0x0e6b, 0x175c, 0x05d2, 0x1c8f, 0x0b19, 0];
/// High bits pick a cache line shared by one subtree, low bits a place in it.
#[inline] pub fn key(context: u64, group: u32) -> u64 {
    let h = scramble(context ^ ((group >> 3) as u64) << 20);
    h & !0xffff | (h ^ SLOT[(group & 7) as usize]) & 0x1fff | ((group & 7) as u64) << 13
}

/// What the fixed statistics look at: language, the last one to four symbols,
/// and the two symbols before the last.
pub fn contexts(past: &[u32], lang: u8) -> [u64; STATIC] {
    let g = |i: usize| if past.len() >= i { past[past.len() - i] as u64 + 1 } else { 0 };
    let (a, b, c, d) = (g(1), g(2), g(3), g(4));
    [fold(lang as u64, 77), fold(a, 1), fold(fold(a, 2), b), fold(fold(fold(a, 3), b), c), fold(fold(fold(fold(a, 4), b), c), d), fold(fold(b, 5), c)]
}

#[repr(C, align(16))] #[derive(Clone, Copy, Default)] pub struct Row(pub [u16; WAYS]);

pub struct Model {
    pub words: Dictionary, pub tree: Tree,
    /// Probability of each step without any context, then with one, as small codes.
    pub base: Vec<u8>, pub rows: Cow<'static, [Row]>,
    /// What each code has meant in practice, per input.
    pub maps: [[i16; 64]; STATES],
    pub weights: Vec<[i32; INPUTS]>, pub squash: Vec<u16>, pub rate: i32,
}

#[repr(align(64))] struct Aligned<T: ?Sized>(T);
static FILE: &Aligned<[u8]> = &Aligned(*include_bytes!("../model/pages.sqz"));

/// The model inside this program. Its fingerprint marks every data folder,
/// because text can only be read back with the model that wrote it.
pub fn model() -> &'static Model {
    static M: OnceLock<Model> = OnceLock::new();
    M.get_or_init(|| Model::load(&FILE.0).expect("the built-in page model is damaged"))
}
pub fn fingerprint() -> String {
    use sha2::{Digest, Sha256};
    static F: OnceLock<String> = OnceLock::new();
    F.get_or_init(|| Sha256::digest(&FILE.0)[..8].iter().map(|b| format!("{b:02x}")).collect()).clone()
}

/// One short text, such as an address.
pub fn pack_line(s: &str) -> Vec<u8> { model().pack(&vec![(0, String::new(), s.to_owned())], "") }
pub fn unpack_line(b: &[u8]) -> Result<String> { Ok(model().pick(b, &[0])?.pop().context("empty record")?.2) }

impl Model {
    /// "SQZ1", packed length, full length, row count, packed header, padding, rows.
    pub fn load(file: &'static [u8]) -> Result<Self> {
        let uint = |b: &[u8], p: usize| b.get(p..p + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize).context("short page model");
        ensure!(file.starts_with(b"SQZ1"), "not a page model");
        let (packed, full, rows) = (uint(file, 4)?, uint(file, 8)?, uint(file, 12)?);
        let head = zstd::bulk::decompress(file.get(16..16 + packed).context("short page model")?, full)?;
        let mut p = 0;
        let mut take = |n: usize| -> Result<&[u8]> { let b = head.get(p..p + n).context("short page model")?; p += n; Ok(b) };
        let n = uint(take(4)?, 0)?;
        let words = Dictionary::new(take(n)?.to_vec())?;
        let nodes = uint(take(4)?, 0)?;
        let child = take(nodes * 8)?.chunks_exact(8).map(|b| [uint(b, 0).unwrap() as u32, uint(b, 4).unwrap() as u32]).collect();
        let base = take(nodes)?.to_vec();
        let mut maps = [[0; 64]; STATES];
        for m in &mut maps { for (x, b) in m.iter_mut().zip(take(128)?.chunks_exact(2)) { *x = i16::from_le_bytes([b[0], b[1]]); } }
        let weights = take(SETS * CHOICES * INPUTS * 4)?.chunks_exact(INPUTS * 4).map(|w| std::array::from_fn(|i| uint(w, i * 4).unwrap() as u32 as i32)).collect();
        let squash = take((2 * LIMIT as usize + 1) * 2)?.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        let rate = uint(take(4)?, 0)? as i32;
        ensure!(p == head.len() && base.iter().all(|b| *b < 64), "damaged page model");
        let table = file.get((16 + packed).next_multiple_of(64)..).context("short page model")?;
        ensure!(table.len() == rows * 16 && rows >= 4, "damaged page model");
        // SAFETY: any bytes are valid u16 values, and Row is plain data without padding.
        let (before, table, after) = unsafe { table.align_to::<Row>() };
        ensure!(before.is_empty() && after.is_empty(), "misaligned page model");
        let tree = Tree::new(child, words.len() + CONTROLS)?;
        Ok(Self { words, tree, base, rows: Cow::Borrowed(table), maps, weights, squash, rate })
    }

    #[inline] pub fn place(&self, k: u64) -> (usize, u16) {
        (((k >> 32) * (self.rows.len() as u64 >> 2) >> 32) as usize * 4 + (k >> 10 & 3) as usize, (k & 1023) as u16)
    }

    /// The stored code, or zero for a context never worth storing.
    #[inline(always)] fn find(&self, k: u64) -> u8 {
        let (r, check) = self.place(k);
        let mut out = 0u16;
        for x in self.rows[r].0 { out |= ((x >> 6 == check) as u16).wrapping_neg() & x & 63; }
        out as u8
    }

    fn heading(&self) -> u32 { self.words.len() as u32 }
    fn kind(&self) -> u32 { self.heading() + 1 }
    pub fn end(&self) -> u32 { self.kind() + 8 }

    /// Token ids with marks for a new heading, a passage of each type, and the end.
    pub fn symbols(&self, parts: &[Part]) -> Vec<u32> {
        let mut out = Vec::new();
        let mut heading = "";
        for (k, h, t) in parts {
            if h != heading { out.push(self.heading()); self.words.encode(h, &mut out); heading = h; }
            out.push(self.kind() + (*k as u32).min(7));
            self.words.encode(t, &mut out);
        }
        out.push(self.end());
        out
    }

    fn parts(&self, s: &[u32]) -> Result<Parts> {
        let mut out: Parts = Vec::new();
        let (mut heading, mut i) = (String::new(), 0);
        while i < s.len() && s[i] != self.end() {
            let mark = s[i];
            i += 1;
            let from = i;
            while i < s.len() && s[i] < self.heading() { i += 1; }
            let text = self.words.decode(&s[from..i])?;
            if mark == self.heading() { heading = text; } else if mark >= self.kind() { out.push(((mark - self.kind()) as u64, heading.clone(), text)); } else { bail!("damaged page text"); }
        }
        Ok(out)
    }

    /// Pack a page. Long pages become pieces that can be read on their own.
    pub fn pack(&self, parts: &Parts, lang: &str) -> Vec<u8> {
        let mut pieces = vec![];
        let (mut from, mut size) = (0, 0);
        for (i, p) in parts.iter().enumerate() {
            if i > from && size + p.2.len() > PIECE { pieces.push(&parts[from..i]); (from, size) = (i, 0); }
            size += p.2.len();
        }
        pieces.push(&parts[from..]);
        let packed: Vec<Vec<u8>> = pieces.par_iter().map(|p| self.pack_piece(p, lang)).collect();
        if packed.len() == 1 && packed[0][0] != SPLIT { return packed.into_iter().next().unwrap(); }
        let mut out = vec![SPLIT];
        out.extend((packed.len() as u16).to_le_bytes());
        for (p, b) in pieces.iter().zip(&packed) { out.extend((p.len() as u16).to_le_bytes()); out.extend(&(b.len() as u32).to_le_bytes()[..3]); }
        out.extend(packed.into_iter().flatten());
        out
    }

    /// The result is read back once, so a piece that would not survive is kept
    /// with plain compression instead.
    fn pack_piece(&self, parts: &[Part], lang: &str) -> Vec<u8> {
        let s = self.symbols(parts);
        if s.len() < LONGEST {
            let packed = self.encode(&s, lang);
            if packed[0] != PLAIN && self.decode(&packed, usize::MAX).ok().as_ref() == Some(&s) && self.parts(&s).is_ok_and(|p| p == parts) { return packed; }
        }
        let mut out = vec![PLAIN];
        out.extend(zstd::bulk::compress(&serde_json::to_vec(parts).expect("text is valid JSON"), 19).expect("compress in memory"));
        out
    }

    /// First passage, end and bytes of every piece.
    fn pieces<'a>(&self, data: &'a [u8]) -> Result<Vec<(usize, usize, &'a [u8])>> {
        if data.first() != Some(&SPLIT) { return Ok(vec![(0, usize::MAX, data)]); }
        let n = u16::from_le_bytes(data.get(1..3).context("short page record")?.try_into()?) as usize;
        let (mut at, mut from) = (3 + n * 5, 0);
        data.get(3..at).context("short page record")?.chunks_exact(5).map(|b| {
            let (count, len) = (u16::from_le_bytes([b[0], b[1]]) as usize, u32::from_le_bytes([b[2], b[3], b[4], 0]) as usize);
            let piece = (from, from + count, data.get(at..at + len).context("short page record")?);
            (at, from) = (at + len, from + count);
            Ok(piece)
        }).collect()
    }

    /// Read back the whole page.
    pub fn unpack(&self, data: &[u8]) -> Result<Parts> {
        Ok(self.pieces(data)?.into_par_iter().map(|p| self.unpack_piece(p.2, usize::MAX)).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect())
    }

    /// Read back single passages, given in rising order. Missing ones are left out.
    pub fn pick(&self, data: &[u8], want: &[usize]) -> Result<Parts> {
        let pieces = self.pieces(data)?;
        Ok(pieces.into_par_iter().map(|(from, to, b)| {
            let here: Vec<usize> = want.iter().filter(|&&w| w >= from && w < to).map(|w| w - from).collect();
            let Some(last) = here.iter().max() else { return Ok(vec![]) };
            let parts = self.unpack_piece(b, last + 1)?;
            Ok(here.iter().filter_map(|&i| parts.get(i).cloned()).collect())
        }).collect::<Result<Vec<Parts>>>()?.into_iter().flatten().collect())
    }

    /// Read back the first `count` passages of a piece.
    fn unpack_piece(&self, data: &[u8], count: usize) -> Result<Parts> {
        if data.first() == Some(&PLAIN) {
            let mut parts: Parts = serde_json::from_reader(zstd::stream::read::Decoder::new(&data[1..])?)?;
            parts.truncate(count);
            return Ok(parts);
        }
        let mut parts = self.parts(&self.decode(data, count)?)?;
        parts.truncate(count);
        Ok(parts)
    }

    fn encode(&self, s: &[u32], lang: &str) -> Vec<u8> {
        let mut out = vec![header(lang, s.len())];
        let mut run = Run::new(self, out[0]);
        let (mut lo, mut hi) = (0u32, u32::MAX);
        run.drive(s, |r, bit| {
            let mid = lo + ((hi - lo) as u64 * r.p as u64 >> 16) as u32;
            if bit == 1 { hi = mid } else { lo = mid + 1 }
            while (lo ^ hi) >> 24 == 0 { out.push((hi >> 24) as u8); lo <<= 8; hi = hi << 8 | 255; }
        });
        // The shortest ending inside the final interval. Missing bytes read as zero.
        for n in 1..=4 {
            let v = hi & u32::MAX << (32 - 8 * n);
            if v >= lo { out.extend(&v.to_be_bytes()[..n as usize]); break; }
        }
        while out.len() > 1 && out.last() == Some(&0) { out.pop(); }
        out
    }

    fn decode(&self, data: &[u8], passages: usize) -> Result<Vec<u32>> {
        let head = *data.first().context("empty page text")?;
        let mut run = Run::new(self, head);
        let mut input = data[1..].iter().copied().chain(std::iter::repeat(0));
        let mut next = || input.next().unwrap_or(0) as u32;
        let mut x = (0..4).fold(0, |x, _| x << 8 | next());
        let (mut lo, mut hi) = (0u32, u32::MAX);
        // The size class bounds the length, so damage cannot cause endless reading.
        let limit = if head & 7 == 7 { LONGEST } else { (1 << (14 + (head & 7))) / 96 };
        let mut seen = 0;
        loop {
            let mut n = 0;
            let s = loop {
                let mid = lo + ((hi - lo) as u64 * run.predict(n) as u64 >> 16) as u32;
                let bit = (x <= mid) as u32;
                if bit == 1 { hi = mid } else { lo = mid + 1 }
                while (lo ^ hi) >> 24 == 0 { lo <<= 8; hi = hi << 8 | 255; x = x << 8 | next(); }
                run.update(bit);
                n = self.tree.child[n as usize][bit as usize];
                if n & LEAF != 0 { break n ^ LEAF; }
            };
            run.push(s);
            if s >= self.heading() { if s == self.end() || seen == passages { return Ok(run.past); } if s >= self.kind() { seen += 1; } }
            ensure!(run.past.len() < limit, "damaged page text");
        }
    }
}

const CONTROLS: usize = 10;

pub fn header(lang: &str, symbols: usize) -> u8 {
    let l = LANGS.iter().position(|x| *x == lang).map_or(0, |i| i + 1) as u8;
    let size = (symbols * 96).next_power_of_two().trailing_zeros().clamp(14, 21) - 14;
    l << 3 | size as u8
}
pub fn language(header: u8) -> u8 { header >> 3 }

#[derive(Clone, Copy, Default)] struct Cell { check: u16, state: u8 }

/// Everything known while coding one page.
pub struct Run<'m> {
    m: &'m Model, pub weights: Cow<'m, [[i32; INPUTS]]>, pub rate: i32, past: Vec<u32>, lang: u8,
    cells: Vec<Cell>, fixed: [u64; STATIC], local: [u64; LOCAL],
    /// Where the last two or three symbols were seen before, and what followed.
    seen: [Vec<u32>; 2], from: usize, len: usize, guess: u32,
    // The decision being made.
    x: [i32; INPUTS], at: [(usize, u16); LOCAL], sets: [usize; SETS], depth: usize,
    pub states: [u8; STATES], pub expected: u32, pub p: u32,
}

/// Two counters up to seven. A surprise halves the other side's confidence.
#[inline] fn advance(s: u8, bit: u32) -> u8 {
    let (mut a, mut b) = (s >> 3, s & 7);
    if bit == 1 { b = (b + 1).min(7); if a > 2 { a = a / 2 + 1; } } else { a = (a + 1).min(7); if b > 2 { b = b / 2 + 1; } }
    a << 3 | b
}

impl<'m> Run<'m> {
    pub fn new(m: &'m Model, header: u8) -> Self {
        let mut r = Run { m, weights: Cow::Borrowed(&m.weights), rate: m.rate, past: vec![], lang: language(header), cells: vec![Cell::default(); 1 << (14 + (header & 7))],
            fixed: [0; STATIC], local: [0; LOCAL], seen: [vec![0; 4096], vec![0; 4096]], from: 0, len: 0, guess: u32::MAX,
            x: [0; INPUTS], at: [(0, 0); LOCAL], sets: [0; SETS], depth: 0, states: [0; STATES], expected: 2, p: 0 };
        r.begin();
        r
    }

    /// Walk a known page, reporting every step before learning from it.
    pub fn drive(&mut self, s: &[u32], mut f: impl FnMut(&Self, u32)) {
        let m = self.m;
        for &s in s {
            for &step in m.tree.of(s) { self.predict(step >> 1); f(self, step & 1); self.update(step & 1); }
            self.push(s);
        }
    }

    fn begin(&mut self) {
        self.fixed = contexts(&self.past, self.lang);
        self.local = [11, self.fixed[1] ^ 12, self.fixed[2] ^ 13, self.fixed[5] ^ 14];
        self.guess = if self.len > 0 { self.past[self.from] } else { u32::MAX };
        self.depth = 0;
    }

    /// Chance in 65,536 that the path turns to side one at this node.
    #[inline(always)]
    fn predict(&mut self, node: u32) -> u32 {
        let m = self.m;
        let group = m.tree.group[node as usize];
        self.states[0] = m.base[node as usize];
        let mut top = 0;
        for i in 0..STATIC {
            let s = m.find(key(self.fixed[i], group));
            self.states[1 + i] = s;
            if s != 0 && i < 5 { top = i + 1; }
        }
        for i in 0..LOCAL {
            let k = key(self.local[i], group);
            let (a, check) = (((k >> 40) as usize * 8 + (k >> 13 & 7) as usize) & (self.cells.len() - 1), (k as u16 & 0x1fff) << 1 | 1);
            self.at[i] = (a, check);
            self.states[1 + STATIC + i] = if self.cells[a].check == check { self.cells[a].state } else { 0 };
        }
        self.expected = 2;
        self.states[MATCH] = 0;
        if self.guess != u32::MAX {
            let path = m.tree.of(self.guess);
            if self.depth < path.len() && path[self.depth] >> 1 == node {
                self.expected = path[self.depth] & 1;
                self.states[MATCH] = (self.len.min(15) * 4 - 3 + (self.depth / 2).min(3)) as u8;
            }
        }
        for i in 0..INPUTS { self.x[i] = m.maps[i][self.states[i] as usize & 63] as i32; }
        if self.expected == 0 { self.x[MATCH] = -self.x[MATCH]; }
        let sure = |i: usize| { let s = self.states[1 + STATIC + i]; ((s >> 3) + (s & 7)).min(3) as usize };
        let matched = self.states[MATCH] as usize;
        self.sets = [top * 8 + if matched == 0 { 0 } else { 1 + (matched - 1) / 16 } + if self.states[STATIC] != 0 { 64 } else { 0 },
            CHOICES + self.depth.min(15) * 4 + sure(0),
            2 * CHOICES + sure(1) * 64 + sure(2) * 16 + sure(3) * 4 + (top / 2).min(3)];
        let [a, b, c] = self.sets.map(|s| &self.weights[s]);
        let mut sum = 0;
        for i in 0..INPUTS { sum += (self.x[i] * (a[i] + b[i] + c[i])) >> 16; }
        self.p = m.squash[(sum.clamp(-LIMIT, LIMIT) + LIMIT) as usize] as u32;
        self.p
    }

    #[inline(always)]
    fn update(&mut self, bit: u32) {
        let miss = ((bit << 16) as i32 - self.p as i32) * self.rate >> 10;
        let weights = self.weights.to_mut();
        for s in self.sets {
            let w = &mut weights[s];
            for i in 0..INPUTS { w[i] = (w[i] + ((self.x[i] * miss + (1 << 13)) >> 14)).clamp(-(1 << 17), 1 << 17); }
        }
        for (a, check) in self.at {
            let c = &mut self.cells[a];
            if c.check != check { *c = Cell { check, state: 0 }; }
            c.state = advance(c.state, bit);
        }
        self.depth += 1;
    }

    fn push(&mut self, s: u32) {
        self.past.push(s);
        let n = self.past.len();
        if self.len > 0 && self.past[self.from] == s { self.len += 1; self.from += 1; } else { self.len = 0; }
        for (seen, o) in self.seen.iter_mut().zip([3, 2]) {
            if n < o { continue; }
            let h = self.past[n - o..].iter().fold(0, |a, &x| fold(a, x as u64 + 1)) as usize >> 7 & 4095;
            let at = seen[h] as usize;
            if self.len == 0 && at >= o && self.past[at - o..at] == self.past[n - o..] { self.from = at; self.len = o - 1; }
            seen[h] = n as u32;
        }
        self.begin();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(texts: &[(u64, &str, &str)]) -> Parts { texts.iter().map(|x| (x.0, x.1.into(), x.2.into())).collect() }

    #[test]
    fn every_page_comes_back_exactly() {
        let m = model();
        let long = "Repeated words compress very well, but must still come back. ".repeat(2_000);
        let mut noise = 1u64;
        let random: String = (0..4_000).filter_map(|_| { noise = fold(noise, 9); char::from_u32((noise >> 20) as u32 % 0x110000) }).collect();
        for p in [
            vec![], page(&[(0, "", "")]), page(&[(3, "", "a")]), page(&[(7, "h", ""), (1, "", "x"), (1, "h", "x")]),
            page(&[(0, "", "Ramadan recipes"), (1, "", "Four easy dishes"), (3, "Lentil soup", "Soak the lentils overnight."), (4, "Lentil soup", "500 g red lentils\n2 onions")]),
            page(&[(0, "", "الدستور العراقي"), (3, "المادة ١", "جمهورية العراق دولة اتحادية واحدة مستقلة ذات سيادة كاملة.")]),
            page(&[(6, "", "let x = \"\\u{0}\";\r\n\t\u{0}\u{feff}\u{202e}"), (3, "漢字", "知識と検索 👩‍👩‍👧 e\u{301}")]),
            page(&[(3, "", &long)]), page(&[(3, "", &random)]),
        ] {
            for lang in ["en", "ar", "ur", "", "xx"] {
                let b = m.pack(&p, lang);
                assert_eq!(m.unpack(&b).unwrap(), p);
                for n in 0..=p.len() { assert_eq!(m.pick(&b, &(0..n).collect::<Vec<_>>()).unwrap(), p[..n]); }
            }
        }
        assert!(m.pack(&page(&[(3, "", &long)]), "en").len() < 1_000);
    }

    #[test]
    fn ordinary_text_gets_small() {
        let text = "The court ruled on Tuesday that the government must publish the report within thirty days. Officials said they would study the decision before deciding whether to appeal.";
        let b = model().pack(&page(&[(3, "", text)]), "en");
        assert!(b.len() * 4 < text.len(), "{} of {}", b.len(), text.len());
    }

    #[test]
    fn long_pages_are_read_in_pieces() {
        let m = model();
        let long: Parts = (0..90).map(|i| (3, format!("Part {}", i / 4), format!("Passage {i}. {}", "Soak the beans overnight. ".repeat(40)))).collect();
        let b = m.pack(&long, "en");
        assert_eq!(b[0], SPLIT);
        assert_eq!(m.unpack(&b).unwrap(), long);
        assert_eq!(m.pick(&b, &[0, 1, 17, 88]).unwrap(), [0, 1, 17, 88].map(|i| long[i].clone()));
        assert!(m.pick(&b, &[90]).unwrap().is_empty());
        for i in (0..b.len()).step_by(7) { let _ = m.unpack(&b[..i]); let mut c = b.clone(); c[i] ^= 64; let _ = m.unpack(&c); }
    }

    #[test]
    fn damaged_records_never_crash() {
        let m = model();
        let b = m.pack(&page(&[(0, "", "Title"), (3, "Heading", "Some ordinary text that is long enough to damage.")]), "en");
        for i in 0..b.len() {
            let _ = m.unpack(&b[..i]);
            for bit in 0..8 { let mut c = b.clone(); c[i] ^= 1 << bit; let _ = m.unpack(&c); }
        }
        assert!(m.unpack(&[]).is_err());
        assert!(m.unpack(&[PLAIN, 1, 2, 3]).is_err());
    }
}
