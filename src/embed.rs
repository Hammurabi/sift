//! Static multilingual embeddings: look up each token's vector and average.
//! No neural network runs at query or index time, so a CPU is enough.

use anyhow::{ensure, Context, Result};
use memmap2::Mmap;
use sha2::{Digest, Sha256};
use std::{fs, io::{Read, Write}, path::Path};
use tokenizers::Tokenizer;

pub const DIM: usize = 256;
pub type Vector = [f32; DIM];
/// Sign of every dimension. The first word alone is the 64-bit filter.
pub type Code = [u64; DIM / 64];

const REVISION: &str = "https://huggingface.co/minishlab/potion-multilingual-128M/resolve/73908c3438cf03b6a01bcb9611d62b23d0726f08";
const FILES: [(&str, &str); 2] = [
    ("tokenizer.json", "19f1909063da3cfe3bd83a782381f040dccea475f4816de11116444a73e1b6a1"),
    ("model.safetensors", "14b5eb39cb4ce5666da8ad1f3dc6be4346e9b2d601c073302fa0a31bf7943397"),
];

pub struct Embedder { tokens: Tokenizer, map: Mmap, start: usize, rows: usize, mean: Vector }

fn floats(raw: &[u8]) -> impl Iterator<Item = f32> + '_ { raw.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])) }

/// Fetch the model once, about 531 MB, and verify it before use.
pub fn download(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    for (name, want) in FILES {
        let path = dir.join(name);
        if path.exists() { continue; }
        eprintln!("Downloading the language model: {name}");
        let part = dir.join(format!("{name}.part"));
        let mut res = reqwest::blocking::Client::builder().timeout(None).build()?
            .get(format!("{REVISION}/{name}")).send()?.error_for_status()?;
        let mut file = fs::File::create(&part)?;
        let mut hash = Sha256::new();
        let mut buf = vec![0; 1 << 20];
        loop {
            let n = res.read(&mut buf)?;
            if n == 0 { break; }
            hash.update(&buf[..n]);
            file.write_all(&buf[..n])?;
        }
        file.sync_all()?;
        let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        ensure!(got == want, "{name} failed its checksum, try again");
        fs::rename(part, path)?;
    }
    Ok(())
}

impl Embedder {
    pub fn open(dir: &Path) -> Result<Self> {
        let tokens = Tokenizer::from_file(dir.join("tokenizer.json")).map_err(|e| anyhow::anyhow!("tokenizer: {e}"))?;
        let file = fs::File::open(dir.join("model.safetensors")).context("open model")?;
        // The file is only ever replaced by rename, never modified in place.
        let map = unsafe { Mmap::map(&file)? };
        let (start, rows) = {
            let model = safetensors::SafeTensors::deserialize(&map)?;
            let t = model.tensor("embeddings")?;
            ensure!(t.dtype() == safetensors::Dtype::F32 && t.shape().len() == 2 && t.shape()[1] == DIM, "unexpected model shape");
            (t.data().as_ptr() as usize - map.as_ptr() as usize, t.shape()[0])
        };
        // Directions shared by all words say nothing about meaning. Removing the
        // average of the most common ones makes each sign bit more informative.
        // Stored codes depend on this, so changing it requires a new index.
        let common = rows.min(50_000);
        let mut mean = [0f32; DIM];
        for row in map[start..start + common * DIM * 4].chunks_exact(DIM * 4) {
            for (m, x) in mean.iter_mut().zip(floats(row)) { *m += x / common as f32; }
        }
        Ok(Self { tokens, map, start, rows, mean })
    }

    pub fn embed(&self, text: &str) -> Vector {
        let mut sum = [0f32; DIM];
        let end = text.char_indices().nth(2_000).map_or(text.len(), |x| x.0);
        let Ok(enc) = self.tokens.encode_fast(&text[..end], false) else { return sum };
        let unknown = self.tokens.token_to_id("<unk>");
        for &id in enc.get_ids() {
            if Some(id) == unknown || id as usize >= self.rows { continue; }
            let at = self.start + id as usize * DIM * 4;
            for ((s, x), m) in sum.iter_mut().zip(floats(&self.map[at..at + DIM * 4])).zip(&self.mean) { *s += x - m; }
        }
        let norm = sum.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 { sum.iter_mut().for_each(|x| *x /= norm); }
        sum
    }
}

pub fn code(v: &Vector) -> Code {
    let mut out = [0; DIM / 64];
    for (i, x) in v.iter().enumerate() { out[i / 64] |= u64::from(*x > 0.0) << (i % 64); }
    out
}

/// Scores codes against a full-precision query with 32 table lookups each.
pub struct Scorer(Box<[[f32; 256]; DIM / 8]>);

impl Scorer {
    pub fn new(q: &Vector) -> Self {
        let mut t = Box::new([[0f32; 256]; DIM / 8]);
        let scale = q.iter().map(|x| x.abs()).sum::<f32>().max(1e-9);
        for (b, row) in t.iter_mut().enumerate() {
            for (v, cell) in row.iter_mut().enumerate() {
                *cell = (0..8).map(|i| if v >> i & 1 == 1 { q[b * 8 + i] } else { -q[b * 8 + i] }).sum::<f32>() / scale;
            }
        }
        Self(t)
    }
    /// From -1 to 1.
    pub fn score(&self, c: &Code) -> f32 {
        c.iter().flat_map(|w| w.to_le_bytes()).zip(self.0.iter()).map(|(b, row)| row[b as usize]).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scores_match_the_definition() {
        let mut v = [0f32; DIM];
        for (i, x) in v.iter_mut().enumerate() { *x = ((i * 37 % 101) as f32 - 50.0) / 50.0; }
        let c = code(&v);
        assert!((Scorer::new(&v).score(&c) - 1.0).abs() < 1e-4);
        let flipped = c.map(|w| !w);
        assert!((Scorer::new(&v).score(&flipped) + 1.0).abs() < 1e-4);
    }
}
