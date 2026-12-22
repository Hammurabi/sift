//! One immutable piece of the index: word lists, meaning codes and passage facts.
//!
//! Pages are sorted by site and id, so related pages sit together and their
//! numbers stay small. A list names each page once, then the passages inside it.
//! Titles and headings are listed once, not again for every passage below them.

use crate::{rans::{Decoder, Encoder, APART, BIT, COUNT, FAR, GAP, LETTER, NEAR, TERM, TIMES}, words::words};
use anyhow::{ensure, Context, Result};
use memmap2::Mmap;
use rayon::prelude::*;
use std::{collections::{BTreeMap, HashMap}, fs::File, io::{BufWriter, Write}, ops::Range, path::{Path, PathBuf}};

pub type Code = [u64; 4];
pub const TITLE: usize = 0;
pub const HEADING: usize = 1;
pub const TEXT: usize = 2;
pub const DONE: u32 = u32::MAX;
/// Passages whose codes are packed together, and groups per entry of the code index.
const TOGETHER: usize = 16;
const STRIDE: usize = 8;
/// Pages per independently readable block of a list.
const BLOCK: usize = 256;
/// Lists up to this many pages live inside the dictionary.
const SHORT: u32 = 16;
const MAGIC: u64 = u64::from_le_bytes(*b"SIFTSEG1");

/// Lengths are exact up to 40 words and within 12% above.
pub fn length(id: u8) -> u32 {
    if id < 40 { return id as u32; }
    let (b, r) = ((id as u32 - 40) / 8, (id as u32 - 40) % 8);
    (40 + 16 * ((1u64 << b) - 1) + r as u64 * (2 << b)).min(u32::MAX as u64) as u32
}
fn length_id(n: u32) -> u8 {
    let (mut lo, mut hi) = (0u8, 255u8);
    while lo < hi { let mid = lo + (hi - lo).div_ceil(2); if length(mid) <= n { lo = mid; } else { hi = mid - 1; } }
    lo
}

/// Most words a passage with this length id can have.
fn room(id: u8) -> u32 { if id < 40 { id as u32 } else { length(id.saturating_add(1)).max(length(id) + 1) - 1 } }

/// Where one word occurs in one page: field, passage or heading, and times.
/// Places are positions inside passages, in the same order.
struct Word { text: String, posts: Vec<(u8, u32, u32)>, places: Vec<u32> }

/// One page, split into words. Built on the caller's threads.
pub struct Doc { kinds: Vec<u8>, first: Vec<bool>, norms: Vec<u8>, heads: Vec<u8>, title: u8, totals: [u64; 3], codes: Vec<Code>, words: Vec<Word> }

impl Doc {
    pub fn new<'a>(title: &str, passages: impl Iterator<Item = (u8, &'a str, &'a str, Code)>) -> Self {
        let mut d = Doc { kinds: vec![], first: vec![], norms: vec![], heads: vec![], title: 0, totals: [0; 3], codes: vec![], words: vec![] };
        let mut at: HashMap<String, usize> = HashMap::new();
        let mut add = |d: &mut Doc, field: usize, unit: usize, text: &str| -> u32 {
            let found = words(text);
            for (i, w) in found.iter().enumerate() {
                let k = *at.entry(w.clone()).or_insert_with(|| { d.words.push(Word { text: w.clone(), posts: vec![], places: vec![] }); d.words.len() - 1 });
                let entry = &mut d.words[k];
                match entry.posts.last_mut() {
                    Some(p) if p.0 == field as u8 && p.1 == unit as u32 => p.2 += 1,
                    _ => entry.posts.push((field as u8, unit as u32, 1)),
                }
                if field == TEXT { entry.places.push(i as u32); }
            }
            found.len() as u32
        };
        let title_words = add(&mut d, TITLE, 0, title);
        d.title = length_id(title_words);
        let (mut last, mut heading) = (None, 0);
        for (i, (kind, head, text, code)) in passages.enumerate() {
            let new = last != Some(head);
            if new {
                let run = d.heads.len();
                heading = add(&mut d, HEADING, run, head);
                d.heads.push(length_id(heading));
                last = Some(head);
            }
            let n = add(&mut d, TEXT, i, text);
            d.kinds.push(kind);
            d.first.push(new);
            d.norms.push(length_id(n));
            d.codes.push(code);
            for (t, n) in d.totals.iter_mut().zip([title_words, heading, n]) { *t += n as u64; }
        }
        d
    }
}

/// Pages that hold a word, and the places inside each page.
#[derive(Default, Clone)]
struct List { pages: Vec<u32>, ends: Vec<u32>, posts: Vec<(u32, u32)>, places: Vec<u32> }

impl List {
    fn clear(&mut self) { self.pages.clear(); self.ends.clear(); self.posts.clear(); self.places.clear(); }
    fn of(&self, i: usize) -> Range<usize> { (if i == 0 { 0 } else { self.ends[i - 1] as usize })..self.ends[i] as usize }
    fn tokens(&self, r: Range<usize>) -> usize { self.posts[r].iter().map(|p| p.1 as usize).sum() }
}

/// Passages per page for text, headings per page for headings.
trait Shape {
    fn units(&self, field: usize, page: u32) -> u32;
    /// Most words in one passage.
    fn room(&self, page: u32, unit: u32) -> u32;
}

#[inline] fn octave(x: u32) -> u32 { 32 - x.leading_zeros() }

/// Chooses the statistics for each number of a list.
struct Contexts { field: usize, kind: usize, rare: usize }

impl Contexts {
    fn new(field: usize, pages: u32, df: u32) -> Self { Self { field, kind: (field != TEXT) as usize, rare: octave(pages / df.max(1)).min(23) as usize } }
    #[inline] fn gap(&self, before: Option<u32>) -> usize {
        let r = before.map_or(5, |g| (octave(g.saturating_add(1)) as i32 - self.rare as i32 + 5).clamp(0, 7)) as usize;
        (self.kind * 24 + self.rare) * 8 + r
    }
    #[inline] fn count(&self, units: u32, before: u32) -> usize {
        ((self.kind * 8 + (octave(units) as usize).clamp(2, 9) - 2) * 6 + (self.rare / 3).min(5)) * 3 + octave(before).min(3) as usize - 1
    }
    #[inline] fn place(&self, left: u32, more: u32, later: bool) -> (bool, usize) {
        let tail = |x: usize| (x * 6 + more.min(6) as usize - 1) * 2 + later as usize;
        if left <= 24 { (true, tail(self.kind * 25 + left as usize)) } else { (false, tail(self.kind * 12 + (octave(left) as usize - 5).min(11))) }
    }
    #[inline] fn times(&self, count: u32) -> usize { (self.field * 6 + (self.rare / 3).min(5)) * 3 + count.min(3) as usize - 1 }
}

