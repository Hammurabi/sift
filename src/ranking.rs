//! Bounded live link ranking and explicit full-graph PageRank.
//! Source IDs cascade on deletion. Targets are 128-bit hashes of canonical
//! URLs, so links resolve across out-of-order imports and ID replacements.
use crate::store::{canonical_url, Document};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use url::Url;

const DAMPING: f64 = 0.85;
const FANOUT: usize = 16;
const EDGE: usize = 17;

#[path = "link_sets.rs"]
mod link_sets;

pub(crate) fn check(db: &Connection) -> Result<()> { link_sets::check(db) }

pub fn init(db: &Connection) -> Result<()> {
    // Never rewrite the full unique index of a pre-existing store.
    let sampled = db.prepare("SELECT 1 FROM sqlite_schema WHERE name='url_candidates'
         AND type='index' AND tbl_name='docs'")?.exists([])?;
    let schema = "CREATE TABLE IF NOT EXISTS ranks(
            id INTEGER PRIMARY KEY REFERENCES docs(id) ON DELETE CASCADE,
            seo REAL NOT NULL CHECK(seo BETWEEN 0 AND 1),
            pagerank REAL NOT NULL CHECK(pagerank BETWEEN 0 AND 1),
            identity BLOB NOT NULL UNIQUE CHECK(length(identity)=16),
            signals INTEGER NOT NULL,
            links BLOB CHECK(length(links)<=272 AND length(links)%17=0)
        );
        CREATE INDEX IF NOT EXISTS rank_sources ON ranks(id) WHERE links IS NOT NULL;
        CREATE TABLE IF NOT EXISTS rank_cursor(
            id INTEGER PRIMARY KEY CHECK(id=1), before_id INTEGER NOT NULL
        );";
    if sampled {
        // Keep all 128 bits in the row. A short indexed locator is sufficient
        // for candidate enumeration, including any number of prefix collisions.
        db.execute_batch(&schema.replace("BLOB NOT NULL UNIQUE", "BLOB NOT NULL"))?;
        db.execute_batch("
            CREATE INDEX IF NOT EXISTS rank_locator ON ranks(substr(identity,1,5));
            CREATE TRIGGER IF NOT EXISTS rank_identity_insert BEFORE INSERT ON ranks
            WHEN EXISTS(SELECT 1 FROM ranks WHERE substr(identity,1,5)=substr(new.identity,1,5)
                        AND identity=new.identity AND id<>new.id)
            BEGIN SELECT RAISE(ABORT,'duplicate rank identity'); END;
            CREATE TRIGGER IF NOT EXISTS rank_identity_change BEFORE UPDATE OF identity ON ranks
            WHEN EXISTS(SELECT 1 FROM ranks WHERE substr(identity,1,5)=substr(new.identity,1,5)
                        AND identity=new.identity AND id<>old.id)
            BEGIN SELECT RAISE(ABORT,'duplicate rank identity'); END;")?;
    } else {
        db.execute_batch(schema)?;
    }
    db.execute_batch(include_str!("link_sets.sql"))?;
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

pub(crate) fn on_page(d: &Document, url: &Url) -> (i64, f64) {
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
    if db.is_autocommit() {
        let tx = db.unchecked_transaction()?;
        record(&tx, id, d)?;
        crate::store::commit_auxiliary(tx)?;
        return Ok(());
    }
    let source = Url::parse(&d.url)?;
    let (signals, seo) = on_page(d, &source);
    let key = fingerprint(source.as_str());
    db.prepare_cached(
        "INSERT INTO ranks(id,seo,pagerank,identity,signals,links)
         VALUES(?,?,0,?,?,?)
         ON CONFLICT(id) DO UPDATE SET seo=excluded.seo,signals=excluded.signals,links=excluded.links
         WHERE seo<>excluded.seo OR signals<>excluded.signals OR links IS NOT excluded.links",
    )?.execute(params![id, seo, &key[..], signals,
        outgoing(d, &source).map(|edges| link_sets::encode(db, edges)).transpose()?])?;
    Ok(())
}

// Populate only URL identities for legacy documents. Re-ingest to recover
// original on-page features and outgoing links. Keyset paging bounds memory.
fn legacy(db: &Connection) -> Result<()> {
    let mut read = db.prepare(
        &crate::store::urls::expand(db, "SELECT d.id,d.url FROM docs d LEFT JOIN ranks r ON r.id=d.id
         WHERE d.id>? AND r.id IS NULL ORDER BY d.id LIMIT 256")?,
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
/// and redistributed dangling mass. Small graphs reuse the bounded live
/// solver to avoid writing two scratch tables on each explicit rebuild.
/// Larger graphs use scratch in the capped database, dropped atomically.
pub fn rebuild(db: &mut Connection, iterations: u32) -> Result<Value> {
    rebuild_with_cap(db, iterations, crate::memory::rank_sources().clamp(1, LIVE_SOURCES))
}

fn rebuild_with_cap(db: &mut Connection, iterations: u32, cap: usize) -> Result<Value> {
    ensure!((1..=100).contains(&iterations), "choose 1 to 100 PageRank iterations");
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    legacy(&tx)?;
    let n: i64 = tx.query_row("SELECT count(*) FROM ranks", [], |r| r.get(0))?;
    // Let a constrained process spill earlier. The explicit rebuild includes
    // all sources either way. This cutoff never truncates the graph.
    let sources: i64 = tx.query_row(
        "SELECT count(*) FROM (SELECT id FROM ranks INDEXED BY rank_sources
         WHERE links IS NOT NULL LIMIT ?1)", [cap as i64 + 1], |r| r.get(0)
    )?;
    // The limit counts link sources, so a large text-only WET store also
    // qualifies. In this transaction there are no concurrent replacements.
    if sources <= cap as i64 {
        let halt = AtomicBool::new(false);
        let graph = Graph::load(&tx, usize::try_from(n)?, cap, &halt)?;
        let (mass, mut report) = solve(&graph, n as usize, iterations, &halt)?;
        let mut updates = 0;
        if n > cap as i64 {
            // Graph::load omits isolated nodes in this case. Reset obsolete
            // scores without first resetting every connected document.
            let members: std::collections::HashSet<_> = graph.nodes.iter().map(|x| x.id).collect();
            let mut cursor = 0_i64;
            let mut scan = tx.prepare(
                "SELECT id FROM ranks WHERE id>? AND pagerank<>0 ORDER BY id LIMIT 512"
            )?;
            let mut clear = tx.prepare("UPDATE ranks SET pagerank=0 WHERE id=?")?;
            loop {
                let ids = scan.query_map([cursor], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if ids.is_empty() { break; }
                for id in ids {
                    if !members.contains(&id) { updates += clear.execute([id])?; }
                    cursor = id;
                }
            }
        }
        let order = graph.publication_order();
        updates += graph.write_scores(&tx, &mass, &order)?;
        crate::store::commit_auxiliary(tx)?;
        report["updated"] = json!(updates);
        report["scratch"] = json!("memory");
        return Ok(report);
    }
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
        let mut lookup = tx.prepare("SELECT id FROM ranks WHERE substr(identity,1,5)=substr(?1,1,5) AND identity=?1")?;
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
                let blob = link_sets::decode(&tx, row.get_ref(0)?.as_blob()?)?;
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
    let updates = if edges == 0 {
        tx.execute("UPDATE ranks SET pagerank=0 WHERE pagerank<>0", [])?
    } else {
        // The predicate also avoids firing ranking-cache invalidation
        // triggers on documents whose score is byte-for-byte unchanged.
        tx.execute(&format!(
            "UPDATE ranks SET pagerank=coalesce(
                (SELECT 1.0 - 1.0/(1.0+?1+?2*mass) FROM {prev} WHERE id=ranks.id),0.0)
             WHERE pagerank<>coalesce(
                (SELECT 1.0 - 1.0/(1.0+?1+?2*mass) FROM {prev} WHERE id=ranks.id),0.0)"
        ), params![base, DAMPING])?
    };
    tx.execute_batch("DROP TABLE rank_work_a; DROP TABLE rank_work_b;")?;
    crate::store::commit_auxiliary(tx)?;
    Ok(json!({"documents":n, "edges":edges, "iterations":steps, "damping":DAMPING,
              "updated":updates, "scratch":"database",
              "dangling":dangling, "l1_delta":delta}))
}

// Even if every source has full fanout, resolve at most 200,000 edges.
const LIVE_SOURCES: usize = 200_000 / FANOUT;
const LIVE_BATCH: usize = 128;

struct Node {
    id: i64,
    key: [u8; 16],
    connected: bool,
    prior: f64,
}

#[derive(Default)]
struct Graph {
    nodes: Vec<Node>,
    sources: Vec<(usize, Vec<(usize, f64)>)>,
    // Remember source links for an optimistic check when publishing. A
    // metadata-only update may now retain the document ID.
    observed: Vec<Option<Vec<u8>>>,
    next_cursor: Option<i64>,
}

fn running(halt: &AtomicBool) -> Result<()> {
    ensure!(!halt.load(Ordering::Relaxed), "stopping graph refresh");
    Ok(())
}

impl Graph {
    fn load(db: &Connection, total: usize, cap: usize, halt: &AtomicBool) -> Result<Self> {
        Self::load_window(db, total, cap, None, halt)
    }

    fn load_window(db: &Connection, total: usize, cap: usize, before: Option<i64>,
                   halt: &AtomicBool) -> Result<Self> {
        let mut graph = Self::default();
        let mut by_key = HashMap::new();
        // The complete solver always starts from the newest row. In a
        // partial refresh reserve one quarter of the budget for new sources
        // and walk older sources by key, wrapping once at the lower end.
        let mut read = db.prepare(if total <= cap {
            "SELECT id,identity,links,pagerank FROM ranks
             WHERE id<?1 AND id>=?3 ORDER BY id DESC LIMIT ?2"
        } else {
            "SELECT id,identity,links,pagerank FROM ranks INDEXED BY rank_sources
             WHERE links IS NOT NULL AND id<?1 AND id>=?3 ORDER BY id DESC LIMIT ?2"
        })?;
        let mut batch = |mut cursor: i64, floor: i64, until: usize| -> Result<i64> {
            while graph.nodes.len() < until {
                running(halt)?;
                let limit = LIVE_BATCH.min(until - graph.nodes.len());
                let mut rows = read.query(params![cursor, limit as i64, floor])?;
                let start = graph.nodes.len();
                while let Some(row) = rows.next()? {
                    cursor = row.get(0)?;
                    let key: [u8; 16] = row.get_ref(1)?.as_blob()?.try_into()?;
                    if by_key.contains_key(&key) { continue; }
                    by_key.insert(key, Some(graph.nodes.len()));
                    graph.nodes.push(Node { id: cursor, key, connected: false, prior: row.get(3)? });
                    graph.observed.push(row.get(2)?);
                }
                // A short page means the oldest row in this range was read.
                if graph.nodes.len() - start < limit { break; }
            }
            Ok(cursor)
        };
        if let Some(pivot) = before {
            let head = batch(i64::MAX, 1, cap / 4)?;
            let start = pivot.min(head);
            batch(start, 1, cap)?;
            // This is a no-op if the previous batch already filled the window.
            batch(head, start, cap)?;
            graph.next_cursor = graph.nodes.last().map(|node| node.id);
        } else {
            batch(i64::MAX, 1, cap)?;
        }
        let mut lookup = db.prepare("SELECT id,pagerank FROM ranks WHERE substr(identity,1,5)=substr(?1,1,5) AND identity=?1")?;
        for (source, value) in graph.observed.iter().enumerate().rev() {
            let Some(blob) = value else { continue; };
            let blob = link_sets::decode(db, blob)?;
            running(halt)?;
            let mut targets = Vec::with_capacity(blob.len() / EDGE);
            let mut weight = 0.0;
            for edge in blob.chunks_exact(EDGE) {
                let key: [u8; 16] = edge[..16].try_into()?;
                // Cache unresolved targets as well as shared and target-only pages.
                let target = if let Some(found) = by_key.get(&key) {
                    *found
                } else {
                    let result: Option<(i64,f64)> = lookup.query_row([&key[..]], |r|
                        Ok((r.get(0)?,r.get(1)?))).optional()?;
                    let found = result.map(|(id,prior)| {
                        let idx = graph.nodes.len();
                        graph.nodes.push(Node { id, key, connected: false, prior });
                        idx
                    });
                    by_key.insert(key, found);
                    found
                };
                if let Some(idx) = target {
                    let w = f64::from(edge[16]);
                    targets.push((idx, w));
                    weight += w;
                }
            }
            if weight > 0.0 {
                graph.nodes[source].connected = true;
                for (idx, w) in &mut targets {
                    graph.nodes[*idx].connected = true;
                    *w /= weight;
                }
                graph.sources.push((source, targets));
            }
        }
        Ok(graph)
    }

    // Group updates by physical row order. Target-only nodes can be discovered
    // in arbitrary order, repeatedly dirtying the same page across commits.
    fn publication_order(&self) -> Vec<usize> {
        let mut order: Vec<_> = (0..self.nodes.len()).collect();
        order.sort_unstable_by_key(|&i| self.nodes[i].id);
        order
    }

    fn write_scores(&self, db: &Connection, mass: &[f64], order: &[usize]) -> Result<usize> {
        let mut write = db.prepare_cached(
            "UPDATE ranks SET pagerank=?1 WHERE id=?2 AND identity=?3
             AND abs(pagerank-?1)>?4 AND pagerank=?5 AND (?6=0 OR links IS ?7)"
        )?;
        let mut updates = 0;
        for &idx in order {
            let node = &self.nodes[idx];
            let score = if node.connected { 1.0 - 1.0 / (1.0 + mass[idx]) } else { 0.0 };
            let epsilon = if self.next_cursor.is_some() && score > 0.0 { 1e-9 } else { 0.0 };
            let observed = self.observed.get(idx);
            updates += write.execute(params![score, node.id, &node.key[..], epsilon, node.prior,
                observed.is_some(), observed.and_then(|links| links.as_deref())])?;
        }
        Ok(updates)
    }

    fn publish(&self, db: &mut Connection, mass: &[f64], halt: &AtomicBool) -> Result<usize> {
        let budget: i64 = db.query_row("SELECT bytes FROM limits WHERE id=1", [], |r| r.get(0))?;
        let dir = db.path().and_then(|p| std::path::Path::new(p).parent()).map(|p| p.to_owned());
        let mut updates = 0;
        for order in self.publication_order().chunks(LIVE_BATCH) {
            running(halt)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(dir) = &dir {
                ensure!(crate::store::occupied(&tx, dir)? <= budget as u64 * 9 / 10,
                    "storage pressure during graph refresh");
            }
            // Replacements, concurrent link edits and explicit score
            // rebuilds are checked by the write predicate.
            updates += self.write_scores(&tx, mass, order)?;
            running(halt)?;
            crate::store::commit_auxiliary(tx)?;
        }
        Ok(updates)
    }
}

/// Keep the full graph's mean-one normalization. Pages outside the window
/// have no outgoing mass in this approximation and keep their stored scores.
/// No SQLite transaction spans the CPU work or multiple publication batches.
pub fn refresh(db: &mut Connection, iterations: u32, halt: &AtomicBool) -> Result<Value> {
    refresh_with_cap(db, iterations, crate::memory::rank_sources().clamp(1, LIVE_SOURCES), halt)
}

fn refresh_with_cap(db: &mut Connection, iterations: u32, cap: usize, halt: &AtomicBool)
    -> Result<Value> {
    ensure!((1..=100).contains(&iterations), "choose 1 to 100 PageRank iterations");
    running(halt)?;
    let tx = db.transaction()?;
    let total: i64 = tx.query_row(
        "SELECT n_full+n_passage+n_compact FROM live_counts WHERE id=1", [], |r| r.get(0),
    )?;
    let total = usize::try_from(total)?;
    let partial = total > cap && tx.prepare_cached(
        "SELECT 1 FROM ranks INDEXED BY rank_sources WHERE links IS NOT NULL LIMIT 1 OFFSET ?"
    )?.exists([cap as i64])?;
    let before = if partial {
        Some(tx.query_row("SELECT before_id FROM rank_cursor WHERE id=1", [],
            |r| r.get::<_,i64>(0)).optional()?.unwrap_or(i64::MAX))
    } else { None };
    let graph = Graph::load_window(&tx, total, cap, before, halt)?;
    tx.commit()?;
    let n = total.max(graph.nodes.len());
    let (mass, mut report) = if partial {
        solve_residual(&graph, n, iterations, halt)?
    } else {
        // Preserve the exact iteration semantics of a complete rebuild.
        solve(&graph, n, iterations, halt)?
    };
    report["updated"] = json!(graph.publish(db, &mass, halt)?);
    report["partial"] = json!(partial);
    if let Some(cursor) = graph.next_cursor {
        // Advance the cursor only after publication. It is safe to replay a
        // window if the service exits between the final batch and this save.
        running(halt)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO rank_cursor(id,before_id) VALUES(1,?)
                    ON CONFLICT(id) DO UPDATE SET before_id=excluded.before_id
                    WHERE before_id<>excluded.before_id", [cursor])?;
        crate::store::commit_auxiliary(tx)?;
        report["next_before_id"] = json!(cursor);
    }
    Ok(report)
}

// Recover the previous mean-one masses from x/(1+x), with a uniform
// prior for new pages. Nodes outside the window are treated as dangling.
// The first pass measures r = T(x)-x. Each following pass sends only the
// change, D*(Pᵀr - sum(r_sources)/N), including the uniform correction
// for dangling mass. At most 1e-12 mass per source is skipped per pass.
fn solve_residual(graph: &Graph, n: usize, iterations: u32, halt: &AtomicBool)
    -> Result<(Vec<f64>, Value)> {
    if n == 0 { return solve(graph, n, iterations, halt); }
    let outside = (n - graph.nodes.len()) as f64;
    let mut mass: Vec<f64> = graph.nodes.iter().map(|node| {
        if node.prior > 0.0 && node.prior < 1.0 {
            (node.prior / (1.0 - node.prior)).min(n as f64)
        } else { 1.0 }
    }).collect();
    let tracked = mass.iter().sum::<f64>();
    // At equilibrium, an unobserved dangling node's mass is exactly the
    // common base in [1-d,1]. Recover it by conservation when a previous
    // window can supply a valid prior, otherwise fall back to uniform.
    let prior_base = if outside > 0.0 && graph.nodes.iter().all(|node| node.prior > 0.0) {
        ((n as f64 - tracked) / outside).clamp(1.0 - DAMPING, 1.0)
    } else { 1.0 };
    let scale = n as f64 / (outside * prior_base + tracked);
    for m in &mut mass { *m *= scale; }
    let mut residual = mass.clone();
    let mut next = vec![0.0; mass.len()];
    let mut steps = 0;
    let mut delta = 0.0;
    let mut visits = 0usize;
    let edges: usize = graph.sources.iter().map(|(_, targets)| targets.len()).sum();
    for step in 1..=iterations {
        running(halt)?;
        let mut sent = 0.0;
        next.fill(0.0);
        for (src, targets) in &graph.sources {
            let change = residual[*src];
            if step > 1 && change.abs() < 1e-12 { continue; }
            sent += change;
            visits += targets.len();
            for (dest, weight) in targets {
                next[*dest] += DAMPING * change * weight;
            }
        }
        let shift = -DAMPING * sent / n as f64;
        let exterior = if step == 1 { 1.0 + shift - prior_base * scale } else { shift };
        let mut diff = outside * exterior.abs();
        for (x, correction) in mass.iter_mut().zip(&mut next) {
            *correction += if step == 1 { 1.0 + shift - *x } else { shift };
            *x += *correction;
            diff += correction.abs();
        }
        std::mem::swap(&mut next, &mut residual);
        steps = step;
        delta = diff / n as f64;
        // Normalize the stop test by active nodes so billions of unobserved
        // pages cannot make a large local error appear converged.
        if diff < 1e-9 * mass.len().max(1) as f64 { break; }
    }
    Ok((mass, json!({"documents":n,"sampled":graph.nodes.len(),
        "edges":edges,"iterations":steps,"damping":DAMPING,"residual_edge_visits":visits,
        "dangling":n-graph.sources.len(),"l1_delta":delta})))
}

fn solve(graph: &Graph, n: usize, iterations: u32, halt: &AtomicBool) -> Result<(Vec<f64>, Value)> {
    let mut mass = vec![1.0; graph.nodes.len()];
    let mut next = vec![0.0; graph.nodes.len()];
    let mut base = 1.0;
    let mut steps = 0;
    let mut delta = 0.0;
    let edges: usize = graph.sources.iter().map(|(_, targets)| targets.len()).sum();
    if n != 0 {
        for step in 1..=iterations {
            running(halt)?;
            let sent: f64 = graph.sources.iter().map(|(src, _)| mass[*src]).sum();
            let new_base = 1.0 - DAMPING * (sent / n as f64).clamp(0.0, 1.0);
            next.fill(new_base);
            for (src, targets) in &graph.sources {
                let share = DAMPING * mass[*src];
                for (dest, w) in targets {
                    next[*dest] += share * w;
                }
            }
            let diff: f64 = next.iter().zip(&mass).map(|(x, y)| (x - y).abs()).sum();
            delta = (diff + (new_base - base).abs() * (n - mass.len()) as f64) / n as f64;
            std::mem::swap(&mut next, &mut mass);
            base = new_base;
            steps = step;
            if delta < 1e-9 { break; }
        }
    }
    Ok((mass, json!({"documents":n, "sampled":graph.nodes.len(),
              "edges":edges, "iterations":steps, "damping":DAMPING,
              "dangling":n-graph.sources.len(), "l1_delta":delta})))
}

pub fn inspect(db: &Connection, url: &str) -> Result<Value> {
    if !db.is_autocommit() { return inspect_snapshot(db, url); }
    let tx = db.unchecked_transaction()?;
    let report = inspect_snapshot(&tx, url)?;
    tx.commit()?;
    Ok(report)
}

fn inspect_snapshot(db: &Connection, url: &str) -> Result<Value> {
    let url = canonical_url(url)?;
    let (id, seo, pagerank, bits, links): (i64, f64, f64, i64, Option<Vec<u8>>) = db.query_row(
        concat!("SELECT d.id,COALESCE(r.seo,0),COALESCE(r.pagerank,0),COALESCE(r.signals,0),r.links
           FROM docs d LEFT JOIN ranks r ON r.id=d.id WHERE ", crate::store::urls::predicate!("?1")),
        [crate::store::urls::key(db, &url, false)?], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    ).optional()?.context("URL is not indexed")?;
    let mut factors = json!({});
    for (i, (name, weight)) in FACTORS.iter().enumerate() {
        factors[*name] = json!({"present":bits & (1 << i) != 0,"weight":weight});
    }
    let mut follow = db.prepare(
        &crate::store::urls::expand(db, "SELECT d.url FROM ranks r JOIN docs d ON d.id=r.id WHERE substr(r.identity,1,5)=substr(?1,1,5) AND r.identity=?1")?,
    )?;
    let mut resolved = Vec::new();
    let links = links.unwrap_or_default();
    let links = link_sets::decode(db, &links)?;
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
    fn repeated_graphs_survive_rotation_replacement_and_deletion() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let targets = ["https://t.example/0", "https://t.example/1",
            "https://t.example/2", "https://t.example/3"];
        for (i, url) in targets.iter().enumerate() {
            s.put(page(url, &format!("Target {i}"), &[]))?;
        }
        for i in 0..40 {
            s.put(page(&format!("https://s.example/{i}"), &format!("Page {i}"), &targets))?;
        }
        let bytes: i64 = s.db.query_row("SELECT sum(length(links))+
            (SELECT sum(length(edges)+length(tag)) FROM link_sets) FROM ranks", [], |r| r.get(0))?;
        assert!(bytes < 40*4*17/2);
        assert_eq!(rebuild(&mut s.db, 30)?["edges"], 160);
        assert_eq!(inspect(&s.db, "https://s.example/3")?["resolved"].as_array().unwrap().len(), 4);
        s.check()?;
        let mut s = Store::open(tmp.path(), None)?;
        s.put(page("https://s.example/3", "Replacement", &targets[..1]))?;
        assert_eq!(rebuild(&mut s.db, 30)?["edges"], 157);
        s.check()?;
        for i in 0..40 { s.block(&format!("https://s.example/{i}"))?; }
        assert!(!s.db.prepare("SELECT 1 FROM link_sets")?.exists([])?);
        s.check()
    }

    #[test]
    fn rotating_history_reaches_old_sources_after_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let halt = AtomicBool::new(false);
        let target = "https://destination.example/page";
        s.put(page(target, "Target", &[]))?;
        for i in 0..8 {
            let url = format!("https://source.example/{i}");
            s.put(page(&url, &format!("Source {i}"), &[target]))?;
        }
        let score = |db: &Connection, i: u32| -> Result<f64> {
            Ok(inspect(db, &format!("https://source.example/{i}"))?["pagerank"]
                .as_f64().unwrap())
        };
        let first = refresh_with_cap(&mut s.db, 20, 4, &halt)?;
        assert_eq!(first["partial"], true);
        assert_eq!(first["edges"], 4);
        assert_eq!(score(&s.db, 0)?, 0.0);
        assert!(score(&s.db, 7)? > 0.0);
        drop(s);
        let mut s = Store::open(tmp.path(), None)?;
        for _ in 0..2 {
            let report = refresh_with_cap(&mut s.db, 20, 4, &halt)?;
            assert_eq!(report["edges"], 4);
            assert!(report["residual_edge_visits"].as_u64().unwrap() >= 4);
        }
        for i in 0..8 { assert!(score(&s.db, i)? > 0.0); }
        halt.store(true, Ordering::Relaxed);
        let cursor: i64 = s.db.query_row("SELECT before_id FROM rank_cursor", [], |r| r.get(0))?;
        assert!(refresh_with_cap(&mut s.db, 20, 4, &halt).is_err());
        assert_eq!(s.db.query_row("SELECT before_id FROM rank_cursor", [], |r| r.get::<_,i64>(0))?, cursor);
        Ok(())
    }

    #[test]
    fn residual_mass_matches_dense_iteration_and_uses_saved_prior() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let halt = AtomicBool::new(false);
        let a = "https://author.example/source";
        let b = "https://target.example/dest";
        let c = "https://author.example/related";
        s.put(page(a, "A", &[b,c]))?;
        s.put(page(b, "B", &[]))?;
        s.put(page(c, "C", &[a]))?;
        s.put(page("https://other.example/", "D", &[]))?;
        // Include dangling mass outside the sampled nodes.
        let graph = Graph::load(&s.db, 4, 2, &halt)?;
        let (reference, _) = solve(&graph, 4, 60, &halt)?;
        let (incremental, report) = solve_residual(&graph, 4, 60, &halt)?;
        for (x, y) in reference.iter().zip(&incremental) { assert!((x-y).abs() < 1e-8); }
        graph.publish(&mut s.db, &incremental, &halt)?;
        let warm = Graph::load(&s.db, 4, 2, &halt)?;
        let (repeated, again) = solve_residual(&warm, 4, 60, &halt)?;
        for (x, y) in reference.iter().zip(&repeated) { assert!((x-y).abs() < 1e-8); }
        assert!(again["iterations"].as_u64().unwrap() < report["iterations"].as_u64().unwrap());
        Ok(())
    }

    #[test]
    fn changing_links_preserves_published_authority_and_guards_inflight_scores() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let halt = AtomicBool::new(false);
        let a = "https://source.example/source";
        let b = "https://target.example/dest";
        s.put(page(a, "Source", &[b]))?;
        s.put(page(b, "Target", &[]))?;
        rebuild(&mut s.db, 20)?;
        let prior = inspect(&s.db, a)?;
        let graph = Graph::load(&s.db, 2, 4, &halt)?;
        let id = prior["id"].as_i64().unwrap();
        record(&s.db, id, &page(a, "Source", &[]))?;
        graph.publish(&mut s.db, &[1.0,1.0], &halt)?;
        assert_eq!(inspect(&s.db, a)?["pagerank"], prior["pagerank"]);
        assert_eq!(inspect(&s.db, a)?["outlinks"], 0);
        refresh(&mut s.db, 20, &halt)?;
        assert_eq!(inspect(&s.db, a)?["pagerank"], 0.0);
        Ok(())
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
    fn sparse_and_spilled_rebuilds_include_all_sources() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let a = "https://source.example/a";
        let b = "https://source.example/b";
        let c = "https://external.example/c";
        let d = "https://external.example/d";
        s.put(page(a, "Source", &[b,c]))?;
        s.put(page(b, "Cycle", &[a]))?;
        s.put(page(c, "Target", &[]))?;
        s.put(page(d, "Unlinked", &[]))?;
        let scores = |db: &Connection| -> Result<Vec<f64>> {
            let mut query = db.prepare("SELECT pagerank FROM ranks ORDER BY id")?;
            let values = query.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(values)
        };
        let spilled = rebuild_with_cap(&mut s.db, 20, 1)?;
        assert_eq!(spilled["scratch"], "database");
        assert_eq!(spilled["edges"], 3);
        let before = scores(&s.db)?;
        assert!(before[2] > 0.0 && before[3] == 0.0);
        s.db.execute("UPDATE ranks SET pagerank=0.5", [])?;
        let sparse = rebuild_with_cap(&mut s.db, 20, 2)?;
        assert_eq!(sparse["scratch"], "memory");
        assert_eq!(sparse["edges"], 3);
        for (x,y) in before.into_iter().zip(scores(&s.db)?) {
            assert!((x-y).abs() < 1e-12);
        }
        Ok(())
    }

    #[test]
    fn repeated_small_graph_rebuild_writes_no_wal_frames() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let a = "https://source.example/a";
        let b = "https://target.example/b";
        s.put(page(a, "Source", &[b]))?;
        s.put(page(b, "Target", &[]))?;
        let first = rebuild(&mut s.db, 20)?;
        assert_eq!(first["scratch"], "memory");
        assert_eq!(first["updated"], 2);
        s.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let second = rebuild(&mut s.db, 20)?;
        assert_eq!(second["updated"], 0);
        assert_eq!(refresh(&mut s.db, 20, &AtomicBool::new(false))?["updated"], 0);
        let frames: i64 = s.db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| r.get(1))?;
        assert_eq!(frames, 0);
        Ok(())
    }

    #[test]
    fn live_scores_match_full_rank_and_clear_stale_targets() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let halt = AtomicBool::new(false);
        let a = "https://source.example/a";
        let b = "https://source.example/b";
        let c = "https://other.example/c";
        let d = "https://isolated.example/d";
        s.put(page(a, "Source", &[b, c, "https://unresolved.example/"]))?;
        s.put(page(b, "Cycle", &[a]))?;
        s.put(page(c, "Target only", &[]))?;
        s.put(page(d, "Isolated", &[]))?;
        let stats = refresh(&mut s.db, 20, &halt)?;
        assert_eq!(stats["edges"], 3);
        assert_eq!(stats["dangling"], 2);
        assert_eq!(stats["updated"], 3);
        let scores = |db: &Connection| -> Result<Vec<f64>> {
            let mut read = db.prepare("SELECT pagerank FROM ranks ORDER BY id")?;
            let scores = read.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(scores)
        };
        let live = scores(&s.db)?;
        rebuild(&mut s.db, 20)?;
        for (x, y) in live.iter().zip(scores(&s.db)?) {
            assert!((x - y).abs() < 1e-12);
        }
        s.remove(a)?;
        assert_eq!(refresh(&mut s.db, 20, &halt)?["edges"], 0);
        assert_eq!(inspect(&s.db, c)?["pagerank"], 0.0);
        Ok(())
    }

    #[test]
    fn live_window_includes_targets_and_skips_replaced_rows() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut s = Store::open(tmp.path(), None)?;
        let halt = AtomicBool::new(false);
        let a = "https://source.example/a";
        let b = "https://target.example/b";
        s.put(page(b, "Old", &[a]))?;
        s.put(page(a, "Recent", &[b]))?;
        s.put(page("https://text.example/", "Unlinked", &[]))?;
        let graph = Graph::load(&s.db, 3, 1, &halt)?;
        assert_eq!(graph.sources.len(), 1);
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.nodes[0].key, fingerprint(a));
        s.put(page(b, "Replacement", &[]))?;
        assert_eq!(graph.publish(&mut s.db, &[1.0, 1.0], &halt)?, 1);
        assert_eq!(inspect(&s.db, b)?["pagerank"], 0.0);
        halt.store(true, Ordering::Relaxed);
        assert!(refresh(&mut s.db, 20, &halt).is_err());
        assert_eq!(inspect(&s.db, a)?["pagerank"], 0.5);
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
