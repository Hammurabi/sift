//! Range coding of small numbers with fixed statistics (rANS).
//!
//! Every number belongs to a context. Each context has a fixed frequency table
//! that ships with the program, so nothing has to be learned or stored per file.

use anyhow::{ensure, Context, Result};
use std::sync::OnceLock;

/// Contexts of one kind: how many, how many symbols, and table precision in bits.
pub struct Group { pub first: usize, pub count: usize, pub symbols: usize, pub bits: u32 }

const fn group(first: &Group, count: usize, symbols: usize, bits: u32) -> Group { Group { first: first.first + first.count, count, symbols, bits } }

/// Distance to the next page in a word list.
pub const GAP: Group = Group { first: 0, count: 2 * 24 * 8, symbols: 48, bits: 12 };
/// How many passages of a page hold the word.
pub const COUNT: Group = group(&GAP, 2 * 8 * 6 * 3, 32, 11);
/// Which passages: exact places in short pages, distances in long ones.
pub const NEAR: Group = group(&COUNT, 2 * 25 * 6 * 2, 24, 10);
pub const FAR: Group = group(&NEAR, 2 * 12 * 6 * 2, 32, 11);
/// Repetitions inside a passage.
pub const TIMES: Group = group(&FAR, 3 * 6 * 3, 32, 11);
/// Distance between repetitions of a word inside a passage.
pub const APART: Group = group(&TIMES, 12 * 4, 32, 11);
/// Dictionary fields, see segment.rs.
pub const TERM: Group = group(&APART, 16, 48, 12);
/// Letters of a word, given the letter before.
pub const LETTER: Group = group(&TERM, 256, 256, 14);
/// One bit of a meaning code, given how many passages of the page came before it
/// in the group and how many of them have the same bit set.
pub const BIT: Group = group(&LETTER, 16 * 17 / 2, 2, 12);
pub const GROUPS: [&Group; 9] = [&GAP, &COUNT, &NEAR, &FAR, &TIMES, &APART, &TERM, &LETTER, &BIT];

struct Table { bits: u32, at: usize }

pub struct Tables {
    shape: Vec<Table>,
    /// Start and size of every symbol.
    ranges: Vec<(u16, u16)>,
    /// Symbol, size - 1 and offset for every slot. Letters use a search and code bits a comparison.
    slots: Vec<u32>,
    slot_at: Vec<usize>,
}

static FILE: &[u8] = include_bytes!("../model/lists.bin");

pub fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| Tables::load(FILE).expect("the built-in list tables are damaged"))
}

/// Marks every data folder, because lists can only be read with their own tables.
pub fn fingerprint() -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(FILE)[..8].iter().map(|b| format!("{b:02x}")).collect()
}

pub fn shapes() -> impl Iterator<Item = &'static Group> { GROUPS.iter().flat_map(|g| std::iter::repeat_n(*g, g.count)) }

/// Turn counts into frequencies that add up to a power of two, none of them zero.
pub fn normalize(counts: &[u64], bits: u32) -> Vec<u16> {
    let full = 1i64 << bits;
    let total = counts.iter().sum::<u64>().max(1) as f64;
    let spare = (full - counts.len() as i64) as f64;
    let mut f: Vec<i64> = counts.iter().map(|c| 1 + (*c as f64 / total * spare) as i64).collect();
    let best = (0..f.len()).max_by_key(|&i| counts[i]).unwrap_or(0);
    f[best] += full - f.iter().sum::<i64>();
    f.into_iter().map(|x| x as u16).collect()
}

/// The file holds every frequency in order, packed with Zstandard.
pub fn save(counts: &[Vec<u64>]) -> Vec<u8> {
    let raw: Vec<u8> = shapes().zip(counts).flat_map(|(g, c)| normalize(c, g.bits)).flat_map(u16::to_le_bytes).collect();
    zstd::bulk::compress(&raw, 19).expect("compress in memory")
}

