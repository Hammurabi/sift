//! Builds model/pages.sqz from pages written by `sift export`.
//!
//! usage: sift-train OLD.sqz NEW.sqz [--hold] [--mb 32] pages.jsonl...
//!        sift-train lists NEW.bin MODEL_FOLDER pages.jsonl...
//!
//! --hold keeps every page of 8% of the sites out of training and measures on
//! them. Without it only single pages are held out, and all sites are learned.
//! Needs roughly 70 GB of memory for 280 million tokens.

#[allow(dead_code)]
#[path = "../../src/squeeze.rs"]
mod squeeze;
#[path = "../../src/tokens.rs"]
mod tokens;
mod tree;
mod lists;
#[allow(dead_code)]
#[path = "../../src/embed.rs"]
mod embed;
#[allow(dead_code)]
#[path = "../../src/rans.rs"]
mod rans;
#[allow(dead_code)]
#[path = "../../src/segment.rs"]
mod segment;
#[path = "../../src/words.rs"]
mod words;

use anyhow::{ensure, Context, Result};
use rayon::prelude::*;
use squeeze::*;
use std::{borrow::Cow, collections::{HashMap, HashSet}, io::BufRead, time::Instant};

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Training pages keep only their symbols, measured ones also their text.
pub struct Doc { group: String, lang: String, parts: Parts, pub syms: Vec<u32> }

fn hash(s: &str) -> u64 { s.bytes().fold(1, |h, b| fold(h, b as u64 + 1)) >> 16 }

struct Split { train: Vec<Doc>, tune: Vec<Doc>, test: Vec<Doc> }

fn load(files: &[String], hold: bool, m: &Model) -> Result<Split> {
    let mut out = Split { train: vec![], tune: vec![], test: vec![] };
    let mut seen = HashSet::new();
    for f in files {
        let name = std::path::Path::new(f).file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let mut lines = std::io::BufReader::with_capacity(1 << 24, std::fs::File::open(f).with_context(|| f.clone())?).lines();
        let (mut sites, mut tune, mut known, mut new) = (HashSet::new(), 0, 0, 0);
        loop {
            let batch = lines.by_ref().take(50_000).collect::<std::io::Result<Vec<_>>>()?;
            if batch.is_empty() { break; }
            let docs: Vec<(String, String, Doc)> = batch.par_iter().filter_map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).ok()?;
                let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
                let parts: Parts = serde_json::from_value(v["passages"].clone()).ok()?;
                let syms = m.symbols(&parts);
                Some((s("url"), s("site"), Doc { group: name.clone(), lang: s("lang"), parts, syms }))
            }).collect();
            for (url, site, mut d) in docs {
                if !seen.insert(d.syms.iter().fold(0, |h, &s| fold(h, s as u64 + 1))) { continue; }
                let (u, s) = (hash(&url) % 100, hash(&site) % 100);
                sites.insert(site);
                // A file from a single source has no new sites to hold out.
                if hold && s < 8 && sites.len() > 1 {
                    if new < 6_000 { new += 1; d.group += ", new sites"; out.test.push(d); }
                } else if u < 2 && known < 3_000 { known += 1; out.test.push(d);
                } else if u < 6 && tune < 3_000 { tune += 1; d.parts.clear(); out.tune.push(d);
                } else { d.parts.clear(); out.train.push(d); }
            }
        }
        eprintln!("{name}: {} training, {} tuning and {} test pages so far", out.train.len(), out.tune.len(), out.test.len());
    }
    ensure!(out.train.len() > 100 && out.tune.len() > 10, "not enough pages");
    // Mixing weights are learned in order, so no source may come last as a block.
    out.tune.sort_by_key(|d| d.syms.iter().fold(7, |h, &s| fold(h, s as u64)));
    Ok(out)
}

fn logit(p: f64) -> f64 { (p / (1.0 - p)).ln() }
fn code(p: f64) -> u8 { ((logit(p.clamp(1e-7, 1.0 - 1e-7)) * 256.0 / 88.0).round() as i32 + 32).clamp(1, 63) as u8 }
fn level(code: usize) -> f64 { 1.0 / (1.0 + (-(code as f64 - 32.0) * 88.0 / 256.0).exp()) }
fn p16(p: f64) -> u16 { (p * 65536.0).round().clamp(1.0, 65535.0) as u16 }

/// A statistic worth keeping, with the bits it saves on the training pages.
struct Entry { key: u64, gain: f32, code: u8 }