fn write_block(e: &mut Encoder, shape: &impl Shape, c: &Contexts, l: &List, part: Range<usize>) {
    let mut base = if part.start == 0 { 0 } else { l.pages[part.start - 1] + 1 };
    let mut before = None;
    for &p in &l.pages[part.clone()] {
        let gap = p - base;
        e.number(&GAP, c.gap(before), gap);
        (before, base) = (Some(gap), p + 1);
    }
    let mut last = 1;
    for i in part {
        let (units, posts) = (shape.units(c.field, l.pages[i]), &l.posts[l.of(i)]);
        let n = posts.len() as u32;
        if units > 1 { e.number(&COUNT, c.count(units, last), n - 1); }
        last = n;
        let mut from = 0;
        for (q, &(unit, times)) in posts.iter().enumerate() {
            let more = n - q as u32;
            let left = units - from - (more - 1);
            if left > 1 {
                match c.place(left, more, q > 0) {
                    (true, x) => e.symbol(NEAR.first + x, (unit - from) as usize),
                    (false, x) => e.number(&FAR, x, unit - from),
                }
            }
            e.number(&TIMES, c.times(n), times - 1);
            from = unit + 1;
        }
    }
}

fn read_pages(d: &mut Decoder, c: &Contexts, n: usize, mut base: u32, l: &mut List) {
    l.clear();
    let mut before = None;
    for _ in 0..n {
        let gap = d.number(&GAP, c.gap(before));
        let p = base.saturating_add(gap);
        l.pages.push(p);
        (before, base) = (Some(gap), p.saturating_add(1));
    }
}

fn read_posts(d: &mut Decoder, shape: &impl Shape, c: &Contexts, l: &mut List) {
    let mut last = 1;
    for i in 0..l.pages.len() {
        let units = shape.units(c.field, l.pages[i]).max(1);
        let n = if units > 1 { d.number(&COUNT, c.count(units, last)).saturating_add(1).min(units) } else { 1 };
        last = n;
        let mut from = 0;
        for q in 0..n {
            let more = n - q;
            let left = (units - from).saturating_sub(more - 1);
            let skip = if left > 1 {
                match c.place(left, more, q > 0) { (true, x) => d.symbol(NEAR.first + x) as u32, (false, x) => d.number(&FAR, x) }.min(left - 1)
            } else { 0 };
            let unit = from + skip;
            l.posts.push((unit, d.number(&TIMES, c.times(n)).saturating_add(1)));
            from = unit + 1;
        }
        l.ends.push(l.posts.len() as u32);
    }
}

fn apart(left: u32, more: u32) -> usize { (octave(left) as usize).min(12) * 4 - 4 + [0, 0, 0, 1, 2, 2][more.min(6) as usize % 6] + if more > 5 { 3 } else { 0 } }

fn write_places(e: &mut Encoder, shape: &impl Shape, l: &List, part: Range<usize>, mut at: usize) -> usize {
    for i in part {
        for &(unit, times) in &l.posts[l.of(i)] {
            let (room, mut from) = (shape.room(l.pages[i], unit), 0);
            for more in (1..=times).rev() {
                let (p, left) = (l.places[at], (room - from) - (more - 1));
                if more == 1 { e.uniform(p - from, left); } else if left > 1 { e.number(&APART, apart(left, more), p - from); }
                from = p + 1;
                at += 1;
            }
        }
    }
    at
}

fn read_places(d: &mut Decoder, shape: &impl Shape, l: &mut List) {
    for i in 0..l.pages.len() {
        for k in l.of(i) {
            let (unit, times) = l.posts[k];
            let (room, mut from) = (shape.room(l.pages[i], unit), 0u32);
            for more in (1..=times).rev() {
                let left = room.saturating_sub(from).saturating_sub(more - 1).max(1);
                let p = from.saturating_add(if more == 1 { d.uniform(left) } else if left > 1 { d.number(&APART, apart(left, more)).min(left - 1) } else { 0 });
                l.places.push(p);
                from = p.saturating_add(1);
            }
        }
    }
}

fn varint(out: &mut Vec<u8>, mut v: u64) { while v > 127 { out.push(v as u8 | 128); v >>= 7; } out.push(v as u8); }
fn unvarint(b: &[u8], at: &mut usize) -> u64 {
    let (mut v, mut shift) = (0, 0);
    while let Some(&x) = b.get(*at) { *at += 1; v |= ((x & 127) as u64) << shift; if x < 128 || shift > 56 { break; } shift += 7; }
    v
}

// Contexts for dictionary fields.
const SAME: usize = 0; const MORE: usize = 1; const MASK: usize = 5; const PAGES: usize = 6; const POSTS: usize = 9; const BYTES: usize = 10; const PLACES: usize = 11; const SPREAD: usize = 12;

/// Word lists and dictionary for one alphabetical range of words.
#[derive(Default)]
struct Part { lists: Vec<u8>, dict: Vec<u8>, index: Vec<(String, usize, usize)>, terms: usize, open: Encoder, count: usize, last: String }

impl Part {
    fn add(&mut self, pages: &Pages, word: &str, fields: &[List; 3]) {
        // The first word of a block stands in the index, later ones share letters.
        if self.count == 0 { self.index.push((word.to_owned(), self.dict.len(), self.lists.len())); } else {
            let e = &mut self.open;
            let b = word.as_bytes();
            let same = self.last.bytes().zip(word.bytes()).take_while(|(a, b)| a == b).count();
            e.number(&TERM, SAME, same as u32);
            e.number(&TERM, MORE + same.min(3), (b.len() - same) as u32 - 1);
            for i in same..b.len() { e.symbol(LETTER.first + if i == 0 { 0 } else { b[i - 1] as usize }, b[i] as usize); }
        }
        let e = &mut self.open;
        e.symbol(TERM.first + MASK, (0..3).map(|f| (!fields[f].pages.is_empty() as usize) << f).sum::<usize>());
        for (f, l) in fields.iter().enumerate().filter(|x| !x.1.pages.is_empty()) {
            let df = l.pages.len() as u32;
            e.number(&TERM, PAGES + f, df - 1);
            let c = Contexts::new(f, pages.ids.len() as u32, df);
            if df <= SHORT {
                write_block(e, pages, &c, l, 0..df as usize);
                if f == TEXT { write_places(e, pages, l, 0..df as usize, 0); }
                continue;
            }
            let from = self.lists.len();
            let mut own = Encoder { counts: e.counts.take(), ..Default::default() };
            let (mut body, mut skips, mut places, mut last, mut at) = (Vec::new(), Vec::new(), Vec::new(), 0, 0);
            for start in (0..l.pages.len()).step_by(BLOCK) {
                let part = start..(start + BLOCK).min(l.pages.len());
                let before = (body.len(), places.len());
                write_block(&mut own, pages, &c, l, part.clone());
                own.finish(&mut body);
                if f == TEXT { at = write_places(&mut own, pages, l, part.clone(), at); own.finish(&mut places); }
                let end = l.pages[part.end - 1];
                varint(&mut skips, (end - last) as u64);
                varint(&mut skips, (body.len() - before.0) as u64);
                if f == TEXT { varint(&mut skips, (places.len() - before.1) as u64); }
                last = end;
            }
            e.counts = own.counts.take();
            if l.pages.len() > BLOCK { self.lists.extend(skips); }
            self.lists.extend(body);
            e.number(&TERM, POSTS, l.posts.len() as u32 - df);
            e.number(&TERM, BYTES, (self.lists.len() - from) as u32);
            if f == TEXT {
                e.number(&TERM, PLACES, places.len() as u32);
                self.lists.extend(places);
            } else { e.number(&TERM, SPREAD, pages.spread(f, l) - df); }
        }
        self.count += 1;
        self.terms += 1;
        self.last.clear();
        self.last.push_str(word);
        if self.count == 255 || self.open.len() > 1_500 { self.close(); }
    }
    fn close(&mut self) {
        if self.count == 0 { return; }
        self.dict.push(self.count as u8);
        self.open.finish(&mut self.dict);
        self.count = 0;
    }
}