impl Tables {
    fn load(file: &[u8]) -> Result<Self> {
        let total: usize = shapes().map(|g| g.symbols * 2).sum();
        let raw = if file.is_empty() { save(&shapes().map(|g| vec![1; g.symbols]).collect::<Vec<_>>()) } else { file.to_vec() };
        let raw = zstd::bulk::decompress(&raw, total)?;
        ensure!(raw.len() == total, "wrong size");
        let mut sizes = raw.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]]));
        let mut t = Self { shape: vec![], ranges: vec![], slots: vec![], slot_at: vec![] };
        for g in shapes() {
            t.shape.push(Table { bits: g.bits, at: t.ranges.len() });
            t.slot_at.push(t.slots.len());
            let mut start = 0u32;
            for s in 0..g.symbols {
                let n = sizes.next().context("short file")?;
                ensure!(n > 0, "empty symbol");
                t.ranges.push((start as u16, n));
                if g.bits <= 12 && g.symbols > 2 { for i in 0..n as u32 { t.slots.push((s as u32) << 24 | (n as u32 - 1) << 12 | i); } }
                start += n as u32;
            }
            ensure!(start == 1 << g.bits, "frequencies do not add up");
        }
        Ok(t)
    }
}

/// Small numbers get a symbol each, larger ones two per power of two plus raw bits.
#[inline] pub fn bucket(v: u32) -> (usize, u32) {
    if v < 4 { return (v as usize, 0); }
    let e = 31 - v.leading_zeros();
    ((2 * e + (v >> (e - 1) & 1)) as usize, e - 1)
}

/// Bits for the first values of a range, and how many values do without one more.
#[inline] fn shares(n: u32) -> (u32, u32) { let bits = 31 - n.leading_zeros(); (bits, ((2u64 << bits) - n as u64) as u32) }

/// Encoders run backwards, so steps are collected first.
#[derive(Default)]
pub struct Encoder { pub steps: Vec<(u16, u16, u8)>, pub counts: Option<Vec<Vec<u64>>> }

impl Encoder {
    /// Collect statistics instead of only using them.
    pub fn counting() -> Self { Self { steps: vec![], counts: Some(shapes().map(|g| vec![0; g.symbols]).collect()) } }

    #[inline] pub fn symbol(&mut self, ctx: usize, s: usize) {
        let t = tables();
        let (start, size) = t.ranges[t.shape[ctx].at + s];
        self.steps.push((start, size, t.shape[ctx].bits as u8));
        if let Some(c) = &mut self.counts { c[ctx][s] += 1; }
    }
    #[inline] pub fn raw(&mut self, v: u32, bits: u32) {
        if bits > 12 { self.raw(v & 4095, 12); return self.raw(v >> 12, bits - 12); }
        if bits > 0 { self.steps.push((v as u16, 1, bits as u8)); }
    }
    /// The last symbol of a group announces a number too large for it.
    pub fn number(&mut self, g: &Group, ctx: usize, v: u32) {
        debug_assert!(ctx < g.count);
        let (s, extra) = bucket(v);
        if s >= g.symbols - 1 { self.symbol(g.first + ctx, g.symbols - 1); return self.raw(v, 32); }
        self.symbol(g.first + ctx, s);
        self.raw(v & ((1 << extra) - 1), extra);
    }
    /// One of `n` equally likely values.
    pub fn uniform(&mut self, v: u32, n: u32) {
        let (bits, short) = shares(n);
        if v < short { return self.raw(v, bits); }
        let v = v + short;
        self.raw(v >> 1, bits);
        self.raw(v & 1, 1);
    }
    pub fn len(&self) -> usize { self.steps.len() }

    pub fn finish(&mut self, out: &mut Vec<u8>) {
        let from = out.len();
        let mut x = 1u64 << 16;
        for &(start, size, bits) in self.steps.iter().rev() {
            let (start, size) = (start as u64, size as u64);
            if x >= size << (32 - bits) { out.extend([(x >> 8) as u8, x as u8]); x >>= 16; }
            x = (x / size) << bits | (x % size + start);
        }
        out.extend([(x >> 8) as u8, x as u8, (x >> 24) as u8, (x >> 16) as u8]);
        out[from..].reverse();
        self.steps.clear();
    }
}

#[derive(Clone)]
pub struct Decoder<'a> { x: u32, data: &'a [u8], at: usize, t: &'static Tables }