struct Table { keys: Vec<u64>, values: Vec<u16> }
impl Table {
    fn new(n: usize) -> Self { Self { keys: vec![0; n * 3 / 2 + 16], values: vec![0; n * 3 / 2 + 16] } }
    fn slot(&self, k: u64) -> usize {
        let mut i = ((k as u128 * self.keys.len() as u128) >> 64) as usize;
        while self.keys[i] != 0 && self.keys[i] != k { i = (i + 1) % self.keys.len(); }
        i
    }
    fn get(&self, k: u64) -> Option<u16> { let i = self.slot(k); (self.keys[i] == k).then(|| self.values[i]) }
    fn put(&mut self, k: u64, v: u16) { let i = self.slot(k); self.keys[i] = k; self.values[i] = v; }
}

fn pieces<'a, T>(mut v: &'a mut [T], at: &[usize]) -> Vec<&'a mut [T]> {
    at.windows(2).map(|w| { let (a, b) = std::mem::take(&mut v).split_at_mut(w[1] - w[0]); v = b; a }).collect()
}

/// Count every step in every context. Each longer context starts from the
/// estimate of the shorter one, and is kept only for the bits it saves on top.
fn count(docs: &[Doc], tree: &Tree) -> (Vec<u8>, Vec<Entry>) {
    let mut at = vec![0];
    for d in docs { at.push(at.last().unwrap() + d.syms.iter().map(|&s| tree.of(s).len()).sum::<usize>()); }
    let steps = *at.last().unwrap();
    eprintln!("{} million tokens, {} million steps", docs.iter().map(|d| d.syms.len()).sum::<usize>() / 1_000_000, steps / 1_000_000);
    let mut plain = vec![[0.4f64; 2]; tree.child.len()];
    for d in docs { for &s in &d.syms { for &e in tree.of(s) { plain[(e >> 1) as usize][(e & 1) as usize] += 1.0; } } }
    let plain: Vec<f64> = plain.iter().map(|c| c[1] / (c[0] + c[1])).collect();
    let mut guess = vec![0u16; steps];
    pieces(&mut guess, &at).into_par_iter().zip(docs).for_each(|(g, d)| {
        for (g, &e) in g.iter_mut().zip(d.syms.iter().flat_map(|&s| tree.of(s))) { *g = p16(plain[(e >> 1) as usize]); }
    });
    let mut kept = vec![];
    let mut one = vec![];
    // Context, and how many observations the shorter context's estimate is worth.
    for (context, prior) in [(0usize, 3.0), (1, 2.0), (5, 1.5), (2, 1.5), (3, 1.0), (4, 0.8)] {
        let t = Instant::now();
        // The skipping context and the two-token context both build on one token.
        if context == 5 { one = guess.clone(); }
        if context == 2 { guess = std::mem::take(&mut one); }
        let each = |d: &Doc, f: &mut dyn FnMut(u64, u32)| {
            let lang = LANGS.iter().position(|x| *x == d.lang).map_or(0, |i| i + 1) as u8;
            for (i, &s) in d.syms.iter().enumerate() {
                let c = contexts(&d.syms[i.saturating_sub(4)..i], lang)[context];
                for &e in tree.of(s) { f(key(c, tree.group[(e >> 1) as usize]), e & 1); }
            }
        };
        let shards = steps / 900_000_000 + 1;
        let shard_of = |k: u64| (k >> 16) as usize % shards;
        let before = kept.len();
        let mut tables = vec![];
        for shard in 0..shards {
            let size = docs.len().div_ceil(192);
            let lists: Vec<Vec<u128>> = docs.par_chunks(size).enumerate().map(|(c, chunk)| {
                let mut v = vec![];
                for (j, d) in chunk.iter().enumerate() {
                    let mut i = at[c * size + j];
                    each(d, &mut |k, bit| { if shard_of(k) == shard { v.push((k as u128) << 64 | (guess[i] as u128) << 1 | bit as u128); } i += 1; });
                }
                v
            }).collect();
            let mut all = Vec::with_capacity(lists.iter().map(Vec::len).sum());
            for l in lists { all.extend_from_slice(&l); }
            all.par_sort_unstable();
            let same = |a: &u128, b: &u128| a >> 64 == b >> 64;
            let mut cuts = vec![0];
            for i in 1..96 { let mut j = (all.len() * i / 96).max(*cuts.last().unwrap()); while j > 0 && j < all.len() && same(&all[j], &all[j - 1]) { j += 1; } cuts.push(j); }
            cuts.push(all.len());
            type Found = (Vec<Entry>, Vec<(u64, u16)>);
            let found: Vec<Found> = cuts.par_windows(2).map(|w| {
                let mut out: Found = Default::default();
                for run in all[w[0]..w[1]].chunk_by(same) {
                    if run.len() < 2 { continue; }
                    let n = run.len() as f64;
                    let ones = run.iter().filter(|e| *e & 1 == 1).count() as f64;
                    let low = run.iter().map(|e| (*e as u64 >> 1 & 0xffff) as f64).sum::<f64>() / n / 65536.0;
                    let p = (ones + prior * low) / (n + prior);
                    let gain = ones * (p / low).log2() + (n - ones) * ((1.0 - p) / (1.0 - low)).log2() - 1.0;
                    let key = (run[0] >> 64) as u64;
                    if gain > 4.0 { out.0.push(Entry { key, gain: gain as f32, code: code(p) }); }
                    out.1.push((key, p16(p)));
                }
                out
            }).collect();
            drop(all);
            let mut table = Table::new(found.iter().map(|f| f.1.len()).sum());
            for (entries, estimates) in found { kept.extend(entries); for (k, p) in estimates { table.put(k, p); } }
            tables.push(table);
        }
        pieces(&mut guess, &at).into_par_iter().zip(docs).for_each(|(g, d)| {
            let mut i = 0;
            each(d, &mut |k, _| { if let Some(p) = tables[shard_of(k)].get(k) { g[i] = p; } i += 1; });
        });
        eprintln!("context {context}: {} million useful, {:.0}s", (kept.len() - before) / 1_000_000, t.elapsed().as_secs_f64());
    }
    kept.par_sort_unstable_by(|a, b| b.gain.total_cmp(&a.gain).then(a.key.cmp(&b.key)));
    (plain.into_iter().map(code).collect(), kept)
}

