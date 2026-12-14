//! Bounded link graph and weighted PageRank. A graph rebuild is explicit.
//! Source IDs cascade on deletion. Targets are 128-bit hashes of canonical
//! URLs, so links resolve across out-of-order imports and ID replacements.
use crate::store::{canonical_url, Document};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use url::Url;

const DAMPING: f64 = 0.85;
const FANOUT: usize = 16;
const EDGE: usize = 17;

pub fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS ranks(
            id INTEGER PRIMARY KEY REFERENCES docs(id) ON DELETE CASCADE,
            seo REAL NOT NULL CHECK(seo BETWEEN 0 AND 1),
            pagerank REAL NOT NULL CHECK(pagerank BETWEEN 0 AND 1),
            identity BLOB NOT NULL UNIQUE CHECK(length(identity)=16),
            signals INTEGER NOT NULL,
            links BLOB CHECK(length(links)<=272 AND length(links)%17=0)
        );
        CREATE INDEX IF NOT EXISTS rank_sources ON ranks(id) WHERE links IS NOT NULL;",
    )?;
    Ok(())
}

fn fingerprint(url: &str) -> [u8; 16] {
    let mut key = [0; 16];
    key.copy_from_slice(&blake3::hash(url.as_bytes()).as_bytes()[..16]);
    key
}

// Store the observations used by this deliberately small on-page heuristic.
// Reconstructing them from a compact excerpt would give inconsistent scores.
const FACTORS: [(&str, u8); 7] = [
    ("descriptive_title", 22),
    ("description", 12),
    ("https", 8),
    ("short_clean_url", 10),
    ("language", 5),
    ("substantive_text", 23),
    ("varied_terms", 20),
];

fn on_page(d: &Document, url: &Url) -> (i64, f64) {
    let title = d.title.trim();
    let mut words = 0;
    let mut vocabulary = BTreeSet::new();
    for word in d.text.split_whitespace().take(128) {
        if word.chars().take(32).any(char::is_alphanumeric) {
            words += 1;
            vocabulary.insert(word.chars().take(32).collect::<String>().to_lowercase());
        }
    }
    let flags = [
        (8..=100).contains(&title.chars().count())
            && title != d.url && !d.text.trim_start().starts_with(title),
        (30..=320).contains(&d.description.trim().chars().count()),
        url.scheme() == "https",
        url.as_str().len() <= 140 && url.query_pairs().take(3).count() <= 2,
        !d.lang.is_empty() && d.lang != "und",
        d.text.chars().filter(|c| c.is_alphanumeric()).take(240).count() == 240,
        words >= 12 && vocabulary.len() * 3 >= words,
    ];
    let mut bits = 0_i64;
    let mut points = 0;
    for (i, present) in flags.into_iter().enumerate() {
        if present {
            bits |= 1 << i;
            points += FACTORS[i].1;
        }
    }
    (bits, f64::from(points) / 100.0)
}

fn outgoing(d: &Document, source: &Url) -> Option<Vec<u8>> {
    // Deterministic bottom-k sample within each priority class. Reciprocal
    // same-host navigation has one quarter the weight of a cross-host link.
    let mut selected = BTreeSet::new();
    for raw in d.links.iter().take(512) {
        if raw.len() > 2048 || raw.chars().any(char::is_control) {
            continue;
        }
        let Ok(parsed) = Url::parse(raw) else { continue };
        let Ok(dest) = crate::crawl::checked(parsed) else { continue };
        if &dest == source {
            continue;
        }
        selected.insert((dest.host_str() == source.host_str(), fingerprint(dest.as_str())));
        if selected.len() > FANOUT {
            selected.pop_last();
        }
    }
    if selected.is_empty() {
        return None;
    }
    let mut blob = Vec::with_capacity(selected.len() * EDGE);
    for (local, key) in selected {
        blob.extend_from_slice(&key);
        blob.push(if local { 1 } else { 4 });
    }
    Some(blob)
}

/// Called by the document writer before it commits.
pub fn record(db: &Connection, id: i64, d: &Document) -> Result<()> {
    let source = Url::parse(&d.url)?;
    let (signals, seo) = on_page(d, &source);
    let key = fingerprint(source.as_str());
    db.prepare_cached(
        "INSERT INTO ranks(id,seo,pagerank,identity,signals,links)
         VALUES(?,?,0,?,?,?)",
    )?.execute(params![id, seo, &key[..], signals, outgoing(d, &source)])?;
    Ok(())
}

