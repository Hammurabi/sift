//! A compressed adaptive prefix directory. One copy of each document code
//! remains in vector_codes. The radix leaves contain only sorted ID gaps.
//! An insert/update/delete journal makes the visible snapshot searchable
//! before publication and moves old keys out in the same transaction.
use super::{pack, probes, Pool, Scorer, BANDS};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

// Three disjoint sign bands shared by every supported projection width.
const START: [usize; 3] = [0, 6, 12];
const DOMAIN: u32 = 1 << 24;
const PAGE: usize = 128;
const BATCH: i64 = 4096;
// (band and aligned prefix, first ID if a full-depth leaf overflows).
type Key = (u32, i64);

pub(super) fn enabled(db: &Connection) -> Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='vector_radix'")?
        .exists([])?)
}

pub(super) fn init(db: &Connection, wanted: Option<&str>) -> Result<bool> {
    ensure!(matches!(wanted, None | Some("packed" | "sqlite")),
            "SIFT_VECTOR_INDEX must be packed or sqlite");
    if enabled(db)? {
        ensure!(wanted != Some("sqlite"), "packed vector layout already bound");
        return Ok(true);
    }
    if wanted != Some("packed") { return Ok(false); }
    ensure!(!db.prepare("SELECT 1 FROM vector_codes LIMIT 1")?.exists([])?,
            "choose packed vector routing on an empty vector store");
    for i in 0..BANDS {
        db.execute_batch(&format!("DROP INDEX IF EXISTS vector_band_{i}"))?;
    }
    db.execute_batch(
        "CREATE TABLE vector_radix(
             route INTEGER NOT NULL, first INTEGER NOT NULL, body BLOB NOT NULL,
             PRIMARY KEY(route,first)) WITHOUT ROWID;
         CREATE TABLE vector_delta(id INTEGER PRIMARY KEY, prior BLOB);
         CREATE TRIGGER vector_pending_insert AFTER INSERT ON vector_codes BEGIN
             INSERT INTO vector_delta VALUES(new.id,NULL) ON CONFLICT(id) DO NOTHING;
         END;
         CREATE TRIGGER vector_pending_update AFTER UPDATE OF code ON vector_codes
         WHEN substr(new.code,1,15) IS NOT substr(old.code,1,15) BEGIN
             INSERT INTO vector_delta VALUES(old.id,substr(old.code,1,15)) ON CONFLICT(id) DO NOTHING;
         END;
         CREATE TRIGGER vector_pending_delete AFTER DELETE ON vector_codes BEGIN
             INSERT INTO vector_delta VALUES(old.id,substr(old.code,1,15)) ON CONFLICT(id) DO NOTHING;
         END;"
    )?;
    for band in 0..START.len() {
        save(db, (band as u32 * DOMAIN, 0), 0, &[])?;
    }
    Ok(true)
}

pub(crate) fn status(db: &Connection) -> Result<Value> {
    if !enabled(db)? { return Ok(json!({"layout":"sqlite"})); }
    let pending: i64 = db.query_row("SELECT count(*) FROM vector_delta", [], |r|r.get(0))?;
    Ok(json!({"layout":"packed", "pending":pending, "bands":START.len(),
              "max_leaf_ids":PAGE, "flush_rows":BATCH}))
}

fn route(code: &[u8], band: usize) -> Result<u32> {
    ensure!(code.len() >= 15 && band < START.len(), "corrupt vector key");
    let i = START[band];
    Ok(u32::from_be_bytes([band as u8, code[i], code[i+1], code[i+2]]))
}

fn digest(key: Key, body: &[u8]) -> [u8; 8] {
    let mut h = blake3::Hasher::new();
    h.update(b"sift-radix-1");
    h.update(&key.0.to_le_bytes());
    h.update(&key.1.to_le_bytes());
    h.update(body);
    h.finalize().as_bytes()[..8].try_into().unwrap()
}