/// Fill the table with the best statistics, then learn on the tuning pages what
/// each code means in practice and how far to trust each input.
fn fit(old: Model, tree: Tree, base: Vec<u8>, entries: &[Entry], mb: usize, tune: &[Doc]) -> Model {
    let squash = (-LIMIT..=LIMIT).map(|x| (65536.0 / (1.0 + (-x as f64 / 256.0).exp())).round().clamp(2.0, 65534.0) as u16).collect();
    let mut maps = [[0i16; 64]; STATES];
    for m in &mut maps[..=STATIC] { for (q, x) in m.iter_mut().enumerate() { *x = (logit(level(q)) * 256.0) as i16; } }
    let mut m = Model { words: old.words, tree, base, rows: Cow::Owned(vec![Row::default(); (mb << 20) / 16]), maps, weights: vec![[6000; INPUTS]; SETS * CHOICES], squash, rate: 0 };
    let room = m.rows.len() * 8 * 93 / 100;
    let mut used = 0;
    for e in entries {
        if used == room { break; }
        let (r, check) = m.place(e.key);
        if let Some(x) = m.rows.to_mut()[r].0.iter_mut().find(|x| **x == 0) { *x = check << 6 | e.code as u16; used += 1; }
    }
    eprintln!("{used} statistics kept of {}", entries.len());
    type Counts = Vec<[[f64; 2]; 64]>;
    let none = || -> Counts { vec![[[0.0; 2]; 64]; STATES] };
    let seen = tune.par_iter().map(|d| {
        let mut c = none();
        Run::new(&m, header(&d.lang, d.syms.len())).drive(&d.syms, |r, bit| for (i, &s) in r.states.iter().enumerate() {
            let bit = if i == STATES - 1 { u32::from(r.expected == bit) } else { bit };
            c[i][s as usize][bit as usize] += 1.0;
        });
        c
    }).reduce(none, |mut a, b| { for (a, b) in a.iter_mut().flatten().flatten().zip(b.iter().flatten().flatten()) { *a += b; } a });
    for i in 0..STATES {
        for q in 0..64 {
            let (prior, weight) = if i <= STATIC { (level(q), 30.0) } else if i < STATES - 1 { ((q & 7) as f64 + 0.4, 10.0) } else { (0.6, 10.0) };
            let prior = if i > STATIC && i < STATES - 1 { prior / ((q >> 3) as f64 + (q & 7) as f64 + 0.8) } else { prior };
            let c = seen[i][q];
            m.maps[i][q] = (logit(((c[1] + weight * prior) / (c[0] + c[1] + weight)).clamp(2e-5, 1.0 - 2e-5)) * 256.0).round() as i16;
        }
        // Zero means nothing known, and must not push either way.
        if i > 0 { m.maps[i][0] = 0; }
    }
    let mut weights = m.weights.clone();
    for rate in [300, 120, 60, 30] {
        for d in tune {
            let mut r = Run::new(&m, header(&d.lang, d.syms.len()));
            (r.weights, r.rate) = (Cow::Owned(weights), rate);
            r.drive(&d.syms, |_, _| {});
            weights = r.weights.into_owned();
        }
    }
    (m.weights, m.rate) = (weights, 200);
    m
}