/// Facts about every page and passage of a segment being written.
#[derive(Default)]
struct Pages { ids: Vec<u32>, sites: Vec<u32>, starts: Vec<u32>, runs: Vec<u32>, first: Vec<bool>, kinds: Vec<u8>, norms: Vec<u8>, heads: Vec<u8>, titles: Vec<u8>, totals: [u64; 3], removed: Vec<u32> }

impl Shape for Pages {
    #[inline] fn units(&self, field: usize, p: u32) -> u32 {
        let a = match field { TITLE => return 1, HEADING => &self.runs, _ => &self.starts };
        a[p as usize + 1] - a[p as usize]
    }
    #[inline] fn room(&self, p: u32, unit: u32) -> u32 { room(self.norms[(self.starts[p as usize] + unit) as usize]) }
}

impl Pages {
    fn new() -> Self { Self { starts: vec![0], runs: vec![0], ..Default::default() } }
    fn close(&mut self, id: u32, site: u32, title: u8) {
        self.ids.push(id);
        self.sites.push(site);
        self.titles.push(title);
        self.starts.push(self.norms.len() as u32);
        self.runs.push(self.heads.len() as u32);
    }
    /// Passages that stand below the listed titles or headings.
    fn spread(&self, field: usize, l: &List) -> u32 {
        (0..l.pages.len()).map(|i| {
            let p = l.pages[i] as usize;
            let all = self.starts[p]..self.starts[p + 1];
            if field == TITLE { all.len() as u32 } else { below(all, |x| self.first[x as usize], &l.posts[l.of(i)]) }
        }).sum()
    }
}

/// Passages of a page whose heading is among `posts`.
fn below(all: Range<u32>, first: impl Fn(u32) -> bool, posts: &[(u32, u32)]) -> u32 {
    let mut run = u32::MAX;
    let mut hit = false;
    all.filter(|&x| { if first(x) { run = run.wrapping_add(1); hit = posts.iter().any(|y| y.0 == run); } hit }).count() as u32
}

// Sections in file order.
const CODES: usize = 0; const REST: usize = 1; const SPOTS: usize = 2; const FLAGS: usize = 3; const RANKS: usize = 4; const NORMS: usize = 5; const KINDS: usize = 6; const HEADS: usize = 7;
const TITLES: usize = 8; const META: usize = 9; const LISTS: usize = 10; const DICT: usize = 11; const INDEX: usize = 12; const JUMPS: usize = 13; const SECTIONS: usize = 14;
const FACTS: usize = 6;

struct Output { file: BufWriter<File>, at: u64, ends: [u64; SECTIONS] }
impl Output {
    fn put(&mut self, b: &[u8]) -> Result<()> { self.file.write_all(b)?; self.at += b.len() as u64; Ok(()) }
    fn section(&mut self, s: usize, b: &[u8]) -> Result<()> { self.put(b)?; self.ends[s] = self.at; Ok(()) }
}

type Put<'a> = &'a mut dyn FnMut(Part) -> Result<()>;

/// Context of one code bit: passages seen so far, and how many had the bit set.
#[inline] fn votes(seen: usize, ones: u8) -> usize { seen * (seen + 1) / 2 + ones as usize }

/// Pack the last three words of the codes of one group. Passages of a page
/// resemble each other, so each bit is judged by the passages before it.
fn write_codes(e: &mut Encoder, starts: &[u32], first: usize, codes: &[Code]) {
    let mut page = starts.partition_point(|&s| s as usize <= first);
    let (mut ones, mut seen) = ([0u8; 192], 0);
    for (i, c) in codes.iter().enumerate() {
        while page < starts.len() && starts[page] as usize <= first + i { if starts[page] as usize == first + i { (ones, seen) = ([0; 192], 0); } page += 1; }
        for (b, n) in ones.iter_mut().enumerate() {
            let bit = c[1 + b / 64] >> (b % 64) & 1;
            e.symbol(BIT.first + votes(seen, *n), bit as usize);
            *n += bit as u8;
        }
        seen += 1;
    }
}

/// Reads the codes of one segment, fastest in rising order.
pub struct Codes<'a> { seg: &'a Segment, d: Decoder<'a>, ones: [u8; 192], seen: usize, page: usize, next: usize, group: usize, done: [[u64; 3]; TOGETHER] }

impl Codes<'_> {
    pub fn get(&mut self, x: u32) -> Code {
        let x = x as usize;
        if x / TOGETHER != self.group {
            self.group = x / TOGETHER;
            self.next = self.group * TOGETHER;
            let spot = &self.seg.section(SPOTS)[self.group / STRIDE * (4 + 2 * STRIDE)..];
            let skip: usize = (0..self.group % STRIDE).map(|i| u16::from_le_bytes([spot[4 + i * 2], spot[5 + i * 2]]) as usize).sum();
            self.d = Decoder::new(&self.seg.section(REST)[u32::from_le_bytes(spot[..4].try_into().unwrap()) as usize + skip..]);
            self.page = self.seg.starts.partition_point(|&s| s as usize <= self.next);
            (self.ones, self.seen) = ([0; 192], 0);
        }
        let (zeros, starts) = (Decoder::zeros(), &self.seg.starts);
        while self.next <= x {
            while self.page < starts.len() && starts[self.page] as usize <= self.next { if starts[self.page] as usize == self.next { (self.ones, self.seen) = ([0; 192], 0); } self.page += 1; }
            let row = &zeros[votes(self.seen, 0) * 2..][..(self.seen + 1) * 2];
            let out = &mut self.done[self.next % TOGETHER];
            for (w, ones) in out.iter_mut().zip(self.ones.chunks_exact_mut(64)) {
                *w = 0;
                for (b, n) in ones.iter_mut().enumerate() {
                    let bit = self.d.bit(row[*n as usize * 2].1 as u32);
                    *w |= bit << b;
                    *n += bit as u8;
                }
            }
            self.seen += 1;
            self.next += 1;
        }
        let [a, b, c] = self.done[x % TOGETHER];
        [self.seg.filter()[x], a, b, c]
    }
}

