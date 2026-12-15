//! Online SQLite snapshots. Never duplicate a live WAL by copying files.
use crate::store::Store;
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{backup::{Backup, StepResult}, Connection};
use serde_json::{json, Value};
use std::{fs, path::Path, thread, time::Duration};

/// A fresh directory prevents accidental replacement of a store. Publish the
/// ordinary SIFT filename only after verification and closing the new pager.
pub fn backup(store: &Store, destination: &Path) -> Result<Value> {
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
    // Atlas files are derived. Never copy their publication pointers into a
    // standalone backup that has only the live data and source records.
    if output.prepare("SELECT 1 FROM sqlite_schema WHERE name='atlas_publications'")?.exists([])? {
        output.execute("DELETE FROM atlas_publications", [])?;
    }
    let result: String = output.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(result == "ok", "snapshot quick_check failed: {result}");
    // Leave a standalone database even when the source used WAL mode.
    let busy: i64 = output.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    ensure!(busy == 0, "cannot checkpoint the snapshot");
    output.close().map_err(|(_, e)| e)?;
    let file = fs::OpenOptions::new().write(true).open(&partial)?;
    let bytes = file.metadata()?.len();
    file.sync_all()?;
    drop(file);
    fs::rename(&partial, &published)?;
    #[cfg(unix)]
    fs::File::open(destination)?.sync_all()?;
    Ok(json!({"bytes":bytes,"quick_check":result,"directory":destination,"complete":true}))
}
