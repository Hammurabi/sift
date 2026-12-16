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
    let warming=atlas16::exact::connected(&store.dir);
    let mut feed=Vec::new();
    let mut capture = crate::draft_words::Capture::default();
    let mut ledger = Vec::with_capacity(n);
    let mut expanded = 0usize;
    atlas_source::load_range(db, ids[0], ids[n-1], None, |id, doc| {
        ensure!(ids.get(ledger.len()) == Some(&id), "RAM input identity mismatch");
        expanded += doc.url.len() + doc.title.len() + doc.text.len() + doc.lang.len() + 256;
        ensure!(expanded <= allowance * 2, "split expanded RAM input");
        let hash=digests[ledger.len()];
        ledger.push((id,doc.url.clone(),hash,doc.timestamp));
        if warming {feed.push(doc.clone());}
        capture.push(doc,hash)
    })?;
    ensure!(ledger.len() == n, "missing RAM input document");
    drop(stage);
    let shards = atlas16::encode_shards(capture, &digests, &signals)?;
    drop((digests,signals));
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
    bootstrap_room(&tx, &store.dir, store.budget, bytes)?;
    let written = (|| -> Result<u64> {
        // A failed sync or checksum rolls the entire manifest back. No
        // reader can observe a subset of the new files or ledger entries.
        if files > 1 {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS draft_rolling(
                id INTEGER PRIMARY KEY CHECK(id=1))")?;
        }
        install_files(&tx, &root, prepared)?;
        draft_keys::insert(&tx, &ledger)?;
        tx.execute("INSERT INTO sqlite_sequence(name,seq) VALUES('docs',?)", [sequence])?;
        tx.execute("UPDATE atlas_clock SET published=1,rev=rev+1,bytes=? WHERE id=1",
                   [i64::try_from(bytes)?])?;
        tx.execute("UPDATE sift_mutation SET corpus=random(),visible=random() WHERE id=1", [])?;
        let sql = store::file_bytes(&store.dir)?;
        commit_room(&tx, &store.dir, 0)?;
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
    atlas16::exact::deliver(&store.dir,&ids,&feed);
    result["bootstrap"] = json!({"seconds":started.elapsed().as_secs_f64(),
        "report":{"compiled_documents":n, "documents":n, "files":files, "bytes":bytes,
                  "capture_bytes":capture_bytes, "expanded_bytes":expanded,
                  "publication_peak_bytes":peak,"rebuilt_buckets":files,"compacted_buckets":0,
                  "worker_starts":0,"worker_reuses":0,"parallel_workers":1}});
    Ok(result)
}

type Prepared = Vec<(Vec<i64>,Vec<u8>,u64,String)>;

fn install_files(tx: &Connection, root: &Path, prepared: Prepared) -> Result<()> {
    for (ids, data, size, tag) in prepared {
        let name: String = tx.query_row("SELECT 'gen-'||lower(hex(randomblob(16)))", [], |r|r.get(0))?;
        let path = root.join(&name);
        let part = Part { file:format!("{name}/0000/atlas.sft"), ids, bytes:size, ..Part::default() };
        fs::create_dir(&path)?;
        // Make ownership durable before a partially allocated shard can
        // survive a crash. Cleanup must never delete an unmarked payload.
        File::create_new(path.join(".sift-stage"))?.sync_all()?;
        sync_dir(&path)?;
        let folder = path.join("0000");
        fs::create_dir(&folder)?;
        {
            let mut file = File::create_new(folder.join("atlas.sft"))?;
            crate::volume::allocate(&file, size)?;
            file.write_all(&data)?;
            file.sync_all()?;
        }
        sync_dir(&folder)?;
        sync_dir(&path)?;
        validate_file(root, &part.file, size, Some(&tag))?;
        install(tx, &part, &tag)?;
    }
    sync_dir(root)?;
    Ok(())
}

/// A WET append window keeps compact token identifiers and compressed
/// witnesses. It never clones the accumulated SQL ledger into memory, nor
/// writes the temporary full bodies into the serving directory.
#[derive(Default)]
struct Window {
    capture: crate::draft_words::Capture,
    feed:Vec<store::Document>,
    rows: Vec<(i64,String,[u8;32],i64)>,
    signals: Vec<(f64,f64)>,
    urls: std::collections::HashMap<String,[u8;32]>,
    bodies: HashSet<[u8;32]>,
    expanded: usize,
}

pub(crate) struct Windows<'a> {
    store: &'a mut Store,
    pages: usize,
    allowance: usize,
    window: Window,
    warming: bool,
    published: u64,
    indexed: u64,
    blocked: u64,
    duplicates: u64,
    conflicts: u64,
    peak: u64,
    largest: usize,
}

