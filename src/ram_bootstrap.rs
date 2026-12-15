//! One initial Atlas publication for a bounded WET input. Keep the ordinary
//! writer, but stage its private database in RAM. Only the final snapshot,
//! its ID sequence and the live URL/digest ledger reach persistent storage.
//! A parse failure, size overflow or concurrent edit aborts this entire load.
use super::*;

fn fresh(db: &Connection) -> Result<()> {
    ensure!(enabled(db)? && draft_keys::count(db)? == 0 && reserved(db)? == 0
        && db.prepare("SELECT 1 FROM atlas_clock WHERE id=1 AND published=0 AND bytes=0
            AND NOT EXISTS(SELECT 1 FROM docs)
            AND NOT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name='docs')
            AND NOT EXISTS(SELECT 1 FROM draft_files)
            AND NOT EXISTS(SELECT 1 FROM draft_dead)
            AND NOT EXISTS(SELECT 1 FROM draft_keys)
            AND NOT EXISTS(SELECT 1 FROM atlas_pending)")?.exists([])?,
        "--ram-bootstrap requires a fresh snapshot store");
    Ok(())
}

fn version(db: &Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

pub(crate) fn publish(store: &mut Store, ingest: impl FnOnce(&mut Store) -> Result<Value>)
    -> Result<Value> {
    let root = store.dir.join(ROOT);
    fs::create_dir_all(&root)?;
    ensure!(root.symlink_metadata()?.is_dir(), "expected an Atlas directory");
    let _guard = lock(&root.join("publish.lock"))?;
    sync_dir(&store.dir)?;
    ensure!(enabled(&store.db)?, "RAM bootstrap requires --snapshot-swap");
    cleanup(&store.db, &root)?;
    fresh(&store.db)?;
    let start_version = version(&store.db)?;
    let allowance = (crate::memory::atlas_bytes() / 4).min(256 << 20);
    let mut stage = store.ram_stage(allowance as u64)?;
    fresh(&stage.db)?;
    let mut result = ingest(&mut stage)?;
    ensure!(result["stop"] == "complete" && result["full"] == 0
            && stage.db.prepare("SELECT 1 FROM counters WHERE id=1 AND evicted=0")?.exists([])?,
            "incomplete RAM input, split the source or use standard staged import");
    let started = Instant::now();
    let db = &stage.db;
    let capture_bytes = store::used(db)?;
    let sequence: i64 = db.query_row("SELECT seq FROM sqlite_sequence WHERE name='docs'", [],
                                    |r| r.get(0)).context("empty RAM input")?;
    let mut ids = Vec::<i64>::new();
    let mut digests = Vec::<[u8;32]>::new();
    let mut signals = Vec::<(f64,f64)>::new();
    {
        let mut stmt = db.prepare("SELECT d.id,d.digest,coalesce(r.seo,0.0),coalesce(r.pagerank,0.0)
            FROM docs d LEFT JOIN ranks r ON r.id=d.id ORDER BY d.id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            ensure!(ids.len() < LIMIT, "split RAM input at 32768 documents");
            ids.push(row.get(0)?);
            digests.push(row.get_ref(1)?.as_blob()?.try_into()?);
            signals.push((row.get(2)?,row.get(3)?));
        }
    }
    let n = ids.len();
    ensure!(n > 0 && ids[n-1] <= sequence, "invalid RAM input sequence");
    let mut docs = Vec::with_capacity(n);
    let mut expanded = 0usize;
    atlas_source::load_range(db, ids[0], ids[n-1], None, |id, doc| {
        ensure!(ids.get(docs.len()) == Some(&id), "RAM input identity mismatch");
        expanded += doc.url.len() + doc.title.len() + doc.text.len() + doc.lang.len() + 256;
        ensure!(expanded <= allowance * 2, "split expanded RAM input");
        docs.push(doc);
        Ok(())
    })?;
    ensure!(docs.len() == n, "missing RAM input document");
    drop(stage);
    let shards = atlas16::encode_shards(&docs, &digests, &signals)?;
    let ledger = docs.into_iter().zip(&ids).zip(digests)
        .map(|((d,&id),hash)| (id,d.url,hash,d.timestamp)).collect::<Vec<_>>();
    // A generation per physical shard lets a later compaction retire only
    // the changed ranges. Slice the actual IDs, including any gaps left by
    // replacements and duplicate-body withdrawals during staging.
    let files = shards.len();
    let mut prepared = Vec::with_capacity(files);
    let mut next = 0usize;
    let mut bytes = 0u64;
    for (count, data) in shards {
        ensure!(count > 0 && count <= n-next && !data.is_empty(), "invalid RAM snapshot shard");
        let tag = blake3::hash(&data).to_hex().to_string();
        let size = u64::try_from(data.len())?;
        bytes = bytes.checked_add(size).context("oversized RAM snapshot")?;
        prepared.push((ids[next..next+count].to_vec(), data, size, tag));
        next += count;
    }
    ensure!(next == n, "incomplete RAM snapshot coverage");

    // Hold the real writer lock only for the durable write and manifest
    // switch. A concurrent block, withdrawal or URL insertion invalidates
    // the private copy and cannot be overwritten by this publication.
    let tx = store.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure!(version(&tx)? == start_version, "store changed during RAM bootstrap");
    fresh(&tx)?;
    let cap = half(&tx)?;
    ensure!(cap == store.budget/2 && store::file_bytes(&store.dir)?.saturating_add(bytes)
            <= workspace(cap), "RAM snapshot exceeds draft budget");
    let written = (|| -> Result<u64> {
        // A failed sync or checksum rolls the entire manifest back. No
        // reader can observe a subset of the new files or ledger entries.
        if files > 1 {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS draft_rolling(
                id INTEGER PRIMARY KEY CHECK(id=1))")?;
        }
        for (ids, data, size, tag) in prepared {
            let name: String = tx.query_row("SELECT 'gen-'||lower(hex(randomblob(16)))", [], |r|r.get(0))?;
            let path = root.join(&name);
            let part = Part { file:format!("{name}/0000/atlas.sft"), ids, bytes:size, ..Part::default() };
            fs::create_dir(&path)?;
            File::create_new(path.join(".sift-stage"))?;
            let folder = path.join("0000");
            fs::create_dir(&folder)?;
            {
                let mut file = File::create_new(folder.join("atlas.sft"))?;
                file.write_all(&data)?;
                file.sync_all()?;
            }
            sync_dir(&folder)?;
            sync_dir(&path)?;
            validate_file(&root, &part.file, size, Some(&tag))?;
            install(&tx, &part, &tag)?;
        }
        sync_dir(&root)?;
        draft_keys::insert(&tx, &ledger)?;
        tx.execute("INSERT INTO sqlite_sequence(name,seq) VALUES('docs',?)", [sequence])?;
        tx.execute("UPDATE atlas_clock SET published=1,rev=rev+1,bytes=? WHERE id=1",
                   [i64::try_from(bytes)?])?;
        tx.execute("UPDATE sift_mutation SET corpus=random(),visible=random() WHERE id=1", [])?;
        let sql = store::file_bytes(&store.dir)?;
        ensure!(sql.max(store::used(&tx)?).saturating_add(bytes) <= cap,
                "RAM publication exceeds slot budget");
        tx.commit()?;
        Ok(sql)
    })();
    let sql = match written {
        Ok(sql) => sql,
        Err(e) => {
            // Recover only unreferenced stages, including on an ambiguous
            // commit error. The supervisor repeats this on the next open.
            let _ = cleanup(&store.db, &root);
            return Err(e);
        }
    };
    // A checkpoint can enlarge the database while the WAL still exists.
    // Observe both file lengths before allowing the WAL to be truncated.
    let committed = store::file_bytes(&store.dir).unwrap_or_default();
    let _ = store.db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
    let peak = bytes + sql.max(committed).max(store::file_bytes(&store.dir).unwrap_or_default());
    let _ = store.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    result["bootstrap"] = json!({"seconds":started.elapsed().as_secs_f64(),
        "report":{"compiled_documents":n, "documents":n, "files":files, "bytes":bytes,
                  "capture_bytes":capture_bytes, "expanded_bytes":expanded,
                  "publication_peak_bytes":peak,"rebuilt_buckets":files,"compacted_buckets":0,
                  "worker_starts":0,"worker_reuses":0,"parallel_workers":1}});
    Ok(result)
}