// Rice parameter k = floor(log2(mean gap)). Summed quotients are
// bounded by 2n even for a page that contains a single enormous ID.
fn encode(key: Key, depth: u8, ids: &[i64]) -> Vec<u8> {
    debug_assert!(ids.len() <= PAGE);
    let prev = key.1.saturating_sub(1).max(0);
    let span = ids.last().copied().unwrap_or(prev) - prev;
    let mean = (span as u64) / ids.len().max(1) as u64;
    let k = mean.max(1).ilog2();
    let mut body = vec![depth, ids.len() as u8, k as u8];
    let mut base = prev;
    let (mut acc, mut used) = (0u128, 0u32);
    for &id in ids {
        let gap = (id - base - 1) as u64;
        base = id;
        used += (gap >> k) as u32;
        while used >= 8 {
            body.push(acc as u8);
            used -= 8;
            acc >>= 8;
        }
        acc |= (1 | ((gap as u128 & ((1u128 << k)-1)) << 1)) << used;
        used += k + 1;
        while used >= 8 {
            body.push(acc as u8);
            used -= 8;
            acc >>= 8;
        }
    }
    if used > 0 { body.push(acc as u8); }
    let tag = digest(key, &body);
    body.extend_from_slice(&tag);
    body
}

fn decode(key: Key, bytes: &[u8]) -> Result<(u8, Vec<i64>)> {
    ensure!((11..=1200).contains(&bytes.len()), "invalid vector leaf length");
    let (raw, tag) = bytes.split_at(bytes.len()-8);
    ensure!(digest(key, raw) == tag, "vector leaf checksum mismatch");
    let (depth, n, k) = (raw[0], usize::from(raw[1]), u32::from(raw[2]));
    ensure!(depth <= 24 && n <= PAGE && k < 63 && key.1 >= 0 &&
            (key.1 == 0 || depth == 24) && key.0 < START.len() as u32*DOMAIN &&
            key.0 % (DOMAIN >> depth) == 0, "invalid vector leaf header");
    let mut base = key.1.saturating_sub(1).max(0) as u128;
    let mut ids = Vec::with_capacity(n);
    let mut data = raw[3..].iter();
    let (mut acc, mut used) = (0u128, 0u32);
    for _ in 0..n {
        let mut high = 0u128;
        while acc == 0 {
            high += u128::from(used);
            acc = u128::from(*data.next().context("short vector quotient")?);
            used = 8;
        }
        let shift = acc.trailing_zeros();
        high += u128::from(shift);
        acc >>= shift + 1;
        used -= shift + 1;
        while used < k {
            acc |= u128::from(*data.next().context("short vector remainder")?) << used;
            used += 8;
        }
        base += 1 + (high << k) + (acc & ((1u128 << k)-1));
        ids.push(i64::try_from(base).context("vector ID overflow")?);
        acc >>= k;
        used -= k;
    }
    ensure!(acc == 0 && data.next().is_none(), "invalid vector padding");
    Ok((depth, ids))
}

