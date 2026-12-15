//! A short read transaction per interval. Never walk the entire index in a
//! service heartbeat. The full offline 'check' command remains authoritative.
use crate::{columns, store::{self, now, Store}, wear};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};

const BATCH: i64 = 16;

fn sample(db: &Connection, cursor: i64) -> Result<(i64, i64)> {
    let tx = db.unchecked_transaction()?;
    let check: String = tx.query_row("PRAGMA main.quick_check('live_counts')", [], |r| r.get(0))?;
    ensure!(check == "ok", "live counter table failed quick_check");
    let valid: bool = tx.query_row(
        "SELECT ((n_full+n_passage+n_compact>0)=EXISTS(SELECT 1 FROM docs))
            AND ((n_queue>0)=EXISTS(SELECT 1 FROM skim_queue))
            AND ((n_blocked>0)=EXISTS(SELECT 1 FROM blocked))
         FROM live_counts WHERE id=1", [], |row| row.get(0))?;
    ensure!(valid, "collection counter mismatch");
    let mut display = columns::Reader::default();
    let mut query = tx.prepare(&store::urls::expand(&tx,
        "SELECT id,body,title,d.url FROM docs d WHERE id>? ORDER BY id LIMIT ?")?)?;
    let mut rows = query.query([cursor, BATCH])?;
    let (mut last, mut count) = (cursor, 0);
    while let Some(row) = rows.next()? {
        last = row.get(0)?;
        let body = row.get_ref(1)?.as_blob()?;
        let title = row.get_ref(2)?.as_str()?;
        let url = row.get_ref(3)?.as_str()?;
        ensure!(!url.is_empty(), "missing URL for document {last}");
        if !body.is_empty() {
            display.decode(&tx, last, body, title, url)
                .with_context(|| format!("invalid display for document {last}"))?;
        }
        count += 1;
    }
    Ok((if count < BATCH { 0 } else { last }, count))
}

pub(super) struct Watchdog {
    interval: u32,
    reserve: u64,
    pub(super) report: Value,
}

impl Watchdog {
    pub(super) fn new(interval: u32, reserve: u64, previous: &Value) -> Self {
        let mut report = previous["integrity"].clone();
        report["interval_secs"] = json!(interval);
        Self { interval, reserve, report }
    }

    pub(super) fn poll(&mut self, store: &Store) {
        let low = self.reserve != 0 && store::occupied(&store.db, &store.dir)
            .map_or(true, |bytes| store.budget.saturating_sub(bytes) < self.reserve);
        let stamp = now();
        let age = stamp.saturating_sub(self.report["checked_at"].as_i64().unwrap_or(0));
        if self.interval != 0 && !(0..i64::from(self.interval)).contains(&age) {
            let cursor = self.report["cursor"].as_i64().unwrap_or(0);
            match sample(&store.db, cursor) {
                Ok((next, scanned)) => {
                    self.report = json!({"ok":true,"checked_at":stamp,"cursor":next,
                        "sampled":scanned,"interval_secs":self.interval});
                }
                Err(e) => {
                    // Lock contention is not evidence of corruption. Try
                    // again on the next heartbeat with the same cursor.
                    if matches!(e.downcast_ref::<rusqlite::Error>().and_then(|v| v.sqlite_error_code()),
                        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
                    {
                        eprintln!("Integrity probe deferred: {e:#}");
                    } else {
                        eprintln!("Collection paused after integrity probe failure: {e:#}");
                        self.report = json!({"ok":false,"checked_at":stamp,"cursor":cursor,
                            "sampled":0,"interval_secs":self.interval});
                    }
                }
            }
        }
        wear::emergency(low, self.report["ok"] == false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_store_and_bad_counters() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), None)?;
        assert_eq!(sample(&store.db, 99)?, (0, 0));
        store.db.execute("UPDATE live_counts SET n_queue=1", [])?;
        assert!(sample(&store.db, 0).is_err());
        Ok(())
    }
}
