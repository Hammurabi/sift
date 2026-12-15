//! Native, persistent OR-query adapter for benchmarks/suite. No network client.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use sift::query::{retrieval_ids, search, Search};
use sift::store::{Document, Outcome, Store};
use std::io::{self, BufRead, Write};
use std::path::Path;

fn ingest(store: &mut Store, path: &Path, variant: &str) -> Result<()> {
    let sparse = matches!(variant, "discovery" | "balanced" | "impact" | "exact");
    sift::tokens::configure(variant == "tokens" || sparse);
    if variant == "discovery" { sift::store::density::configure(640, 3)?; }
    if variant == "balanced" { sift::store::density::configure_balanced(896, 3)?; }
    if matches!(variant, "impact" | "exact") {
        sift::store::density::configure_impact(800, 3)?;
    }
    let tier = if sparse { "auto" } else { "full" };
    let direct = variant == "direct";
    let rows = if direct { 4096 } else { 512 };
    let mut expected: i64 = store.db.query_row(
        "SELECT coalesce(max(id),0) FROM docs", [], |row| row.get(0))?;
    let mut batch = Vec::with_capacity(rows);
    let write = |store: &mut Store, batch| -> Result<()> {
        let outcomes = if direct { store.put_direct_batch(batch)? } else { store.put_batch(batch)? };
        ensure!(outcomes.iter().all(|v| *v == Outcome::Indexed), "fixture rejected or deduplicated");
        Ok(())
    };
    for line in io::BufReader::new(std::fs::File::open(path)?).lines() {
        let line = line?;
        let mut fields = line.split('\t');
        let id: i64 = fields.next().context("missing id")?.parse()?;
        expected += 1;
        ensure!(id == expected, "non-contiguous external IDs");
        let url = fields.next().context("missing URL")?;
        let title = fields.next().context("missing title")?;
        let text = fields.next().context("missing text")?;
        ensure!(fields.next().is_none() && url == format!("https://bench.example/{id}"), "bad TSV row");
        let mut doc = Document {
            url: url.into(), title: title.into(), text: text.into(), tier: tier.into(),
            timestamp: 1_790_000_000, ..Default::default()
        };
        if sparse { sift::store::density::auto_quality(&mut doc); }
        batch.push(doc);
        if batch.len() == rows {
            write(store, std::mem::replace(&mut batch, Vec::with_capacity(rows)))?;
        }
    }
    if !batch.is_empty() { write(store, batch)?; }
    store.pack()?;
    if variant == "mapped" { sift::segments::build(&store.db)?; }
    let valid: bool = store.db.query_row(
        "SELECT count(*)=? AND count(*)=max(id) AND min(id)=1 FROM docs",
        [expected], |r| r.get(0))?;
    ensure!(valid, "internal IDs differ from external IDs");
    Ok(())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Request {
    Fields(i64),
    Query(Vec<String>, usize),
}

fn query(store: &Store, words: Vec<String>, limit: usize) -> Result<Vec<i64>> {
    ensure!((1..=100).contains(&limit) && (1..=8).contains(&words.len()), "invalid query");
    let q = words.join(" OR ");
    let tx = store.db.unchecked_transaction()?;
    // The writer can commit a mutable tail while a mixed workload runs.
    // Test and read within the same snapshot.
    let packed = tx.prepare_cached(
        "SELECT 1 FROM packed_state WHERE id=1 AND pending=0 AND stale=0")?.exists([])?;
    let ids = if packed {
        retrieval_ids(&tx, &q, limit)?.into_iter().map(|(id, _)| id).collect()
    } else {
        let result = search(&tx, &Search { q, limit, lexical: true, ..Default::default() })?;
        result["results"].as_array().context("missing results")?.iter()
            .map(|hit| hit["id"].as_i64().context("missing result ID"))
            .collect::<Result<Vec<_>>>()?
    };
    tx.commit()?;
    Ok(ids)
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    ensure!(args.len() == 2 || args.len() == 4, "benchmark_reader DIR [TSV POLICY]");
    let dir = Path::new(&args[1]);
    sift::memory::configure(1024, 1, 0, 0);
    let policy = std::env::var("BENCH_POLICY").unwrap_or_default();
    sift::segments::configure(policy != "uncached", policy == "mapped");
    if args.len() == 4 {
        return ingest(&mut Store::open(dir, None)?, Path::new(&args[2]),
                      args[3].to_str().context("invalid policy")?);
    }
    let store = Store::reader(dir)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    writeln!(out, "{}", env!("CARGO_PKG_VERSION"))?;
    out.flush()?;
    for line in io::stdin().lock().lines() {
        match serde_json::from_str::<Request>(&line?)? {
            Request::Fields(id) => serde_json::to_writer(&mut out, &store.retained(id)?)?,
            Request::Query(words, k) => serde_json::to_writer(&mut out, &query(&store, words, k)?)?,
        }
        writeln!(out)?;
        out.flush()?;
    }
    Ok(())
}