fn save(m: &Model, path: &str) -> Result<()> {
    let mut h: Vec<u8> = vec![];
    h.extend((m.words.bytes.len() as u32).to_le_bytes());
    h.extend(&m.words.bytes);
    h.extend((m.tree.child.len() as u32).to_le_bytes());
    h.extend(m.tree.child.iter().flatten().flat_map(|x| x.to_le_bytes()));
    h.extend(&m.base);
    h.extend(m.maps.iter().flatten().flat_map(|x| x.to_le_bytes()));
    h.extend(m.weights.iter().flatten().flat_map(|x| x.to_le_bytes()));
    h.extend(m.squash.iter().flat_map(|x| x.to_le_bytes()));
    h.extend(m.rate.to_le_bytes());
    let z = zstd::bulk::compress(&h, 19)?;
    let mut f = b"SQZ1".to_vec();
    for n in [z.len(), h.len(), m.rows.len()] { f.extend((n as u32).to_le_bytes()); }
    f.extend(z);
    f.resize(f.len().next_multiple_of(64), 0);
    f.extend(m.rows.iter().flat_map(|r| r.0).flat_map(u16::to_le_bytes));
    Ok(std::fs::write(path, f)?)
}

/// Bytes per page for this codec and for common ones on the same text.
fn report(m: &Model, test: &[Doc]) {
    let mut groups: HashMap<&str, Vec<&Doc>> = HashMap::new();
    for d in test { groups.entry(&d.group).or_default().push(d); }
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|g| g.0);
    println!("{:<20}{:>8}{:>10}{:>14}{:>10}{:>10}", "bytes per page", "pages", "text", "zstd, 32 KB", "zstd 19", "SIFT");
    for (name, docs) in groups {
        let text: Vec<Vec<u8>> = docs.iter().map(|d| {
            let (mut v, mut heading) = (vec![], "");
            for (k, h, t) in &d.parts { if h != heading { v.push(9); v.extend(h.as_bytes()); heading = h; } v.push(*k as u8); v.extend(t.as_bytes()); }
            v
        }).collect();
        let mut blocks = vec![vec![]];
        for t in &text { if blocks.last().unwrap().len() > 32_768 { blocks.push(vec![]); } blocks.last_mut().unwrap().extend(t); }
        let zstd = |v: &[Vec<u8>], level| v.par_iter().map(|b| zstd::bulk::compress(b, level).unwrap().len()).sum::<usize>() / docs.len();
        let packed: usize = docs.par_iter().map(|d| { let p = m.pack(&d.parts, &d.lang); assert!(m.unpack(&p).unwrap() == d.parts, "page changed"); p.len() }).sum();
        println!("{name:<20}{:>8}{:>10}{:>14}{:>10}{:>10}", docs.len(), text.iter().map(Vec::len).sum::<usize>() / docs.len(), zstd(&blocks, 9), zstd(&text, 19), packed / docs.len());
    }
    let packed: Vec<_> = test.iter().step_by(test.len() / 300 + 1).map(|d| m.pack(&d.parts, &d.lang)).collect();
    let t = Instant::now();
    for p in &packed { m.unpack(p).unwrap(); }
    println!("{:.2} ms to read one page", t.elapsed().as_secs_f64() * 1e3 / packed.len() as f64);
}

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "lists") { return { ensure!(args.len() > 3, "usage: sift-train lists NEW.bin MODEL_FOLDER pages.jsonl..."); lists::run(&args[1], &args[2], &args[3..]) }; }
    let hold = args.iter().position(|a| a == "--hold").map(|i| args.remove(i)).is_some();
    let mb = args.iter().position(|a| a == "--mb").map(|i| { args.remove(i); args.remove(i).parse() }).transpose()?.unwrap_or(32);
    ensure!(args.len() >= 3, "usage: sift-train OLD.sqz NEW.sqz [--hold] [--mb 32] pages.jsonl...");
    let old = Model::load(std::fs::read(&args[0])?.leak())?;
    let data = load(&args[2..], hold, &old)?;
    let mut counts = vec![1u64; old.end() as usize + 1];
    for d in &data.train { for &s in &d.syms { counts[s as usize] += 8; } }
    let tree = tree::build(&data.train, &counts)?;
    let (base, entries) = count(&data.train, &tree);
    drop(data.train);
    let m = fit(old, tree, base, &entries, mb, &data.tune);
    save(&m, &args[1])?;
    println!("New model");
    report(&m, &data.test);
    // The same pages with the model this one replaces, for a fair comparison.
    println!("Old model");
    report(&Model::load(std::fs::read(&args[0])?.leak())?, &data.test);
    Ok(())
}