fn save(db: &Connection, key: Key, depth: u8, ids: &[i64]) -> Result<()> {
    if ids.is_empty() && key.1 != 0 {
        db.prepare_cached("DELETE FROM vector_radix WHERE route=? AND first=?")?
            .execute(params![key.0,key.1])?;
    } else {
        db.prepare_cached("INSERT INTO vector_radix VALUES(?,?,?)
            ON CONFLICT(route,first) DO UPDATE SET body=excluded.body WHERE body<>excluded.body")?
            .execute(params![key.0,key.1,encode(key, depth, ids)])?;
    }
    Ok(())
}

fn leaf(db: &Connection, key: u32, id: i64) -> Result<Key> {
    Ok(db.prepare_cached("SELECT route,first FROM vector_radix WHERE (route,first)<=(?,?)
             ORDER BY route DESC,first DESC LIMIT 1")?
        .query_row(params![key,id], |r|Ok((r.get(0)?,r.get(1)?)))?)
}

fn read(db: &Connection, key: Key) -> Result<(u8, Vec<i64>)> {
    let mut stmt = db.prepare_cached("SELECT body FROM vector_radix WHERE route=? AND first=?")?;
    let mut rows = stmt.query(params![key.0,key.1])?;
    decode(key, rows.next()?.context("missing vector leaf")?.get_ref(0)?.as_blob()?)
}

// Partition a single overflowing page by the next bit, stopping at 24.
// Exact duplicate prefixes are sliced further by ID instead of creating
// giant blobs on near-duplicate documents.
fn split(db: &Connection, key: Key, depth: u8, rows: &[(i64,u32)]) -> Result<()> {
    if rows.len() <= PAGE {
        return save(db, key, depth, &rows.iter().map(|p|p.0).collect::<Vec<_>>());
    }
    if depth == 24 {
        for (i,chunk) in rows.chunks(PAGE).enumerate() {
            let first = if i == 0 { key.1 } else { chunk[0].0 };
            save(db, (key.0, first), depth, &chunk.iter().map(|p|p.0).collect::<Vec<_>>())?;
        }
        return Ok(());
    }
    let middle = key.0 + (DOMAIN >> (depth+1));
    let (low,high): (Vec<_>,Vec<_>) = rows.iter().copied().partition(|p| p.1 < middle);
    split(db, key, depth+1, &low)?;
    split(db, (middle,0), depth+1, &high)
}

// Pending rows outside the batch still belong under their pre-edit key.
// Resolve the old code even if the document itself was already deleted.
fn published(db: &Connection, id: i64, band: usize) -> Result<u32> {
    let mut stmt = db.prepare_cached(
        "SELECT prior FROM vector_delta WHERE id=?1
         UNION ALL SELECT code FROM vector_codes WHERE id=?1 LIMIT 1")?;
    let mut rows = stmt.query([id])?;
    let row = rows.next()?.context("dangling vector posting")?;
    route(row.get_ref(0)?.as_blob()?, band)
}

fn publish(db: &Connection, changes: BTreeMap<Key,Vec<(i64,bool)>>) -> Result<()> {
    for (key, edits) in changes {
        let (depth, page) = read(db, key)?;
        let mut contents = page.into_iter().collect::<BTreeSet<_>>();
        for (id,add) in edits {
            let changed = if add { contents.insert(id) } else { contents.remove(&id) };
            ensure!(changed, "inconsistent vector page");
        }
        if contents.len() <= PAGE {
            save(db, key, depth, &contents.into_iter().collect::<Vec<_>>())?;
        } else {
            let mut entries = Vec::with_capacity(contents.len());
            let band = (key.0 / DOMAIN) as usize;
            for id in contents {
                let exact = published(db, id, band)?;
                ensure!((key.0..key.0+(DOMAIN>>depth)).contains(&exact), "misrouted vector");
                entries.push((id, exact));
            }
            split(db, key, depth, &entries)?;
        }
    }
    Ok(())
}

// Group edits by their original leaf so a document batch only rewrites
// touched leaves. No document ID appears twice in a journal batch.
fn flush(db: &Connection) -> Result<bool> {
    let mut changes: BTreeMap<Key,Vec<(i64,bool)>> = BTreeMap::new();
    let mut last = 0i64;
    {
        let mut stmt = db.prepare_cached(
            "SELECT d.id,d.prior,v.code FROM vector_delta d LEFT JOIN vector_codes v USING(id)
             ORDER BY d.id LIMIT ?")?;
        let mut rows = stmt.query([BATCH])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            ensure!(id > last, "invalid vector ID");
            last = id;
            let prior: Option<Vec<u8>> = row.get(1)?;
            let now: Option<Vec<u8>> = row.get(2)?;
            for band in 0..START.len() {
                let page = |x: &[u8]| leaf(db,route(x,band)?,id);
                let old = prior.as_deref().map(page).transpose()?;
                let new = now.as_deref().map(page).transpose()?;
                if old == new { continue; }
                if let Some(k) = old { changes.entry(k).or_default().push((id,false)); }
                if let Some(k) = new { changes.entry(k).or_default().push((id,true)); }
            }
        }
    }
    if last == 0 { return Ok(false); }
    db.prepare_cached("DELETE FROM vector_delta WHERE id<=?")?.execute([last])?;
    publish(db, changes)?;
    Ok(true)
}

pub(crate) fn maintain(db: &Connection) -> Result<()> {
    if !enabled(db)? { return Ok(()); }
    while db.prepare_cached("SELECT 1 FROM vector_delta LIMIT 1 OFFSET ?")?.exists([BATCH-1])? {
        ensure!(!db.is_autocommit(), "vector maintenance requires a writer transaction");
        flush(db)?;
    }
    Ok(())
}

pub(crate) fn seal(db: &Connection) -> Result<()> {
    if !enabled(db)? { return Ok(()); }
    if db.is_autocommit() {
        let tx = db.unchecked_transaction()?;
        while flush(&tx)? {}
        tx.commit()?;
    } else {
        while flush(db)? {}
    }
    Ok(())
}

pub(super) fn candidates(db: &Connection, x: &[f64], filtered: bool, pool: &mut Pool,
                         scorer: &Scorer) -> Result<()> {
    let mut ids = Vec::new();
    let signs = pack(x);
    let mut seen = BTreeSet::new();
    for (band, &offset) in START.iter().enumerate() {
        let key = route(&signs, band)?;
        // Alternate ends for a saturated exact prefix. Expand an additional
        // neighborhood for filtered searches to compensate for later exclusions.
        let edge = if band%2 == 0 { 0 } else { i64::MAX };
        let first = leaf(db,key,edge)?;
        let (depth, page) = read(db, first)?;
        ids.extend(page);
        seen.insert(first);
        let width = usize::from(depth).max(6);
        let mut masks = probes(&x[offset*8..],width);
        if filtered {
            let single = masks[1..=width.min(10)].to_vec();
            for i in 6..single.len() {
                for j in 0..i { masks.push(single[i] ^ single[j]); }
            }
        }
        for mask in masks.into_iter().skip(1) {
            let address = leaf(db,key ^ mask,edge)?;
            if seen.insert(address) { ids.extend(read(db,address)?.1); }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    // Dirty documents are scored exactly below. A deleted vector has no
    // code and a replaced vector cannot contribute its stale score.
    let mut lookup = db.prepare_cached("SELECT code FROM vector_codes WHERE id=?1
        AND NOT EXISTS (SELECT 1 FROM vector_delta WHERE id=?1)")?;
    for id in ids {
        let mut rows = lookup.query([id])?;
        if let Some(row) = rows.next()? {
            pool.offer(id,row.get_ref(0)?.as_blob()?,scorer)?;
        }
    }
    let mut delta = db.prepare_cached("SELECT d.id,v.code FROM vector_delta d
        CROSS JOIN vector_codes v WHERE v.id=d.id")?;
    let mut rows = delta.query([])?;
    while let Some(row) = rows.next()? {
        pool.offer(row.get(0)?,row.get_ref(1)?.as_blob()?,scorer)?;
    }
    Ok(())
}

// Direction, canonical interval, unique routing, and per-band counts
// together prove that every published document occurs exactly once.
pub(crate) fn check(db: &Connection) -> Result<()> {
    if !enabled(db)? { return Ok(()); }
    let n: i64 = db.query_row(
        "SELECT (SELECT count(*) FROM vector_codes)
             - (SELECT count(*) FROM vector_delta JOIN vector_codes USING(id))
             + (SELECT count(*) FROM vector_delta WHERE prior IS NOT NULL)", [], |r|r.get(0))?;
    let mut scan = db.prepare("SELECT route,first,body FROM vector_radix ORDER BY route,first")?;
    let mut rows = scan.query([])?;
    let mut expected = 0;
    let mut previous = None;
    let mut counts = [0i64; START.len()];
    while let Some(row) = rows.next()? {
        let key: Key = (row.get(0)?,row.get(1)?);
        let (depth, ids) = decode(key,row.get_ref(2)?.as_blob()?)?;
        if key.1 == 0 {
            ensure!(key.0 == expected, "noncontiguous vector directory");
            expected += DOMAIN >> depth;
        } else {
            ensure!(previous == Some((key.0,24)), "invalid vector overflow");
        }
        previous = Some((key.0,depth));
        let band = (key.0/DOMAIN) as usize;
        for id in ids {
            ensure!(leaf(db,published(db,id,band)?,id)? == key, "misrouted vector ID");
            counts[band] += 1;
        }
    }
    ensure!(expected == DOMAIN*START.len() as u32 && counts == [n; START.len()],
            "incomplete vector directory");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{self, Geometry};

    fn fixture(n: i64, packed: bool) -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE docs(id INTEGER PRIMARY KEY)")?;
        db.execute("WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<?)
                    INSERT INTO docs SELECT i FROM ids", [n])?;
        vector::init(&db)?;
        if packed { assert!(init(&db, Some("packed"))?); }
        vector::init(&db)?;
        assert_eq!(enabled(&db)?, packed);
        assert_eq!(db.prepare("SELECT 1 FROM sqlite_schema WHERE name='vector_band_0'")?.exists([])?, !packed);
        Ok(db)
    }

    fn populate(db: &Connection, n: i64, size: usize, duplicate: bool) -> Result<()> {
        let tx = db.unchecked_transaction()?;
        let dim = size*8;
        vector::index(&tx,1,&vec![1.;dim])?;
        {
            let first: Vec<u8> = tx.query_row("SELECT code FROM vector_codes WHERE id=1", [], |r|r.get(0))?;
            let mut add = tx.prepare("INSERT INTO vector_codes VALUES(?,?)")?;
            let mut code = first;
            let mut seed = 142u64;
            for id in 2..=n {
                if !duplicate {
                    for b in &mut code {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                        *b = (seed>>56) as u8;
                    }
                }
                add.execute(params![id,code])?;
                if id % 1024 == 0 { maintain(&tx)?; }
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[test]
    fn canonical_pages_reject_corrupt_or_crossed_keys() -> Result<()> {
        for n in 0..=PAGE {
            for step in [1,7,33,4096,i64::MAX/PAGE as i64] {
                let mut ids:Vec<_> = (1..=n as i64).map(|i|i*step).collect();
                for key in [(0,0),(1234,step)] {
                    let depth = if key.0==0 {0} else {24};
                    let bytes = encode(key, depth, &ids);
                    assert_eq!(decode(key, &bytes)?.1, ids);
                    assert!(decode(key, &bytes[..bytes.len()-1]).is_err());
                    assert!(decode((key.0+1,key.1), &bytes).is_err());
                }
                if n > 0 {
                    ids[n-1] = i64::MAX;
                    assert_eq!(decode((0,0), &encode((0,0),0,&ids))?.1, ids);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn packed_pending_updates_cascades_and_rollback() -> Result<()> {
        let db = fixture(5000,true)?;
        populate(&db,5000,64,false)?;
        let positive = [1.;512];
        assert_eq!(status(&db)?["pending"],904);
        assert_eq!(vector::search(&db,&positive,1)?[0].0,1);
        check(&db)?;
        seal(&db)?;
        let baseline = vector::search(&db,&positive,12)?;
        assert_eq!(baseline[0].0,1);
        let tx = db.unchecked_transaction()?;
        vector::index(&tx,1,&[-1.;512])?;
        vector::index(&tx,1,&[0.4;512])?;
        tx.execute("DELETE FROM docs WHERE id=1",[])?;
        vector::index(&tx,2,&positive)?;
        assert_eq!(vector::search(&tx,&positive,1)?[0].0,2);
        check(&tx)?;
        seal(&tx)?;
        check(&tx)?;
        assert_eq!(vector::search(&tx,&positive,1)?[0].0,2);
        tx.rollback()?;
        assert_eq!(vector::search(&db,&positive,12)?,baseline);
        assert_eq!(status(&db)?["pending"],0);
        check(&db)?;
        assert!(init(&db,Some("sqlite")).is_err());
        db.execute("UPDATE vector_radix SET body=zeroblob(length(body)) WHERE route=0",[])?;
        assert!(check(&db).is_err());
        Ok(())
    }

    #[test]
    fn standalone_deletions_bound_the_pending_journal() -> Result<()> {
        use crate::store::{Document, Store};
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path(), None)?;
        init(&store.db, Some("packed"))?;
        for i in 0..2 {
            let url = format!("https://example.org/{i}");
            store.put(Document {
                url: url.clone(), text: format!("Document {i}"),
                embedding: Some(vec![1.;128]), ..Document::default()
            })?;
            seal(&store.db)?;
            // An insert and delete before publication leave a NULL prior
            // with no live code. Fill the journal to just below the limit.
            store.db.execute(
                "WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<?)
                 INSERT INTO vector_delta(id) SELECT i+100 FROM ids", [BATCH-1])?;
            assert_eq!(status(&store.db)?["pending"], BATCH-1);
            let removed = if i == 0 { store.remove(&url)? } else { store.block(&url)? };
            assert!(removed);
            assert_eq!(status(&store.db)?["pending"], 0);
            check(&store.db)?;
        }
        Ok(())
    }

    #[test]
    fn full_depth_overflow_and_key_movement() -> Result<()> {
        let db = fixture(5700,true)?;
        populate(&db,5700,16,true)?;
        seal(&db)?;
        check(&db)?;
        let hits = vector::search(&db,&[1.;128],5000)?;
        assert!(hits.len()<=2*PAGE && hits.len()>=PAGE);
        assert_eq!(hits[0].0,1);
        assert_eq!(hits.last().unwrap().0,5700);
        db.execute("UPDATE vector_codes SET code=zeroblob(16)",[])?;
        db.execute("DELETE FROM docs WHERE id%7=0",[])?;
        check(&db)?;
        let tx = db.unchecked_transaction()?;
        maintain(&tx)?;
        check(&tx)?;
        tx.commit()?;
        seal(&db)?;
        check(&db)?;
        let legacy = fixture(1,false)?;
        vector::index(&legacy,1,&[1.;128])?;
        assert!(init(&legacy, Some("packed")).is_err());
        assert!(!enabled(&legacy)?);
        Ok(())
    }

    #[test]
    fn bounded_pool_preserves_cutoff_ties() -> Result<()> {
        let x = vector::rotate(&[1.;512])?;
        let scorer = Scorer::new(&x,Geometry::get()?)?;
        let code = pack(&x);
        let mut pool = Pool::new(12);
        for id in (1..=500).rev() { pool.offer(id,&code,&scorer)?; }
        assert_eq!(pool.finish().into_iter().map(|r|r.0).collect::<Vec<_>>(),(1..=12).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    #[ignore = "compare incremental SQLite occupancy for deterministic random sign codes"]
    fn measure_radix() -> Result<()> {
        let n = 100_000;
        for bytes in [16,32,64] {
            for packed in [false,true] {
                let db = fixture(n,packed)?;
                let used = || db.query_row(
                    "SELECT (page_count-freelist_count)*page_size
                     FROM pragma_page_count(),pragma_freelist_count(),pragma_page_size()", [], |r|r.get::<_,i64>(0));
                let start = used()?;
                let t = std::time::Instant::now();
                populate(&db,n,bytes,false)?;
                seal(&db)?;
                let seconds = t.elapsed().as_secs_f64();
                let per_doc = (used()?-start) as f64/n as f64;
                let query = vec![1.;bytes*8];
                assert_eq!(vector::search(&db,&query,10)?[0].0,1);
                check(&db)?;
                println!("RADIX packed={packed} documents={n} payload={bytes} live_bytes={per_doc:.3} build_seconds={seconds:.3}");
            }
        }
        Ok(())
    }
}
