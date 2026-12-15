//! Automatic service only. Charge SQLite's actual WAL page writes to a
//! process-wide leaky bucket. Idle time can restore at most a minute of
//! allowance. In-flight objects can finish and shutdown never waits here.
use rusqlite::{ffi, Connection};
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct Gate {
    rate: u32,
    total: u64,
    outstanding: f64,
    last: Instant,
    unavailable_since: Option<Instant>,
}
impl Gate {
    fn new(rate: u32) -> Self {
        Self { rate, total: 0, outstanding: 0.0, last: Instant::now(), unavailable_since: None }
    }
    fn charge(&mut self, now: Instant, bytes: u64) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = self.last.max(now);
        self.total = self.total.saturating_add(bytes);
        if self.rate != 0 {
            self.outstanding = (self.outstanding - elapsed * self.per_second()).max(0.0)
                + bytes as f64;
        }
    }
    fn per_second(&self) -> f64 { f64::from(self.rate) * 1048576.0 / 3600.0 }
    fn sample(&mut self, now: Instant, bytes: Option<u64>) {
        self.charge(now, bytes.unwrap_or(0));
        if bytes.is_some() {
            self.unavailable_since = None;
        } else if self.unavailable_since.is_none() {
            // Back off once per outage. Repeated failed probes must not
            // keep extending an outage into a permanent service pause.
            self.unavailable_since = Some(now);
            eprintln!("WAL counters unavailable. Retrying, pacing applies to measured writes only.");
        }
    }
    fn pause(&self) -> bool {
        let retry = self.unavailable_since.is_some_and(|t|
            self.last.saturating_duration_since(t).as_secs() < 3);
        self.rate > 0 && (retry || self.outstanding > self.per_second() * 60.0)
    }
}

static TRACKER: OnceLock<Mutex<Gate>> = OnceLock::new();
pub(crate) fn start(rate: u32) {
    let gate = TRACKER.get_or_init(|| Mutex::new(Gate::new(rate)));
    *gate.lock().unwrap() = Gate::new(rate);
}

// SQLite reports pages written by this pager since the previous reset.
// It does not account for checkpoint writes, flash translation or other processes.
fn pages_written(db:&Connection, reset:bool) -> Option<u64> {
    let mut pages = 0;
    let mut peak = 0;
    // SAFETY: the live SQLite handle is borrowed only for this synchronous
    // status call. Both output pointers are writable local c_int values.
    let rc = unsafe {
        ffi::sqlite3_db_status(db.handle(), ffi::SQLITE_DBSTATUS_CACHE_WRITE,
                               &mut pages, &mut peak, i32::from(reset))
    };
    if rc!=ffi::SQLITE_OK || pages<0 { return None; }
    Some(pages as u64)
}

fn measure(db:&Connection, size:impl FnOnce() -> Option<u32>) -> Option<u64> {
    // A transient failure reading page_size must leave the count intact
    // for the next poll. Idle connections need no SQL or counter reset.
    if pages_written(db, false)? == 0 { return Some(0); }
    let bytes = u64::from(size()?);
    Some(bytes * pages_written(db, true)?)
}

fn page_writes(db:&Connection) -> Option<u64> {
    measure(db, || db.pragma_query_value(None,"page_size",|r|r.get::<_,u32>(0)).ok())
}

pub(crate) fn collect(db: &Connection) {
    let Some(tracker)=TRACKER.get() else { return };
    let bytes=page_writes(db);
    if bytes==Some(0) {return;}
    tracker.lock().unwrap().sample(Instant::now(), bytes);
}

pub(crate) fn paused() -> bool {
    TRACKER.get().is_some_and(|g| {
        let mut gate=g.lock().unwrap();
        gate.charge(Instant::now(),0);
        gate.pause()
    })
}

pub(crate) fn report() -> Value {
    let Some(tracker)=TRACKER.get() else {return Value::Null};
    let mut gate=tracker.lock().unwrap();
    gate.charge(Instant::now(),0);
    json!({"wal_page_bytes":gate.total,"wal_mib_per_hour":gate.rate,
        "paused":gate.pause(),"available":gate.unavailable_since.is_none()})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_burst_and_long_idle_do_not_borrow_future_hours() {
        let mut gate = Gate::new(60);
        let t=gate.last;
        gate.charge(t,1048576);
        assert!(!gate.pause());
        gate.charge(t,524288);
        assert!(gate.pause());
        gate.charge(t+std::time::Duration::from_secs(31),0);
        assert!(!gate.pause());
        gate.charge(t+std::time::Duration::from_secs(86400),2097152);
        assert!(gate.pause());
        assert_eq!(gate.total,3670016);
        let mut off=Gate::new(0);
        off.charge(t,u64::MAX);
        assert!(!off.pause());
    }
    #[test]
    fn failed_samples_back_off_once_and_recover_without_losing_debt() {
        let mut gate = Gate::new(60);
        let t = gate.last;
        gate.sample(t, None);
        assert!(gate.pause());
        gate.sample(t + std::time::Duration::from_secs(4), None);
        assert!(!gate.pause());
        gate.sample(t + std::time::Duration::from_secs(5), Some(2 * 1048576));
        assert!(gate.unavailable_since.is_none());
        assert!(gate.pause());
        gate.charge(t + std::time::Duration::from_secs(66), 0);
        assert!(!gate.pause());
    }
    #[test]
    fn counter_resets_and_reads_are_free() -> anyhow::Result<()> {
        let dir=tempfile::tempdir()?;
        let db=Connection::open(dir.path().join("test.sqlite3"))?;
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE example (n INTEGER);")?;
        assert_eq!(measure(&db, || None), None);
        assert!(page_writes(&db).unwrap()>0);
        db.query_row("SELECT count(*) FROM example",[],|row|row.get::<_,i64>(0))?;
        assert_eq!(measure(&db, || panic!("idle probe requested a page size")), Some(0));
        db.execute("INSERT INTO example VALUES (1)",[])?;
        assert!(page_writes(&db).unwrap()>0);
        Ok(())
    }
}
