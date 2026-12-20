//! Builds model/lists.bin: how often each number occurs in real word lists.

use crate::{rans::{save, shapes}, segment::{Builder, Doc}, embed::{code, Embedder}};
use anyhow::{ensure, Context, Result};
use rayon::prelude::*;
use std::{io::BufRead, path::Path};

/// Pages per segment. Crawls write small ones and merging makes large ones.
const SIZES: [usize; 3] = [2_000, 20_000, 200_000];

pub fn run(out: &str, words: &str, files: &[String]) -> Result<()> {
    ensure!(!files.is_empty(), "usage: sift-train lists OUT.bin MODEL pages.jsonl...");
    let model = Embedder::open(Path::new(words))?;
    let mut counts: Vec<Vec<u64>> = shapes().map(|g| vec![0; g.symbols]).collect();
    let mut open: Vec<(Builder, usize)> = SIZES.iter().map(|_| Default::default()).collect();
    let mut id = 0;
    for f in files {
        let mut lines = std::io::BufReader::with_capacity(1 << 24, std::fs::File::open(f).with_context(|| f.clone())?).lines();
        loop {
            let batch = lines.by_ref().take(4_000).collect::<std::io::Result<Vec<_>>>()?;
            if batch.is_empty() { break; }
            let docs: Vec<(u32, Vec<Doc>)> = batch.par_iter().filter_map(|l| {
                let v: serde_json::Value = serde_json::from_str(l).ok()?;
                let site = v["site"].as_str().or_else(|| v["url"].as_str()?.split('/').nth(2)).unwrap_or("");
                let site = site.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
                let parts: Vec<(u8, &str, &str)> = v["passages"].as_array()?.iter().filter_map(|p| Some((p[0].as_u64()? as u8, p[1].as_str()?, p[2].as_str()?))).collect();
                let title = v["title"].as_str().unwrap_or("");
                let codes: Vec<_> = parts.iter().map(|p| code(&model.embed(&if p.2 == title { title.to_owned() } else { format!("{title}. {}. {}", p.1, p.2) }))).collect();
                let doc = || Doc::new(title, parts.iter().zip(&codes).map(|(p, c)| (p.0, p.1, p.2, *c)));
                Some((site, SIZES.iter().map(|_| doc()).collect()))
            }).collect();
            for (site, docs) in docs {
                id += 1;
                for ((b, size), d) in open.iter_mut().zip(SIZES).zip(docs) {
                    b.0.add(id, site, d);
                    b.1 += 1;
                    if b.1 == size { std::mem::take(b).0.store(Path::new(""), Some(&mut counts))?; }
                }
            }
        }
    }
    for (b, n) in open { if n > 0 { b.store(Path::new(""), Some(&mut counts))?; } }
    let bytes = save(&counts);
    println!("{id} pages, {} numbers, {} bytes", counts.iter().flatten().sum::<u64>(), bytes.len());
    Ok(std::fs::write(out, bytes)?)
}