/// `codes` appends the codes of one page. `parts` hands over finished word ranges in order.
fn write<'s>(path: &Path, pages: &Pages, codes: impl Fn() -> Box<dyn FnMut(usize, &mut Vec<Code>) + 's> + Sync, parts: impl FnOnce(Put) -> Result<()>) -> Result<()> {
    let mut o = Output { file: BufWriter::with_capacity(1 << 20, File::create(path).with_context(|| format!("create {}", path.display()))?), at: 0, ends: [0; SECTIONS] };
    // Codes are read twice: the first word of all passages stands alone, because
    // every search scans it, and the others follow packed.
    let passages = pages.norms.len();
    let mut all = codes();
    let mut buf = Vec::new();
    for p in 0..pages.ids.len() {
        buf.clear();
        all(p, &mut buf);
        for c in &buf { o.put(&c[0].to_le_bytes())?; }
    }
    o.section(CODES, &[])?;
    let groups = passages.div_ceil(TOGETHER);
    let mut spots = Vec::new();
    let mut at = 0u32;
    const CHUNK: usize = 1_024;
    let chunks: Vec<usize> = (0..groups).step_by(CHUNK).collect();
    for window in chunks.chunks(rayon::current_num_threads().max(1) * 2) {
        let done: Vec<(Vec<u8>, Vec<u16>)> = window.par_iter().map(|&g| {
            let (from, to) = (g * TOGETHER, ((g + CHUNK) * TOGETHER).min(passages));
            let mut read = codes();
            let mut page = pages.starts.partition_point(|&s| s as usize <= from) - 1;
            let skip = from - pages.starts[page] as usize;
            let mut have = Vec::new();
            while have.len() < skip + to - from { read(page, &mut have); page += 1; }
            let (mut e, mut body, mut sizes) = (Encoder::default(), Vec::new(), Vec::new());
            for (i, c) in have[skip..skip + to - from].chunks(TOGETHER).enumerate() {
                let before = body.len();
                write_codes(&mut e, &pages.starts, from + i * TOGETHER, c);
                e.finish(&mut body);
                sizes.push((body.len() - before) as u16);
            }
            (body, sizes)
        }).collect();
        for (body, sizes) in done {
            for s in sizes.chunks(STRIDE) {
                spots.extend(at.to_le_bytes());
                for i in 0..STRIDE { let n = s.get(i).copied().unwrap_or(0); spots.extend(n.to_le_bytes()); at += n as u32; }
            }
            o.put(&body)?;
        }
    }
    o.section(REST, &[])?;
    o.section(SPOTS, &spots)?;
    let (mut flags, mut ranks, mut seen) = (Vec::new(), Vec::new(), 0u32);
    for (i, w) in pages.first.chunks(64).enumerate() {
        if i % 8 == 0 { ranks.extend(seen.to_le_bytes()); }
        let x = w.iter().enumerate().fold(0u64, |x, (b, f)| x | (*f as u64) << b);
        seen += x.count_ones();
        flags.extend(x.to_le_bytes());
    }
    o.section(FLAGS, &flags)?;
    o.section(RANKS, &ranks)?;
    o.section(NORMS, &pages.norms)?;
    let kinds: Vec<u8> = pages.kinds.chunks(8).flat_map(|k| k.iter().enumerate().fold(0u32, |x, (i, k)| x | (*k as u32 & 7) << (3 * i)).to_le_bytes().into_iter().take(3)).collect();
    o.section(KINDS, &kinds)?;
    o.section(HEADS, &pages.heads)?;
    o.section(TITLES, &pages.titles)?;
    let mut meta = Vec::new();
    let runs: Vec<&[u32]> = pages.sites.chunk_by(|a, b| a == b).collect();
    varint(&mut meta, runs.len() as u64);
    let mut p = 0;
    for r in runs {
        varint(&mut meta, r[0] as u64);
        varint(&mut meta, r.len() as u64);
        let mut last = 0;
        for &id in &pages.ids[p..p + r.len()] { varint(&mut meta, (id - last) as u64); last = id; }
        p += r.len();
    }
    for s in pages.starts.windows(2) { varint(&mut meta, (s[1] - s[0]) as u64); }
    varint(&mut meta, pages.removed.len() as u64);
    let mut last = 0;
    for &id in &pages.removed { varint(&mut meta, (id - last) as u64); last = id; }
    o.section(META, &meta)?;
    let (mut dict, mut index, mut jumps, mut terms) = (Vec::new(), Vec::new(), Vec::new(), 0u64);
    let lists = o.at;
    parts(&mut |part: Part| {
        let base = o.at - lists;
        for (w, d, l) in &part.index {
            jumps.extend((index.len() as u32).to_le_bytes());
            index.push(w.len() as u8);
            index.extend(w.as_bytes());
            varint(&mut index, (dict.len() + d) as u64);
            varint(&mut index, base + *l as u64);
        }
        dict.extend(&part.dict);
        terms += part.terms as u64;
        o.put(&part.lists)
    })?;
    o.section(LISTS, &[])?;
    o.section(DICT, &dict)?;
    o.section(INDEX, &index)?;
    o.section(JUMPS, &jumps)?;
    let facts = [pages.ids.len() as u64, pages.norms.len() as u64, terms, pages.totals[0], pages.totals[1], pages.totals[2]];
    let tail: Vec<u8> = o.ends.into_iter().chain(facts).chain([MAGIC]).flat_map(u64::to_le_bytes).collect();
    o.put(&tail)?;
    o.file.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    Ok(())
}

/// Collects pages in memory until they are written as a segment.
#[derive(Default)]
pub struct Builder { docs: Vec<(u32, u32, Doc)>, at: HashMap<u32, usize>, removed: Vec<u32>, words: HashMap<String, Vec<u8>>, pub bytes: usize }

impl Builder {
    pub fn is_empty(&self) -> bool { self.docs.is_empty() && self.removed.is_empty() }

    /// A page added again replaces its earlier version.
    pub fn add(&mut self, id: u32, site: u32, mut d: Doc) {
        let n = self.docs.len();
        for w in std::mem::take(&mut d.words) {
            let new = w.text.len() + 72;
            let v = self.words.entry(w.text).or_insert_with(|| { self.bytes += new; Vec::new() });
            let before = v.capacity();
            varint(v, n as u64);
            varint(v, w.posts.len() as u64);
            for (f, unit, times) in w.posts { varint(v, unit as u64 * 3 + f as u64); varint(v, times as u64); }
            let mut places = Vec::with_capacity(w.places.len());
            for p in w.places { varint(&mut places, p as u64); }
            varint(v, places.len() as u64);
            v.extend(places);
            self.bytes += v.capacity() - before;
        }
        self.bytes += 160 + d.codes.len() * 40;
        self.at.insert(id, n);
        self.docs.push((id, site, d));
    }
    pub fn remove(&mut self, id: u32) { self.at.remove(&id); self.removed.push(id); self.bytes += 4; }

    pub fn write(self, path: &Path) -> Result<()> { self.store(path, None) }