impl<'a> Decoder<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        let mut d = Self { x: 0, data, at: 0, t: tables() };
        let (hi, lo) = (d.word(), d.word());
        d.x = hi << 16 | lo;
        d
    }
    /// Damage reads as zeros, never outside the data.
    #[inline(always)] fn word(&mut self) -> u32 {
        let w = self.data.get(self.at..self.at + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]) as u32);
        self.at += 2;
        w
    }
    #[inline(always)] fn fill(&mut self) { if self.x < 1 << 16 { self.x = self.x << 16 | self.word(); } }

    #[inline(always)] pub fn symbol(&mut self, ctx: usize) -> usize {
        let bits = self.t.shape[ctx].bits;
        let slot = self.t.slots[self.t.slot_at[ctx] + (self.x & ((1 << bits) - 1)) as usize];
        self.x = ((slot >> 12 & 4095) + 1) * (self.x >> bits) + (slot & 4095);
        self.fill();
        (slot >> 24) as usize
    }
    /// Chance of a zero for every BIT context, for use with `bit`.
    pub fn zeros() -> &'static [(u16, u16)] { let t = tables(); &t.ranges[t.shape[BIT.first].at..] }
    #[inline(always)] pub fn bit(&mut self, zero: u32) -> u64 {
        let slot = self.x & 4095;
        let one = (slot >= zero) as u32;
        let (start, size) = if one == 1 { (zero, 4096 - zero) } else { (0, zero) };
        self.x = size * (self.x >> 12) + slot - start;
        self.fill();
        one as u64
    }
    pub fn letter(&mut self, before: u8) -> u8 {
        let at = self.t.shape[LETTER.first + before as usize].at;
        let r = &self.t.ranges[at..at + 256];
        let want = (self.x & ((1 << LETTER.bits) - 1)) as u16;
        let s = r.partition_point(|x| x.0 <= want) - 1;
        self.x = r[s].1 as u32 * (self.x >> LETTER.bits) + (want - r[s].0) as u32;
        self.fill();
        s as u8
    }
    #[inline(always)] pub fn raw(&mut self, bits: u32) -> u32 {
        if bits > 12 { let lo = self.raw(12); return lo | self.raw(bits - 12) << 12; }
        let v = self.x & ((1 << bits) - 1);
        self.x >>= bits;
        self.fill();
        v
    }
    #[inline(always)] pub fn uniform(&mut self, n: u32) -> u32 {
        let (bits, short) = shares(n);
        let v = self.raw(bits);
        if v < short { v } else { (v << 1 | self.raw(1)) - short }
    }
    #[inline(always)] pub fn number(&mut self, g: &Group, ctx: usize) -> u32 {
        let s = self.symbol(g.first + ctx);
        if s < 4 { return s as u32; }
        if s == g.symbols - 1 { return self.raw(32); }
        let extra = s as u32 / 2 - 1;
        (2 | s as u32 & 1) << extra | self.raw(extra)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numbers_come_back() {
        let mut e = Encoder::default();
        let mut x = 1u32;
        let values: Vec<u32> = (0..20_000).map(|i| { x = x.wrapping_mul(0x915F_77F5).wrapping_add(i); x >> (x % 32) }).chain([0, 3, 4, u32::MAX]).collect();
        for (i, &v) in values.iter().enumerate() {
            e.number(&GAP, i % GAP.count, v);
            e.number(&TIMES, i % TIMES.count, v);
            e.symbol(LETTER.first + (v >> 3) as usize % 256, v as usize & 255);
            e.raw(v & 0xfffff, 20);
            e.symbol(BIT.first + i % BIT.count, v as usize & 1);
            e.uniform(v % (i as u32 + 1), i as u32 + 1);
        }
        let mut out = vec![9];
        e.finish(&mut out);
        let mut d = Decoder::new(&out[1..]);
        for (i, &v) in values.iter().enumerate() {
            assert_eq!(d.number(&GAP, i % GAP.count), v);
            assert_eq!(d.number(&TIMES, i % TIMES.count), v);
            assert_eq!(d.letter(((v >> 3) % 256) as u8), v as u8);
            assert_eq!(d.raw(20), v & 0xfffff);
            assert_eq!(d.bit(Decoder::zeros()[i % BIT.count * 2].1 as u32), v as u64 & 1);
            assert_eq!(d.uniform(i as u32 + 1), v % (i as u32 + 1));
        }
        Decoder::new(&[1]).raw(32);
    }
}