// Populate only URL identities for legacy documents. Re-ingest to recover
// original on-page features and outgoing links. Keyset paging bounds memory.
fn legacy(db: &Connection) -> Result<()> {
    let mut read = db.prepare(
        "SELECT d.id,d.url FROM docs d LEFT JOIN ranks r ON r.id=d.id
         WHERE d.id>? AND r.id IS NULL ORDER BY d.id LIMIT 256",
    )?;
    let mut add = db.prepare(
        "INSERT INTO ranks(id,identity,seo,pagerank,signals) VALUES(?,?,0,0,0)",
    )?;
    let mut cursor = 0_i64;
    loop {
        let batch = read.query_map([cursor], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        if batch.is_empty() { break; }
        for (id, url) in batch {
            add.execute(params![id, &fingerprint(&url)[..]])?;
            cursor = id;
        }
    }
    Ok(())
}

/// Power iteration in units of mean page mass. Store incoming contributions
/// only for connected nodes. The common base incorporates uniform teleport
/// and redistributed dangling mass. Scratch lives in the capped database and
/// is dropped atomically, leaving its pages available for subsequent writes.
pub fn rebuild(db: &mut Connection, iterations: u32) -> Result<Value> {
    ensure!((1..=100).contains(&iterations), "choose 1 to 100 PageRank iterations");
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    legacy(&tx)?;
    let n: i64 = tx.query_row("SELECT count(*) FROM ranks", [], |r| r.get(0))?;
    tx.execute_batch(
        "CREATE TABLE rank_work_a(id INTEGER PRIMARY KEY, mass REAL NOT NULL);
         CREATE TABLE rank_work_b(id INTEGER PRIMARY KEY, mass REAL NOT NULL);",
    )?;
    let (mut prev, mut next) = ("rank_work_a", "rank_work_b");
    let mut base = 1.0;
    let mut steps = 0;
    let mut edges = 0_i64;
    let mut dangling = n;
    let mut delta = 0.0;
    if n > 0 {
        let mut lookup = tx.prepare("SELECT id FROM ranks WHERE identity=?")?;
        for i in 1..=iterations {
            tx.execute(&format!("DELETE FROM {next}"), [])?;
            let mut sources = tx.prepare(&format!(
                "SELECT r.links,COALESCE(p.mass,0.0),r.id
                   FROM ranks r INDEXED BY rank_sources LEFT JOIN {prev} p ON p.id=r.id
                  WHERE r.links IS NOT NULL"
            ))?;
            let mut deposit = tx.prepare(&format!(
                "INSERT INTO {next}(id,mass) VALUES(?,?)
                 ON CONFLICT(id) DO UPDATE SET mass=mass+excluded.mass"
            ))?;
            let mut rows = sources.query([])?;
            let mut targets = Vec::with_capacity(FANOUT);
            let mut distributed = 0.0;
            dangling = n;
            edges = 0;
            while let Some(row) = rows.next()? {
                let blob = row.get_ref(0)?.as_blob()?;
                let mass = base + DAMPING * row.get::<_, f64>(1)?;
                targets.clear();
                let mut total = 0.0;
                for link in blob.chunks_exact(EDGE) {
                    let target: Option<i64> = lookup.query_row([&link[..16]], |r| r.get(0)).optional()?;
                    if let Some(id) = target {
                        let weight = f64::from(link[16]);
                        total += weight;
                        targets.push((id, weight));
                    }
                }
                if total > 0.0 {
                    dangling -= 1;
                    distributed += mass;
                    edges += targets.len() as i64;
                    // Include connected sources without inbound links and
                    // exclude documents whose links are all unresolved.
                    deposit.execute(params![row.get::<_, i64>(2)?, 0.0])?;
                    for &(id, weight) in &targets {
                        deposit.execute(params![id, mass * weight / total])?;
                    }
                }
            }
            let new_base = 1.0 - DAMPING * (distributed / n as f64).clamp(0.0, 1.0);
            // The set of resolved recipients is constant for this snapshot.
            let shift = new_base - base;
            let (receivers, diff): (i64, f64) = tx.query_row(&format!(
                "SELECT count(*),total(abs(?1+?2*(c.mass-COALESCE(p.mass,0.0))))
                   FROM {next} c LEFT JOIN {prev} p ON p.id=c.id"
            ), params![shift, DAMPING], |r| Ok((r.get(0)?, r.get(1)?)))?;
            delta = (diff + shift.abs() * (n - receivers) as f64) / n as f64;
            base = new_base;
            steps = i;
            std::mem::swap(&mut prev, &mut next);
            if delta < 1e-9 { break; }
        }
    }
    // x/(1+x) maps mean mass to 0.5 and prevents a hub dominating lexical
    // relevance. An isolated record contributes no authority boost.
    if edges == 0 {
        tx.execute("UPDATE ranks SET pagerank=0 WHERE pagerank<>0", [])?;
    } else {
        tx.execute(&format!(
            "UPDATE ranks SET pagerank=CASE
             WHEN NOT EXISTS(SELECT 1 FROM {prev} WHERE id=ranks.id) THEN 0
             ELSE 1.0 - 1.0/(1.0+?1+?2*COALESCE((SELECT mass FROM {prev} WHERE id=ranks.id),0.0))
             END"
        ), params![base, DAMPING])?;
    }
    tx.execute_batch("DROP TABLE rank_work_a; DROP TABLE rank_work_b;")?;
    tx.commit()?;
    Ok(json!({"documents":n, "edges":edges, "iterations":steps, "damping":DAMPING,
              "dangling":dangling, "l1_delta":delta}))
}

pub fn inspect(db: &Connection, url: &str) -> Result<Value> {
    let url = canonical_url(url)?;
    let (id, seo, pagerank, bits, links): (i64, f64, f64, i64, Option<Vec<u8>>) = db.query_row(
        "SELECT d.id,COALESCE(r.seo,0),COALESCE(r.pagerank,0),COALESCE(r.signals,0),r.links
           FROM docs d LEFT JOIN ranks r ON r.id=d.id WHERE d.url=?",
        [&url], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    ).optional()?.context("URL is not indexed")?;
    let mut factors = json!({});
    for (i, (name, weight)) in FACTORS.iter().enumerate() {
        factors[*name] = json!({"present":bits & (1 << i) != 0,"weight":weight});
    }
    let mut follow = db.prepare(
        "SELECT d.url FROM ranks r JOIN docs d ON d.id=r.id WHERE r.identity=?",
    )?;
    let mut resolved = Vec::new();
    let links = links.unwrap_or_default();
    for edge in links.chunks_exact(EDGE) {
        let target: Option<String> = follow.query_row([&edge[..16]], |r| r.get(0)).optional()?;
        if let Some(dest) = target {
            resolved.push(json!({"url":dest, "weight":edge[16]}));
        }
    }
    Ok(json!({"id":id,"url":url,"seo":seo,"pagerank":pagerank,
              "factors":factors,"outlinks":links.len()/EDGE,"resolved":resolved}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn page(url: &str, body: &str, links: &[&str]) -> Document {
        Document {
            url: url.into(),
            title: "An introduction to geometry".into(),
            text: body.into(),
            links: links.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn directed_rank_matches_stationary_distribution_and_survives_replacement() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let a = "https://source.example/a";
        let b = "https://target.example/b";
        s.put(page(a, "Source document", &[
            a, b, "https://target.example/b#foo", "https://missing.example/",
            "https://127.0.0.1/", "file:///etc/hosts", "bad url"
        ]))?;
        assert_eq!(inspect(&s.db, a)?["outlinks"], 2);
        assert_eq!(rebuild(&mut s.db, 25)?["edges"], 0);
        assert_eq!(inspect(&s.db, a)?["pagerank"], 0.0);
        s.put(page(b, "Target document", &[]))?;
        let first = inspect(&s.db, b)?;
        assert_eq!(first["pagerank"], 0.0);
        let stats = rebuild(&mut s.db, 60)?;
        assert_eq!(stats["edges"], 1);
        assert_eq!(stats["dangling"], 1);
        // A -> B, B dangling. In mean-one units A = 1/(1+d/2), B = 2-A.
        let mass = 1.0 / (1.0 + DAMPING / 2.0);
        for (url, x) in [(a, mass), (b, 2.0 - mass)] {
            let hit = inspect(&s.db, url)?;
            assert!((hit["pagerank"].as_f64().unwrap() - x / (1.0 + x)).abs() < 1e-7);
            assert!(hit["seo"].as_f64().unwrap() > 0.0);
        }
        s.put(page(b, "Updated document", &[]))?;
        assert_ne!(inspect(&s.db, b)?["id"], first["id"]);
        assert_eq!(rebuild(&mut s.db, 20)?["edges"], 1);
        s.block(a)?;
        assert_eq!(rebuild(&mut s.db, 20)?["edges"], 0);
        assert_eq!(inspect(&s.db, b)?["pagerank"], 0.0);
        assert!(inspect(&s.db, a).is_err());
        assert!(rebuild(&mut s.db, 0).is_err());
        s.check()?;
        Ok(())
    }

    #[test]
    fn external_links_have_more_weight_and_fanout_is_bounded() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let a = "https://alpha.example/";
        let local = "https://alpha.example/b";
        let external = "https://beta.example/b";
        s.put(page(a, "Root page", &[local, external]))?;
        s.put(page(local, "Internal page", &[]))?;
        s.put(page(external, "External page", &[]))?;
        assert_eq!(rebuild(&mut s.db, 20)?["edges"], 2);
        let high = inspect(&s.db, external)?["pagerank"].as_f64().unwrap();
        let low = inspect(&s.db, local)?["pagerank"].as_f64().unwrap();
        assert!(high > low);
        let mut d = page(a, "Long directory", &[]);
        d.links = (0..200).map(|i| format!("https://alpha.example/{i}")).collect();
        d.links.push(external.to_owned());
        s.put(d)?;
        assert_eq!(inspect(&s.db, a)?["outlinks"], FANOUT as u64);
        assert_eq!(rebuild(&mut s.db, 20)?["edges"], 1);
        assert_eq!(inspect(&s.db, local)?["pagerank"], 0.0);
        Ok(())
    }
}
