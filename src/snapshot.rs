//! Online SQLite snapshots. Never duplicate a live WAL by copying files.
use crate::{live, store::Store};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{backup::{Backup, StepResult}, Connection};
use serde_json::{json, Value};
use std::{fs, path::Path, thread, time::Duration};

fn has_seals(db: &Connection) -> Result<bool> {
    Ok(db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='atlas_sealed'")?
        .exists([])?)
}

// Hold the same lock as publication and retirement from before the SQLite
// snapshot until every sealed run it references has been copied. The writer
// can still ingest new pages. An empty table can gain its first sealed range.
fn pin_publications(store: &Store) -> Result<Option<fs::File>> {
    if !has_seals(&store.db)? { return Ok(None); }
    let root = store.dir.join(live::ROOT);
    fs::create_dir_all(&root)?;
    ensure!(root.symlink_metadata()?.is_dir(), "expected an Atlas directory");
    let file = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(root.join("publish.lock"))?;
    file.try_lock_shared().context("Atlas publication in progress, retry backup")?;
    Ok(Some(file))
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<()> { fs::File::open(dir)?.sync_all()?; Ok(()) }
#[cfg(not(unix))]
fn sync_dir(_: &Path) -> Result<()> { Ok(()) }

// The compact source for a sealed range includes its immutable postings.
// Only unsealed ranges can be regenerated entirely from SQLite.
fn copy_publications(db: &Connection, store: &Store, destination: &Path,
                     pinned: bool) -> Result<u64> {
    let seals = has_seals(db)?;
    ensure!(!seals || pinned, "store changed format during backup, retry");
    if !seals || !db.prepare("SELECT 1 FROM atlas_sealed LIMIT 1")?.exists([])? {
        if db.prepare("SELECT 1 FROM sqlite_schema WHERE name='atlas_publications'")?.exists([])? {
            db.execute("DELETE FROM atlas_publications", [])?;
        }
        return Ok(0);
    }

    let root = store.dir.join(live::ROOT);
    let target = destination.join(live::ROOT);
    fs::create_dir(&target)?;
    let tx = db.unchecked_transaction()?;
    tx.execute("DELETE FROM atlas_publications WHERE bucket NOT IN (SELECT bucket FROM atlas_sealed)", [])?;
    let mut total = 0u64;
    {
        let mut keys = tx.prepare("SELECT bucket FROM atlas_sealed ORDER BY bucket")?;
        let mut read = tx.prepare("SELECT manifest FROM atlas_publications WHERE bucket=?")?;
        let mut update = tx.prepare("UPDATE atlas_publications SET manifest=? WHERE bucket=?")?;
        for key in keys.query_map([], |r| r.get::<_, i64>(0))? {
            let bucket = key?;
            let raw: String = read.query_row([bucket], |r| r.get(0))
                .context("missing sealed range publication")?;
            let mut manifest: live::Manifest = serde_json::from_str(&raw)?;
            manifest.validate(bucket)?;
            manifest.measure(&root)?;
            let mut changed = false;
            for part in &mut manifest.parts {
                let path = target.join(&part.file);
                let folder = path.parent().context("missing run directory")?;
                let generation = folder.parent().context("missing generation directory")?;
                if !generation.try_exists()? {
                    fs::create_dir(generation)?;
                    fs::File::create_new(generation.join(".sift-stage"))?.sync_all()?;
                }
                fs::create_dir(folder)?;
                let mut from = fs::File::open(root.join(&part.file))?;
                let mut to = fs::File::create_new(&path)?;
                let bytes = std::io::copy(&mut from, &mut to)?;
                ensure!(bytes == part.bytes, "incomplete sealed Atlas copy");
                total = total.checked_add(bytes).context("backup size overflow")?;
                to.sync_all()?;
                drop(to);
                // Destination filesystems can have different timestamp resolutions.
                let nanos = path.metadata()?.modified()?.duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos().try_into()?;
                if part.modified_ns != nanos {
                    part.modified_ns = nanos;
                    changed = true;
                }
                sync_dir(folder)?;
                sync_dir(generation)?;
            }
            if changed {
                update.execute(rusqlite::params![serde_json::to_string(&manifest)?, bucket])?;
            }
        }
    }
    sync_dir(&target)?;
    tx.commit()?;
    Ok(total)
}

/// A fresh directory prevents accidental replacement of a store. Publish the
/// ordinary SIFT filename only after verification and closing the new pager.
pub fn backup(store: &Store, destination: &Path) -> Result<Value> {
    let pin = pin_publications(store)?;
    fs::create_dir(destination).context("backup requires a new directory under an existing parent")?;
    let partial = destination.join("snapshot.partial");
    let published = destination.join("sift.sqlite3");
    fs::File::create_new(&partial)?;
    let mut output = Connection::open(&partial)?;
    // Pin a single generation so a busy writer cannot keep restarting the
    // backup. Bound retention of the source WAL by its pressure threshold.
    let source = store.db.unchecked_transaction()?;
    source.query_row("SELECT bytes FROM limits WHERE id=1", [], |_| Ok(()))?;
    {
        let copy = Backup::new(&source, &mut output)?;
        let mut retries = 0;
        loop {
            match copy.step(1024)? {
                StepResult::Done => break,
                StepResult::More => {
                    ensure!(!store.pressured()?, "snapshot deferred due to source storage pressure");
                    retries = 0;
                    thread::yield_now();
                }
                StepResult::Busy | StepResult::Locked if retries < 100 => {
                    retries += 1;
                    thread::sleep(Duration::from_millis(50));
                }
                _ => bail!("snapshot stalled, retry when the store is quiet"),
            }
        }
    }
    source.commit()?;
    // A snapshot has no collector. Preserve the scheduler and wear history.
    if output.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='service'")?.exists([])? {
        output.execute("UPDATE service SET stop=0, snapshot=json_set(snapshot,'$.running',json('false'))
                        WHERE id=1", [])?;
    }
    let atlas_bytes = copy_publications(&output, store, destination, pin.is_some())?;
    drop(pin);
    if has_seals(&output)? {
        live::check(&output, destination)?;
    }
    let result: String = output.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(result == "ok", "snapshot quick_check failed: {result}");
    // Leave a standalone database even when the source used WAL mode.
    let busy: i64 = output.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    ensure!(busy == 0, "cannot checkpoint the snapshot");
    output.close().map_err(|(_, e)| e)?;
    let file = fs::OpenOptions::new().write(true).open(&partial)?;
    let bytes = file.metadata()?.len().checked_add(atlas_bytes).context("backup size overflow")?;
    file.sync_all()?;
    drop(file);
    fs::rename(&partial, &published)?;
    sync_dir(destination)?;
    Ok(json!({"bytes":bytes,"atlas_bytes":atlas_bytes,"quick_check":result,
              "directory":destination,"complete":true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{atlas_feed, atlas_file, atlas_terms, live::{Manifest, Part}, store::Document};

    #[test]
    fn sealed_backups_keep_primary_runs_and_refuse_missing_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut store = Store::open(&temp.path().join("source"), None)?;
        atlas_feed::init(&store.db, true)?;
        let doc = Document {
            url: "https://example.test/one".into(), title: "Test".into(),
            text: "Snapshot across publication".into(), timestamp: 100, ..Default::default()
        };
        store.put(doc.clone())?;
        let (lens, cols) = atlas_terms::build(&[doc])?;
        let file = format!("gen-{}/0000/atlas.sft", "a".repeat(32));
        let path = store.dir.join(live::ROOT).join(&file);
        fs::create_dir_all(path.parent().unwrap())?;
        atlas_file::write(&path, &lens, &cols)?;
        let info = path.metadata()?;
        let token: String = store.db.query_row(
            "SELECT lower(hex(token)) FROM atlas_versions WHERE bucket=0", [], |r| r.get(0))?;
        let mut m = Manifest {
            token, watermark: 1, layers: 1,
            parts: vec![Part { file: file.clone(), ids: vec![1], bytes: info.len(),
                tokens: lens[0] as u64,
                modified_ns: info.modified()?.duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos().try_into()?,
                ..Part::default() }], ..Manifest::default()
        };
        m.recount();
        store.db.execute("INSERT INTO atlas_publications(bucket, token, manifest)
            SELECT bucket, token, ? FROM atlas_versions WHERE bucket=0", [serde_json::to_string(&m)?])?;
        store.db.execute("UPDATE atlas_totals SET documents=1, tokens=?, files=1", [lens[0]])?;
        store.db.execute_batch("INSERT INTO atlas_editions VALUES(0,1,0);
            CREATE TABLE IF NOT EXISTS atlas_sealed(bucket INTEGER PRIMARY KEY);
            INSERT INTO atlas_sealed(bucket) VALUES(0);")?;
        let copy = temp.path().join("copy");
        let report = backup(&store, &copy)?;
        assert_eq!(report["atlas_bytes"], info.len());
        fs::remove_file(path)?;
        let db = Store::reader(&copy)?;
        live::check(&db.db, &copy)?;
        let posted = copy.join(live::ROOT).join(file);
        assert!(posted.is_file());
        assert!(posted.parent().unwrap().parent().unwrap().join(".sift-stage").is_file());
        let broken = temp.path().join("broken");
        assert!(backup(&store, &broken).is_err());
        assert!(!broken.join("sift.sqlite3").exists());
        Ok(())
    }
}