    /// With counts, only gather the statistics that the list tables are made from.
    pub fn store(mut self, path: &Path, counts: Option<&mut Vec<Vec<u64>>>) -> Result<()> {
        let mut order: Vec<usize> = self.at.values().copied().collect();
        order.sort_unstable_by_key(|&i| (self.docs[i].1, self.docs[i].0));
        let mut pages = Pages::new();
        let mut place = vec![DONE; self.docs.len()];
        for (new, &i) in order.iter().enumerate() {
            let (id, site, d) = &self.docs[i];
            place[i] = new as u32;
            pages.first.extend(&d.first);
            pages.kinds.extend(&d.kinds);
            pages.norms.extend(&d.norms);
            pages.heads.extend(&d.heads);
            for (t, n) in pages.totals.iter_mut().zip(d.totals) { *t += n; }
            pages.close(*id, *site, d.title);
        }
        self.removed.sort_unstable();
        self.removed.dedup();
        pages.removed = std::mem::take(&mut self.removed);
        let mut words: Vec<(String, Vec<u8>)> = std::mem::take(&mut self.words).into_iter().collect();
        words.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let counting = counts.is_some();
        let work: Vec<Part> = words.par_chunks((words.len() / 64).max(2_000)).map(|chunk| {
            let mut part = Part { open: if counting { Encoder::counting() } else { Encoder::default() }, ..Default::default() };
            let mut fields: [List; 3] = Default::default();
            for (word, v) in chunk {
                collect(v, &place, &mut fields);
                if fields.iter().any(|l| !l.pages.is_empty()) { part.add(&pages, word, &fields); }
            }
            part.close();
            part
        }).collect();
        if let Some(sum) = counts {
            let codes: Vec<Code> = order.iter().flat_map(|&i| self.docs[i].2.codes.iter().copied()).collect();
            let mut e = Encoder::counting();
            for (i, c) in codes.chunks(TOGETHER).enumerate() { write_codes(&mut e, &pages.starts, i * TOGETHER, c); e.steps.clear(); }
            for (a, b) in sum.iter_mut().zip(e.counts.unwrap()) { for (x, y) in a.iter_mut().zip(b) { *x += y; } }
            for p in work { for (a, b) in sum.iter_mut().zip(p.open.counts.unwrap()) { for (x, y) in a.iter_mut().zip(b) { *x += y; } } }
            return Ok(());
        }
        write(path, &pages, || Box::new(|p, out| out.extend(&self.docs[order[p]].2.codes)), |put| work.into_iter().try_for_each(put))
    }
}

/// Pages arrive in reading order and leave in site order.
fn collect(v: &[u8], place: &[u32], fields: &mut [List; 3]) {
    fields.iter_mut().for_each(List::clear);
    let (mut at, mut found) = (0, Vec::new());
    while at < v.len() {
        let page = place[unvarint(v, &mut at) as usize];
        let n = unvarint(v, &mut at);
        let from = at;
        for _ in 0..2 * n { unvarint(v, &mut at); }
        let places = unvarint(v, &mut at) as usize;
        if page != DONE { found.push((page, n, from, at..at + places)); }
        at += places;
    }
    found.sort_unstable_by_key(|x| x.0);
    for (page, n, mut at, places) in found {
        for _ in 0..n {
            let (f, times) = (unvarint(v, &mut at) as u32, unvarint(v, &mut at) as u32);
            let l = &mut fields[f as usize % 3];
            if l.pages.last() != Some(&page) { l.pages.push(page); l.ends.push(0); }
            l.posts.push((f / 3, times));
            *l.ends.last_mut().unwrap() = l.posts.len() as u32;
        }
        let mut at = places.start;
        while at < places.end { fields[TEXT].places.push(unvarint(v, &mut at) as u32); }
    }
}

/// An open segment.
pub struct Segment {
    pub path: PathBuf, map: Mmap, ends: [usize; SECTIONS], pub totals: [u64; 3],
    pub ids: Vec<u32>, pub starts: Vec<u32>, pub removed: Vec<u32>,
    /// Site and its first page.
    sites: Vec<(u32, u32)>,
}

impl Shape for Segment {
    #[inline] fn units(&self, field: usize, p: u32) -> u32 {
        let p = p as usize;
        if field == TITLE || p + 1 >= self.starts.len() { return 1; }
        if field == TEXT { self.starts[p + 1] - self.starts[p] } else { self.run(self.starts[p + 1]) - self.run(self.starts[p]) }
    }
    #[inline] fn room(&self, p: u32, unit: u32) -> u32 { self.section(NORMS).get((self.starts.get(p as usize).copied().unwrap_or(0) + unit) as usize).map_or(1, |n| room(*n)) }
}

/// One word in one field of a segment.
pub struct Entry { pub field: usize, pub pages: u32, posts: u32, spread: u32, at: usize, len: usize, short: Option<List> }

