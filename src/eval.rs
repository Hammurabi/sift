//! Retrieval quality on judged questions, through the same code as live search.

use crate::{embed::Embedder, import::Loader, index::{Index, Mode}, query::Ask, sources::Sources, store::{Reader, Writer}};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{collections::{HashMap, HashSet}, path::Path, sync::Arc};

/// Reads the BEIR layout: corpus.jsonl, queries.jsonl and qrels/test.tsv.
pub fn run(dir: &Path, data: &Path, model: Arc<Embedder>, sources: &Arc<Sources>) -> Result<()> {
    ensure!(!dir.join("pages.db").exists(), "eval needs a new --dir");
    let index = Arc::new(Index::open(&dir.join("index"))?);
    let address = |id: &str| format!("https://eval.example/{id}");
    let corpus = dir.join("corpus.jsonl");
    let text = std::fs::read_to_string(data.join("corpus.jsonl")).context("read corpus.jsonl")?;
    let lines = text.lines().map(|l| {
        let mut v: Value = serde_json::from_str(l)?;
        let url = address(v["_id"].as_str().context("corpus _id")?);
        v["url"] = url.into();
        Ok(v.to_string())
    }).collect::<Result<Vec<_>>>()?;
    std::fs::write(&corpus, lines.join("\n"))?;
    let mut load = Loader::new(Writer::open(dir, index.clone(), 256)?, &model, sources, Arc::default(), usize::MAX);
    load.jsonl(&corpus)?;
    let kept = load.kept;
    load.sink.finish()?;
    let reader = Reader::new(dir, index.clone(), model, sources.clone())?;
    let mut judged: HashMap<String, HashSet<String>> = HashMap::new();
    for l in std::fs::read_to_string(data.join("qrels/test.tsv"))?.lines().skip(1) {
        let c: Vec<_> = l.split('\t').collect();
        if c.len() == 3 && c[2] != "0" { judged.entry(c[0].into()).or_default().insert(address(c[1])); }
    }
    let questions: Vec<(String, String)> = std::fs::read_to_string(data.join("queries.jsonl"))?.lines().filter_map(|l| {
        let v: Value = serde_json::from_str(l).ok()?;
        Some((v["_id"].as_str()?.to_owned(), v["text"].as_str()?.to_owned()))
    }).filter(|q| judged.contains_key(&q.0)).collect();
    ensure!(!questions.is_empty(), "no judged questions");
    println!("{} documents, {} passages, {} questions", kept, index.snapshot().passages(), questions.len());
    println!("{:<10} {:>8} {:>8} {:>8} {:>9} {:>9}", "mode", "nDCG@10", "R@10", "top 1", "p50 ms", "p95 ms");
    for mode in [Mode::Keywords, Mode::Filter, Mode::Vectors, Mode::Hybrid] {
        let (mut ndcg, mut recall, mut first, mut ms) = (0.0, 0.0, 0.0, Vec::new());
        for (id, q) in &questions {
            // Judged questions are plain text, so none of it is read as a filter.
            let a = reader.search(&Ask { text: q.clone(), ..Ask::default() }, 10, 0, mode, false)?;
            ms.push(a.elapsed_ms);
            let want = &judged[id];
            let gain = |i: usize| 1.0 / ((i + 2) as f64).log2();
            let got: Vec<usize> = a.results.iter().enumerate().filter(|(_, r)| want.contains(&r.url)).map(|x| x.0).collect();
            ndcg += got.iter().map(|&i| gain(i)).sum::<f64>() / (0..want.len().min(10)).map(gain).sum::<f64>();
            recall += got.len() as f64 / want.len() as f64;
            first += f64::from(u8::from(got.first() == Some(&0)));
        }
        ms.sort_by(f64::total_cmp);
        let n = questions.len() as f64;
        println!("{:<10} {:>8.4} {:>8.4} {:>8.4} {:>9.2} {:>9.2}", format!("{mode:?}").to_lowercase(), ndcg / n, recall / n, first / n, ms[ms.len() / 2], ms[ms.len() * 95 / 100]);
    }
    Ok(())
}