impl<'a> Windows<'a> {
    pub(crate) fn new(store: &'a mut Store, pages: usize) -> Result<Self> {
        ensure!((1..=LIMIT).contains(&pages) && dynamic(&store.db)? && enabled(&store.db)?,
                "--publish-pages requires a dynamic --balanced --snapshot-swap store");
        ensure!(!store.db.prepare("SELECT 1 FROM docs LIMIT 1")?.exists([])?,
                "publish pending edits with atlas refresh before appending WET windows");
        Ok(Self {
            warming:atlas16::exact::connected(&store.dir),
            store, pages, allowance: (crate::memory::atlas_bytes()/2).min(160 << 20),
            window: Window::default(), published: 0, indexed: 0, blocked: 0,
            duplicates: 0, conflicts: 0, peak: 0, largest: 0,
        })
    }

    pub(crate) fn push(&mut self, batch: Vec<store::Document>) -> Result<()> {
        for mut d in batch {
            // Sink::push has already canonicalized the URL and assigned a
            // title and capture time. Match the regular writer's metadata.
            d.title = store::clean(&d.title, 1024);
            if d.title.is_empty() { d.title = store::clean(&d.text, 120); }
            d.lang = store::clean(&d.lang, 24).to_lowercase();
            d.tier = "full".into();
            let expanded = d.text.len() + d.title.len() + d.url.len() + d.lang.len() + 256;
            if self.window.expanded + expanded > self.allowance { self.flush()?; }
            ensure!(expanded <= self.allowance, "page exceeds publication window");
            let db = &self.store.db;
            if store::archive_excluded(db, &d.url)? {
                self.blocked += 1;
                continue;
            }
            let digest = crate::draft_words::digest(&d.text);
            if let Some(old) = self.window.urls.get(&d.url) {
                if old != &digest { self.conflicts += 1; } else { self.duplicates += 1; }
                continue;
            }
            let body = draft_keys::digest(db, &digest)?;
            if let Some((id,_)) = draft_keys::url(db, &d.url)? {
                if body != Some(id) { self.conflicts += 1; } else { self.duplicates += 1; }
                continue;
            }
            if body.is_some() || !self.window.bodies.insert(digest) {
                self.duplicates += 1;
                continue;
            }
            let seo = crate::ranking::on_page(&d, &url::Url::parse(&d.url)?).1;
            self.window.urls.insert(d.url.clone(), digest);
            self.window.rows.push((0, d.url.clone(), digest, d.timestamp));
            self.window.signals.push((seo, 0.0));
            if self.warming {self.window.feed.push(d.clone());}
            self.window.capture.push(d, digest)?;
            self.window.expanded += expanded;
            if self.window.rows.len() == self.pages { self.flush()?; }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.window.rows.is_empty() { return Ok(()); }
        let Window {capture, mut rows, signals, feed, ..} = std::mem::take(&mut self.window);
        let digests = rows.iter().map(|r| r.2).collect::<Vec<_>>();
        let output = atlas16::encode_shards(capture, &digests, &signals)?;
        let bytes = output.iter().try_fold(0u64, |sum,(_,data)| {
            sum.checked_add(data.len() as u64).context("oversized publication")
        })?;
        let root = self.store.dir.join(ROOT);
        fs::create_dir_all(&root)?;
        ensure!(root.symlink_metadata()?.is_dir(), "invalid Atlas directory");
        let _guard = lock(&root.join("publish.lock"))?;
        sync_dir(&self.store.dir)?;
        cleanup(&self.store.db, &root)?;

        // Allocate IDs only now, under the real writer lock. Recheck URL
        // restrictions against the committed store. draft_keys::insert
        // rejects a URL or digest concurrently added by another process.
        let tx = self.store.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure!(!tx.prepare("SELECT 1 FROM docs LIMIT 1")?.exists([])? && reserved(&tx)? == 0,
            "pending work, run atlas refresh and replay this input");
        bootstrap_room(&tx, &self.store.dir, self.store.budget, bytes)?;
        let active = atlas_feed::published_bytes(&tx)?;
        let total = active.checked_add(bytes).context("snapshot size overflow")?;
        let mut sequence: i64 = tx.query_row(
            "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name='docs'),0)", [], |r| r.get(0))?;
        ensure!(sequence > 0 || (sequence == 0 && active == 0), "invalid last document ID");
        for row in &mut rows {
            ensure!(!store::archive_excluded(&tx, &row.1)?, "withdrawal during WET append, replay input");
            sequence = sequence.checked_add(1).context("document ID overflow")?;
            row.0 = sequence;
        }
        let mut prepared = Vec::with_capacity(output.len());
        let mut first = 0;
        for (count,data) in output {
            ensure!(count > 0 && count <= rows.len()-first && !data.is_empty(),
                    "invalid WET append shard");
            let ids = rows[first..first+count].iter().map(|r|r.0).collect();
            let tag = blake3::hash(&data).to_hex().to_string();
            let size = data.len() as u64;
            prepared.push((ids, data, size, tag));
            first += count;
        }
        ensure!(first == rows.len(), "incomplete WET publication coverage");
        let written = (|| -> Result<u64> {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS draft_rolling(id INTEGER PRIMARY KEY CHECK(id=1))")?;
            draft_keys::insert(&tx, &rows)?;
            if tx.execute("UPDATE sqlite_sequence SET seq=? WHERE name='docs'", [sequence])? == 0 {
                tx.execute("INSERT INTO sqlite_sequence(name,seq) VALUES('docs',?)", [sequence])?;
            }
            mark_append(&root)?;
            install_files(&tx, &root, prepared)?;
            tx.execute("UPDATE atlas_clock SET published=published+1,rev=rev+1,bytes=? WHERE id=1",
                       [i64::try_from(total)?])?;
            tx.execute("UPDATE sift_mutation SET corpus=random(),visible=random() WHERE id=1", [])?;
            let sql = store::file_bytes(&self.store.dir)?;
            commit_room(&tx, &self.store.dir, 0)?;
            tx.commit()?;
            Ok(sql)
        })();
        let before = match written {
            Ok(sql) => sql,
            Err(e) => {
                let _ = cleanup(&self.store.db, &root);
                return Err(e);
            }
        };
        // The committed manifest now accounts for every installed shard.
        // A leftover marker merely keeps conservative scans enabled.
        if let Err(e) = clear_append(&root) {
            eprintln!("Atlas append marker cleanup deferred: {e:#}");
        }
        let committed = store::file_bytes(&self.store.dir)?;
        let _ = self.store.db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
        let peak = total + before.max(committed).max(store::file_bytes(&self.store.dir)?);
        if self.warming {
            // A long-lived reader prevents the automatic last-close checkpoint.
            // Attempt truncation without assuming that another reader released the WAL.
            let _=self.store.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
            drop(_guard);
            let ids=rows.iter().map(|r|r.0).collect::<Vec<_>>();
            atlas16::exact::deliver(&self.store.dir,&ids,&feed);
        }
        self.peak = self.peak.max(peak);
        self.published += 1;
        self.indexed += rows.len() as u64;
        self.largest = self.largest.max(rows.len());
        Ok(())
    }

    pub(crate) fn finish(mut self, mut result: Value) -> Result<Value> {
        self.flush()?;
        ensure!(result["submitted"] == self.indexed + self.blocked + self.duplicates + self.conflicts,
                "incomplete WET accounting");
        result["indexed"] = json!(self.indexed);
        result["blocked"] = json!(self.blocked);
        result["duplicate"] = json!(self.duplicates);
        result["skipped_conflicting_urls"] = json!(self.conflicts);
        if self.conflicts > 0 && result["stop"] == "complete" {
            result["stop"] = json!("conflicting URLs skipped, use regular import for replacements");
        }
        result["append_only"] = json!(true);
        result["publications"] = json!(self.published);
        result["largest_window"] = json!(self.largest);
        result["publication_peak_bytes"] = json!(self.peak);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_append_is_charged_until_cleanup() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let s = Store::open(temp.path(), Some(16 << 20))?;
        atlas_feed::initialize(&s.db, true, true)?;
        drop(s);
        let s = Store::publisher(temp.path())?;
        let root = s.dir.join(ROOT);
        fs::create_dir_all(&root)?;
        let _guard = lock(&root.join("publish.lock"))?;
        let shard = |id: i64, size: usize| {
            let data = vec![id as u8; size];
            let tag = blake3::hash(&data).to_hex().to_string();
            vec![(vec![id], data, size as u64, tag)]
        };
        {
            let tx = s.db.unchecked_transaction()?;
            install_files(&tx, &root, shard(1, 4096))?;
            tx.execute("UPDATE atlas_clock SET bytes=4096", [])?;
            tx.commit()?;
        }
        {
            let tx = s.db.unchecked_transaction()?;
            mark_append(&root)?;
            install_files(&tx, &root, shard(2, 8192))?;
            // Simulate process death after fsync but before COMMIT.
        }
        let active = atlas_feed::published_bytes(&s.db)?;
        assert_eq!(active, 4096);
        assert!(append_pending(&root)?);
        assert_eq!(atlas_charge(&s.dir, active, 0)?, 12288);
        assert_eq!(atlas_charge(&s.dir, active, 16384)?, 20480);
        cleanup(&s.db, &root)?;
        assert!(!append_pending(&root)?);
        assert_eq!(atlas_charge(&s.dir, 0, 0)?, 4096);
        assert_eq!(atlas_charge(&s.dir, active, 0)?, active);
        Ok(())
    }

    #[test]
    fn foreign_append_marker_is_never_replaced_or_deleted() -> Result<()> {
        let root = tempfile::tempdir()?;
        let marker = root.path().join(APPEND_MARKER);
        fs::write(&marker, b"foreign")?;
        assert!(mark_append(root.path()).is_err());
        assert!(clear_append(root.path()).is_err());
        assert_eq!(fs::read(marker)?, b"foreign");
        Ok(())
    }
}