impl Segment {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        // SAFETY: segments are written once and never changed.
        let map = unsafe { Mmap::map(&file)? };
        let tail = map.len().checked_sub((SECTIONS + FACTS + 1) * 8).context("short index file")?;
        let v: Vec<u64> = map[tail..].chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect();
        let ends: [usize; SECTIONS] = std::array::from_fn(|i| v[i] as usize);
        let f = &v[SECTIONS..];
        let (n, m) = (f[0] as usize, f[1] as usize);
        ensure!(f[FACTS] == MAGIC && ends.is_sorted() && ends[JUMPS] == tail && ends[CODES] == m * 8, "{} is damaged or from another version", path.display());
        let (mut at, mut ids, mut starts, mut removed, mut sites) = (0, Vec::with_capacity(n), Vec::with_capacity(n + 1), vec![], vec![]);
        let b = &map[ends[META - 1]..ends[META]];
        for _ in 0..unvarint(b, &mut at) {
            sites.push((unvarint(b, &mut at) as u32, ids.len() as u32));
            let mut last = 0;
            for _ in 0..unvarint(b, &mut at) { last += unvarint(b, &mut at) as u32; ids.push(last); }
        }
        starts.push(0);
        for i in 0..n { starts.push(starts[i] + unvarint(b, &mut at) as u32); }
        let mut last = 0;
        for _ in 0..unvarint(b, &mut at) { last += unvarint(b, &mut at) as u32; removed.push(last); }
        ensure!(ids.len() == n && starts[n] as usize == m, "{} is damaged", path.display());
        Ok(Self { path: path.to_owned(), map, ends, totals: [f[3], f[4], f[5]], ids, starts, removed, sites })
    }

    fn section(&self, i: usize) -> &[u8] { &self.map[if i == 0 { 0 } else { self.ends[i - 1] }..self.ends[i]] }
    pub fn passages(&self) -> u32 { self.starts[self.ids.len()] }
    /// Bytes by purpose, for the statistics command.
    pub fn sizes(&self) -> [(&'static str, usize); 4] {
        let s = |i| self.section(i).len();
        [("meaning codes", s(CODES) + s(REST) + s(SPOTS)), ("word lists", s(LISTS)), ("dictionary", s(DICT) + s(INDEX) + s(JUMPS)), ("passage facts", (FLAGS..=META).map(s).sum())]
    }

    /// First code word of every passage.
    pub fn filter(&self) -> &[u64] {
        // SAFETY: any bytes are valid integers, and the section starts the file.
        let (a, b, _) = unsafe { self.section(CODES).align_to::<u64>() };
        assert!(a.is_empty());
        b
    }
    pub fn codes(&self) -> Codes<'_> { Codes { seg: self, d: Decoder::new(&[]), ones: [0; 192], seen: 0, page: 0, next: 0, group: usize::MAX, done: [[0; 3]; TOGETHER] } }
    #[inline] pub fn norm(&self, x: u32) -> u8 { self.section(NORMS)[x as usize] }
    #[inline] pub fn title_norm(&self, page: u32) -> u8 { self.section(TITLES)[page as usize] }
    #[inline] pub fn heading_norm(&self, run: u32) -> u8 { self.section(HEADS)[run as usize] }
    pub fn kind(&self, x: u32) -> u8 {
        let b = &self.section(KINDS)[x as usize / 8 * 3..];
        (u32::from_le_bytes([b[0], b[1], b[2], 0]) >> (x % 8 * 3) & 7) as u8
    }
    #[inline] fn flags(&self, word: usize) -> u64 { self.section(FLAGS).get(word * 8..word * 8 + 8).map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap())) }
    #[inline] pub fn starts_heading(&self, x: u32) -> bool { self.flags(x as usize / 64) >> (x % 64) & 1 == 1 }
    /// Headings that begin before a passage.
    pub fn run(&self, x: u32) -> u32 {
        let (word, r) = (x as usize / 64, self.section(RANKS));
        let Some(base) = r.get(word / 8 * 4..word / 8 * 4 + 4) else { return self.section(HEADS).len() as u32 };
        let below: u32 = (word / 8 * 8..word).map(|w| self.flags(w).count_ones()).sum();
        u32::from_le_bytes(base.try_into().unwrap()) + below + (self.flags(word) & ((1 << (x % 64)) - 1)).count_ones()
    }
    /// A page without passages shares its start with the next one, which is the owner.
    pub fn page_of(&self, x: u32) -> u32 { self.starts.partition_point(|&s| s <= x) as u32 - 1 }
    pub fn site(&self, page: u32) -> u32 { self.sites[self.sites.partition_point(|s| s.1 <= page) - 1].0 }
    /// Sites in page order, each with its first page.
    pub fn site_runs(&self) -> &[(u32, u32)] { &self.sites }

    fn blocks(&self) -> usize { self.section(JUMPS).len() / 4 }
    fn block(&self, i: usize) -> (&[u8], usize, usize) {
        let at = u32::from_le_bytes(self.section(JUMPS)[i * 4..][..4].try_into().unwrap()) as usize;
        let b = &self.section(INDEX)[at..];
        let n = b[0] as usize + 1;
        let mut at = n;
        let (d, l) = (unvarint(b, &mut at), unvarint(b, &mut at));
        (&b[1..n], d as usize, l as usize)
    }

    pub fn find(&self, word: &str) -> Vec<Entry> {
        let mut t = self.terms_from(word);
        while t.next() { if t.word.as_slice() >= word.as_bytes() { break; } }
        if !word.is_empty() && t.word == word.as_bytes() { t.entries } else { vec![] }
    }

    /// Reads words in order, starting with the block that would hold `word`.
    fn terms_from(&self, word: &str) -> Terms<'_> {
        let (mut lo, mut hi) = (0, self.blocks());
        while lo < hi { let mid = (lo + hi) / 2; if self.block(mid).0 <= word.as_bytes() { lo = mid + 1; } else { hi = mid; } }
        Terms { seg: self, block: lo.saturating_sub(1), left: 0, d: Decoder::new(&[]), lists: 0, word: vec![], entries: vec![] }
    }

    pub fn cursor<'a>(&'a self, e: &'a Entry) -> Cursor<'a> { Cursor::new(self, e) }

    fn load(&self, e: &Entry) -> List {
        if let Some(l) = &e.short { return l.clone(); }
        let mut c = self.cursor(e);
        let mut out = List::default();
        for b in 0..c.blocks.len() {
            c.enter(b);
            c.open();
            let base = out.posts.len() as u32;
            out.pages.extend(&c.l.pages);
            out.ends.extend(c.l.ends.iter().map(|x| x + base));
            if e.field == TEXT { c.places(0); out.places.extend(&c.l.places); }
            out.posts.extend(&c.l.posts);
        }
        out
    }
}

struct Terms<'a> { seg: &'a Segment, block: usize, left: usize, d: Decoder<'a>, lists: usize, word: Vec<u8>, entries: Vec<Entry> }

impl Terms<'_> {
    fn next(&mut self) -> bool {
        self.entries.clear();
        if self.left == 0 {
            if self.block >= self.seg.blocks() { self.word.clear(); return false; }
            let (first, at, lists) = self.seg.block(self.block);
            let dict = &self.seg.section(DICT)[at..];
            (self.left, self.d, self.lists, self.word) = (dict[0] as usize, Decoder::new(&dict[1..]), lists, first.to_vec());
            self.block += 1;
        } else {
            let d = &mut self.d;
            let same = d.number(&TERM, SAME) as usize;
            let more = d.number(&TERM, MORE + same.min(3)).min(255) + 1;
            self.word.truncate(same);
            for _ in 0..more { let c = d.letter(self.word.last().copied().unwrap_or(0)); self.word.push(c); }
        }
        self.left = self.left.saturating_sub(1);
        let d = &mut self.d;
        let mask = d.symbol(TERM.first + MASK);
        for f in (0..3).filter(|f| mask >> f & 1 == 1) {
            let pages = d.number(&TERM, PAGES + f).saturating_add(1);
            let c = Contexts::new(f, self.seg.ids.len() as u32, pages);
            if pages <= SHORT {
                let mut l = List::default();
                read_pages(d, &c, pages as usize, 0, &mut l);
                read_posts(d, self.seg, &c, &mut l);
                if f == TEXT { read_places(d, self.seg, &mut l); }
                self.entries.push(Entry { field: f, pages, posts: l.posts.len() as u32, spread: 0, at: 0, len: 0, short: Some(l) });
                continue;
            }
            let posts = pages + d.number(&TERM, POSTS);
            let (at, len) = (self.lists, d.number(&TERM, BYTES) as usize);
            self.lists += len;
            let mut spread = posts;
            if f == TEXT { self.lists += d.number(&TERM, PLACES) as usize; } else { spread = pages + d.number(&TERM, SPREAD); }
            self.entries.push(Entry { field: f, pages, posts, spread, at, len, short: None });
        }
        true
    }
}

impl Entry {
    /// Passages that count as holding the word.
    pub fn passages(&self, s: &Segment) -> u32 {
        let Some(l) = &self.short else { return self.spread };
        match self.field {
            TEXT => self.posts,
            TITLE => l.pages.iter().map(|&p| s.units(TEXT, p)).sum(),
            _ => (0..l.pages.len()).map(|i| {
                let p = l.pages[i] as usize;
                below(s.starts[p]..s.starts[p + 1], |x| s.starts_heading(x), &l.posts[l.of(i)])
            }).sum(),
        }
    }
}

