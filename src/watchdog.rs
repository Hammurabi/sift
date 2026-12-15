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

// Measure net remaining bytes, never bytes submitted. Account for other
// users of the mount and slow readers pinning WAL frames. Rapid oscillation
// requires two consecutive drains to brake and three safe samples to resume.
#[derive(Default)]
struct Trend {
    last: Option<(i64,u64)>,
    rate: u64,
    drains: u8,
    healthy: u8,
    paused: bool,
}
impl Trend {
    fn observe(&mut self, now:i64, room:u64, hard:bool) -> Option<u64> {
        if let Some((then,prior))=self.last {
            let dt=now.saturating_sub(then);
            if (1..=60).contains(&dt) {
                let drain=prior.saturating_sub(room) / dt as u64;
                self.rate=self.rate/2 + drain/2;
                self.drains=if drain>0 {self.drains.saturating_add(1)} else {0};
            } else {
                self.rate=0;
                self.drains=0;
            }
        }
        self.last=Some((now,room));
        let seconds=room.checked_div(self.rate);
        let forecast=self.drains>=2 && seconds.is_some_and(|t|t<30);
        if hard || room==0 || forecast {
            self.paused=true;
            self.healthy=0;
        } else if self.paused {
            if seconds.is_none_or(|t|t>90) {
                self.healthy=self.healthy.saturating_add(1);
            } else {self.healthy=0;}
            if self.healthy>=3 {self.paused=false;}
        }
        seconds
    }
}

pub(super) struct Watchdog {
    trend:Trend,
    interval: u32,
    reserve: u64,
    pub(super) report: Value,
}

impl Watchdog {
    pub(super) fn new(interval: u32, reserve: u64, previous: &Value) -> Self {
        let mut report = previous["integrity"].clone();
        report["interval_secs"] = json!(interval);
        Self { interval, reserve, report, trend:Trend::default() }
    }

    pub(super) fn poll(&mut self, store: &Store) {
        let stamp = now();
        let observed=crate::volume::room(&store.dir);
        let measured=observed.is_ok();
        let physical=observed.unwrap_or(0);
        let held=match crate::draft19::enabled(&store.db) {
            Ok(true)=>crate::draft19::reserved(&store.db).unwrap_or(u64::MAX),
            Ok(false)=>0,
            Err(_)=>u64::MAX,
        };
        let logical=store.budget.saturating_sub(store::occupied(&store.db,&store.dir)
            .unwrap_or(u64::MAX)).saturating_sub(held);
        let room=physical.min(logical.saturating_sub(self.reserve));
        let wal=crate::volume::wal_high(&store.dir).unwrap_or(true);
        let forecast=self.trend.observe(stamp,room,wal);
        let low=self.trend.paused;
        crate::volume::set_throttled(low);
        if measured && physical==0 {
            if let Err(e)=crate::volume::release_for_recovery(&store.dir) {eprintln!("Reserve release deferred: {e:#}");}
        } else if measured && wal {
            // Do not block a heartbeat waiting on a pinned read transaction.
            let _=store.db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");
            if store.db.busy_timeout(std::time::Duration::ZERO).is_ok() {
                let _=store.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
                let _=store.db.busy_timeout(std::time::Duration::from_secs(10));
            }
        }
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
        self.report["space_paused"]=json!(low);
        self.report["wal_paused"]=json!(wal);
        // Keep idle heartbeat deduplication effective. Detailed current byte
        // counts are available via the live /api/stats volume object.
        self.report["exhaustion_seconds"]=json!(forecast.filter(|t|*t<=300));
        wear::emergency(low, self.report["ok"] == false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depletion_brakes_before_zero_and_requires_recovery(){
        let mut t=Trend::default();
        t.observe(0,1000,false);
        t.observe(3,700,false);
        assert!(!t.paused);
        assert_eq!(t.observe(6,400,false),Some(5));
        assert!(t.paused);
        for n in 3..5 {t.observe(n*3,5000,false);assert!(t.paused);}
        t.observe(15,5000,false);
        assert!(!t.paused);
        t.observe(18,5000,true);
        assert!(t.paused);
    }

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