/// Walks one list in page order, reading only the blocks it needs.
pub struct Cursor<'a> {
    seg: &'a Segment, e: &'a Entry, c: Contexts,
    /// Last page, where the block starts, and where its positions start.
    blocks: Vec<(u32, usize, usize)>,
    block: usize, d: Decoder<'a>, l: List, i: usize, opened: bool, placed: bool,
}

impl<'a> Cursor<'a> {
    fn new(seg: &'a Segment, e: &'a Entry) -> Self {
        let mut s = Self { seg, e, c: Contexts::new(e.field, seg.ids.len() as u32, e.pages), blocks: vec![], block: 0, d: Decoder::new(&[]), l: List::default(), i: 0, opened: true, placed: true };
        if let Some(l) = &e.short { s.blocks.push((DONE - 1, 0, 0)); s.l = l.clone(); return s; }
        let (lists, n) = (seg.section(LISTS), (e.pages as usize).div_ceil(BLOCK));
        if n == 1 { s.blocks.push((DONE - 1, e.at, e.at + e.len)); } else {
            let (mut at, mut last, mut sum, mut places) = (e.at, 0, 0, e.at + e.len);
            for _ in 0..n {
                last += unvarint(lists, &mut at) as u32;
                let len = unvarint(lists, &mut at) as usize;
                s.blocks.push((last, sum, places));
                if e.field == TEXT { places += unvarint(lists, &mut at) as usize; }
                sum += len;
            }
            for b in &mut s.blocks { b.1 += at; }
        }
        s.enter(0);
        s
    }

    fn enter(&mut self, b: usize) {
        self.block = b;
        self.i = 0;
        if self.e.short.is_some() { return; }
        let n = (self.e.pages as usize - b * BLOCK).min(BLOCK);
        self.d = Decoder::new(&self.seg.section(LISTS)[self.blocks[b].1..]);
        read_pages(&mut self.d, &self.c, n, if b == 0 { 0 } else { self.blocks[b - 1].0 + 1 }, &mut self.l);
        (self.opened, self.placed) = (false, false);
    }
    fn open(&mut self) { if !self.opened { read_posts(&mut self.d, self.seg, &self.c, &mut self.l); self.opened = true; } }

    #[inline] pub fn page(&self) -> u32 { self.l.pages.get(self.i).copied().unwrap_or(DONE) }
    #[inline] pub fn next(&mut self) {
        self.i += 1;
        if self.i >= self.l.pages.len() && self.block + 1 < self.blocks.len() { self.enter(self.block + 1); }
    }
    pub fn seek(&mut self, page: u32) {
        if self.page() >= page { return; }
        if self.blocks[self.block].0 < page {
            let b = self.block + self.blocks[self.block..].partition_point(|x| x.0 < page);
            if b == self.blocks.len() { self.block = b - 1; self.i = self.l.pages.len(); return; }
            self.enter(b);
        }
        while self.page() < page { self.i += 1; }
    }
    /// Places on the current page: passage or heading number, and times.
    pub fn posts(&mut self) -> &[(u32, u32)] { self.open(); &self.l.posts[self.l.of(self.i)] }

    /// Positions of the word in one passage of the current page.
    pub fn places(&mut self, unit: u32) -> &[u32] {
        self.open();
        if !self.placed {
            let n = self.l.tokens(0..self.l.posts.len());
            let mut d = Decoder::new(&self.seg.section(LISTS)[self.blocks[self.block].2..]);
            self.l.places.clear();
            read_places(&mut d, self.seg, &mut self.l);
            debug_assert_eq!(n, self.l.places.len());
            self.placed = true;
        }
        let r = self.l.of(self.i);
        let Some(k) = self.l.posts[r.clone()].iter().position(|p| p.0 == unit).map(|k| r.start + k) else { return &[] };
        let from = self.l.tokens(0..k);
        &self.l.places[from..from + self.l.posts[k].1 as usize]
    }
}

/// Combine neighbouring segments, oldest first, keeping only living pages.
/// Pages removed from segments older than these stay on record unless there are none.
pub fn merge(path: &Path, from: &[(&Segment, &[u64])], oldest: bool) -> Result<()> {
    let mut order: Vec<(u32, u32, u32, u32)> = Vec::new();
    for (s, (seg, alive)) in from.iter().enumerate() {
        for (i, &(site, first)) in seg.sites.iter().enumerate() {
            let end = seg.sites.get(i + 1).map_or(seg.ids.len() as u32, |x| x.1);
            order.extend((first..end).filter(|&p| alive[p as usize / 64] >> (p % 64) & 1 == 1).map(|p| (site, seg.ids[p as usize], s as u32, p)));
        }
    }
    order.par_sort_unstable();
    let mut pages = Pages::new();
    let mut place: Vec<Vec<u32>> = from.iter().map(|s| vec![DONE; s.0.ids.len()]).collect();
    for (new, &(site, id, s, p)) in order.iter().enumerate() {
        let seg = from[s as usize].0;
        place[s as usize][p as usize] = new as u32;
        let (a, b) = (seg.starts[p as usize], seg.starts[p as usize + 1]);
        let (mut run, mut heading) = (seg.run(a), 0);
        for x in a..b {
            let first = seg.starts_heading(x);
            if first { let h = seg.heading_norm(run); pages.heads.push(h); heading = length(h); run += 1; }
            pages.first.push(first);
            pages.kinds.push(seg.kind(x));
            pages.norms.push(seg.norm(x));
            for (t, n) in pages.totals.iter_mut().zip([length(seg.title_norm(p)), heading, length(seg.norm(x))]) { *t += n as u64; }
        }
        pages.close(id, site, seg.title_norm(p));
    }
    // Stored lengths are rounded, so keep the exact sums while nothing was dropped.
    if order.len() == from.iter().map(|s| s.0.ids.len()).sum::<usize>() { pages.totals = std::array::from_fn(|i| from.iter().map(|s| s.0.totals[i]).sum()); }
    if !oldest {
        pages.removed = from.iter().flat_map(|s| s.0.removed.iter().copied()).collect();
        pages.removed.sort_unstable();
        pages.removed.dedup();
    }
    // Word ranges are cut where the largest segment has block boundaries.
    let big = from.iter().map(|s| s.0).max_by_key(|s| s.blocks()).context("nothing to merge")?;
    let mut cuts: Vec<String> = (0..big.blocks()).step_by(64).skip(1).map(|i| String::from_utf8_lossy(big.block(i).0).into_owned()).collect();
    cuts.insert(0, String::new());
    let ranges: Vec<(&str, Option<&str>)> = cuts.iter().enumerate().map(|(i, c)| (c.as_str(), cuts.get(i + 1).map(String::as_str))).collect();
    // Each source keeps its order, so every reader moves forward.
    let codes = || -> Box<dyn FnMut(usize, &mut Vec<Code>)> {
        let mut open: Vec<Codes> = from.iter().map(|s| s.0.codes()).collect();
        let order = &order;
        Box::new(move |p, out| {
            let (_, _, s, q) = order[p];
            let seg = from[s as usize].0;
            out.extend((seg.starts[q as usize]..seg.starts[q as usize + 1]).map(|x| open[s as usize].get(x)));
        })
    };
    write(path, &pages, codes, |put| {
        // A few ranges at a time keep memory bounded.
        for group in ranges.chunks(rayon::current_num_threads().max(1) * 2) {
            let done: Vec<Part> = group.par_iter().map(|&(a, b)| merge_range(&pages, from, &place, a, b)).collect();
            done.into_iter().try_for_each(&mut *put)?;
        }
        Ok(())
    })
}

fn merge_range(pages: &Pages, from: &[(&Segment, &[u64])], place: &[Vec<u32>], first: &str, end: Option<&str>) -> Part {
    let mut part = Part::default();
    let mut heads: BTreeMap<(Vec<u8>, usize), Terms> = BTreeMap::new();
    let inside = |w: &[u8]| end.is_none_or(|e| w < e.as_bytes());
    for (i, (seg, _)) in from.iter().enumerate() {
        let mut t = seg.terms_from(first);
        while t.next() {
            if t.word.as_slice() < first.as_bytes() { continue; }
            if inside(&t.word) { heads.insert((t.word.clone(), i), t); }
            break;
        }
    }
    while let Some((word, _)) = heads.keys().next().cloned() {
        let mut found: [Vec<(usize, List)>; 3] = Default::default();
        while heads.first_key_value().is_some_and(|x| x.0.0 == word) {
            let ((_, i), mut t) = heads.pop_first().unwrap();
            for e in &t.entries { found[e.field].push((i, t.seg.load(e))); }
            if t.next() && inside(&t.word) { heads.insert((t.word.clone(), i), t); }
        }
        let fields: [List; 3] = found.map(|lists| interleave(&lists, place));
        if fields.iter().any(|l| !l.pages.is_empty()) { part.add(pages, &String::from_utf8_lossy(&word), &fields); }
    }
    part.close();
    part
}

fn interleave(lists: &[(usize, List)], place: &[Vec<u32>]) -> List {
    let mut rows: Vec<(u32, usize, usize, usize)> = Vec::new();
    for (k, (i, l)) in lists.iter().enumerate() {
        let mut token = 0;
        for (j, &p) in l.pages.iter().enumerate() {
            let new = place[*i][p as usize];
            if new != DONE { rows.push((new, k, j, token)); }
            if !l.places.is_empty() { token += l.tokens(l.of(j)); }
        }
    }
    // Every input is already in order, so a stable sort only joins the runs.
    rows.sort();
    let mut out = List::default();
    for (new, k, j, token) in rows {
        let l = &lists[k].1;
        out.pages.push(new);
        out.posts.extend(&l.posts[l.of(j)]);
        out.ends.push(out.posts.len() as u32);
        if !l.places.is_empty() { out.places.extend(&l.places[token..token + l.tokens(l.of(j))]); }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(seed: u32) -> Doc {
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        let mut word = || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; let r = x % 4096; format!("w{}", r * r / 4096 / (1 + x % 7)) };
        let mut line = |n: usize| (0..n).map(|_| word()).collect::<Vec<_>>().join(" ");
        let title = line(3);
        let parts: Vec<(String, String)> = (0..seed % 70).map(|i| (format!("part {}", i / 3), line(5 + i as usize * 2))).collect();
        Doc::new(&title, parts.iter().enumerate().map(|(i, p)| (i as u8 % 8, p.0.as_str(), p.1.as_str(), [seed as u64, i as u64, (i as u64).wrapping_mul(seed as u64), !0 << (i % 60)])))
    }

    /// Everything a segment knows, by page id.
    fn dump(s: &Segment) -> BTreeMap<String, Vec<(u32, usize, Vec<(u32, u32)>, Vec<u32>)>> {
        let mut out = BTreeMap::new();
        let mut t = s.terms_from("");
        while t.next() {
            let mut rows = vec![];
            for e in &t.entries {
                let (l, mut token) = (s.load(e), 0);
                let mut c = s.cursor(e);
                for (i, &p) in l.pages.iter().enumerate() {
                    let posts = l.posts[l.of(i)].to_vec();
                    let n = if e.field == TEXT { l.tokens(l.of(i)) } else { 0 };
                    c.seek(p);
                    assert_eq!((c.page(), c.posts()), (p, &posts[..]));
                    rows.push((s.ids[p as usize], e.field, posts, l.places[token..token + n].to_vec()));
                    token += n;
                }
                c.seek(DONE - 1);
                assert_eq!(c.page(), DONE);
            }
            rows.sort();
            out.insert(String::from_utf8(t.word.clone()).unwrap(), rows);
        }
        out
    }

    #[test]
    fn merged_segments_equal_one_built_at_once() {
        let dir = std::env::temp_dir().join(format!("sift-segment-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let build = |name: &str, ids: &[(u32, u32)]| {
            let mut b = Builder::default();
            for &(id, seed) in ids { b.add(id, id % 5, doc(seed)); }
            b.write(&dir.join(name)).unwrap();
            Segment::open(&dir.join(name)).unwrap()
        };
        let all: Vec<(u32, u32)> = (1..1500).map(|i| (i, i * 3)).collect();
        let a = build("a", &all[..900]);
        let b = build("b", &all[800..]);
        let whole = build("c", &all);
        // Pages 801 to 900 are in both, and the newer copy wins.
        let mut living = vec![u64::MAX; a.ids.len().div_ceil(64)];
        for (i, &id) in a.ids.iter().enumerate() { if id > 800 { living[i / 64] &= !(1 << (i % 64)); } }
        merge(&dir.join("d"), &[(&a, &living), (&b, &vec![u64::MAX; b.ids.len().div_ceil(64)])], true).unwrap();
        let joined = Segment::open(&dir.join("d")).unwrap();
        assert_eq!((&joined.ids, &joined.starts), (&whole.ids, &whole.starts));
        assert!(dump(&joined) == dump(&whole));
        let mut codes = whole.codes();
        for x in 0..whole.passages() {
            assert_eq!((joined.kind(x), joined.norm(x), joined.run(x), joined.codes().get(x)), (whole.kind(x), whole.norm(x), whole.run(x), codes.get(x)));
            let (p, i) = (whole.page_of(x), (x - whole.starts[whole.page_of(x) as usize]) as u64);
            let seed = whole.ids[p as usize] as u64 * 3;
            assert_eq!(codes.get(x), [seed, i, i.wrapping_mul(seed), !0 << (i % 60)]);
        }
        for w in ["w1", "w700", "part"] {
            let n = |s: &Segment| s.find(w).iter().map(|e| (e.field, e.pages, e.passages(s))).collect::<Vec<_>>();
            assert_eq!(n(&joined), n(&whole));
            assert!(!n(&whole).is_empty());
        }
        assert!(whole.find("absent").is_empty() && whole.find("").is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lengths_round_down() {
        for n in 0..5_000 { let l = length(length_id(n)); assert!(l <= n && n - l <= n / 8, "{n} {l}"); }
        assert_eq!([39, 40, 47, 48, 56, 88, 152].map(length_id), [39, 40, 43, 44, 48, 56, 64]);
    }
}
