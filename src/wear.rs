//! Automatic service only. Charge SQLite's actual WAL page writes to a
//! process-wide leaky bucket. Idle time can restore at most a minute of
//! allowance. In-flight objects can finish and shutdown never waits here.
use rusqlite::{ffi, Connection};
use serde_json::{json, Value};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

// A separate allowance for indivisible maintenance rewrites. Accumulate
// enough for a large run even at rates below one run per minute. The
// existing WAL debt meter still charges *all* actual writes afterwards.
const MERGE_CAP: f64 = (256 * 1024 * 1024) as f64;
const MERGE_SHARE: f64 = 0.125;

struct Gate {
    rate: u32,
    device: Option<Device>,
    daily: Option<f64>,
    total: u64,
    prior: u64,
    input: u64,
    prior_input: u64,
    reserve_hit: bool,
    integrity_failed: bool,
    outstanding: f64,
    merge_credit: f64,
    last: Instant,
    unavailable_since: Option<Instant>,
}
impl Gate {
    fn new(rate: u32) -> Self {
        Self { rate, device:None, daily:None, total: 0, prior:0, input:0, prior_input:0,
            reserve_hit:false, integrity_failed:false, outstanding: 0.0, merge_credit: 0.0,
            last: Instant::now(), unavailable_since: None }
    }
    // Save the bucket in the existing lease, with no extra transactions.
    // Drain using the old rate while offline. A clock rollback earns no credit.
    fn restore(&mut self, snapshot:&Value, now:i64) {
        let old=&snapshot["write_pacing"];
        self.prior=old["lifetime_wal_page_bytes"].as_u64()
            .or_else(||old["wal_page_bytes"].as_u64()).unwrap_or(0);
        self.prior_input=old["lifetime_input_bytes"].as_u64().unwrap_or(0);
        let elapsed=now.saturating_sub(snapshot["updated_at"].as_i64().unwrap_or(now)).max(0) as f64;
        let remaining=|v:&Value,rate:&str| {
            let debt=v["debt_bytes"].as_u64().unwrap_or(0) as f64;
            (debt-elapsed*v[rate].as_f64().unwrap_or(0.).max(0.)).max(0.)
        };
        if self.rate>0 { self.outstanding=remaining(old,"wal_bytes_per_second"); }
        // Resume accumulated credit without granting a fresh burst after
        // every restart. Offline time does not earn maintenance credit.
        self.merge_credit=old["merge_credit_bytes"].as_u64().map(|n|n as f64)
            .unwrap_or_else(||self.per_second()*60.0*MERGE_SHARE).min(MERGE_CAP);
        if let Some(device)=&mut self.device {
            let d=&old["device"];
            if d["block"].as_str()==Some(device.name.as_str()) {
                device.prior=d["lifetime_host_bytes"].as_u64().unwrap_or(0);
                if device.bytes_sec>0. { device.debt=remaining(d,"bytes_per_second"); }
            }
        }
    }
    fn charge(&mut self, now: Instant, bytes: u64) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = self.last.max(now);
        if let Some(d)=&mut self.device { d.sample(now); }
        self.total = self.total.saturating_add(bytes);
        if self.rate != 0 {
            self.merge_credit=(self.merge_credit + elapsed*self.per_second()*MERGE_SHARE)
                .min(MERGE_CAP);
            self.outstanding = (self.outstanding - elapsed * self.per_second()).max(0.0)
                + bytes as f64;
        }
    }
    fn per_second(&self) -> f64 {
        let rate=f64::from(self.rate)*1048576.0/3600.0;
        // Preserve fractional rates for targets below one MiB/hour.
        self.daily.map_or(rate,|gb|rate.min(gb*1e9/172800.))
    }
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
        self.reserve_hit || self.integrity_failed || self.rate > 0 && (retry || self.outstanding > self.per_second() * 60.0 ||
            self.device.as_ref().is_some_and(|d|d.bytes_sec>0.0 && d.debt>d.bytes_sec*60.0))
    }
    fn merge_budget(&self) -> u64 {
        if self.pause() { 0 }
        else if self.rate == 0 { u64::MAX }
        else { self.merge_credit as u64 }
    }
}

static TRACKER: OnceLock<Mutex<Gate>> = OnceLock::new();

/// Optional host-write budget. Linux can also observe a whole block device.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct Endurance {
    /// Rated drive endurance in decimal TB written.
    #[arg(long,requires="ssd_target_years")]
    pub ssd_tbw: Option<f64>,
    /// Service horizon in years.
    #[arg(long,requires="ssd_tbw")]
    pub ssd_target_years: Option<f64>,
    /// Host TB already consumed before this launch.
    #[arg(long,requires="ssd_tbw")]
    pub ssd_written_tb: Option<f64>,
    /// Optional decimal GB/day target for automatic collection.
    #[arg(long)]
    pub ssd_write_budget_gb_day: Option<f64>,
    /// Linux kernel block device name (e.g. nvme0n1), includes other processes.
    #[arg(long)]
    pub ssd_device: Option<String>,
}
impl Endurance {
    fn budget(&self) -> anyhow::Result<Option<f64>> {
        let mut target=self.ssd_write_budget_gb_day;
        for n in [self.ssd_tbw,self.ssd_target_years,target].into_iter().flatten() {
            anyhow::ensure!(n.is_finite() && n>0.0,"positive finite endurance arguments required");
        }
        if let (Some(total),Some(years))=(self.ssd_tbw,self.ssd_target_years) {
            let used=self.ssd_written_tb.unwrap_or(0.0);
            anyhow::ensure!((0.0..total).contains(&used),"remaining TBW must be positive");
            let remaining=(total-used)*1000.0/(years*365.25);
            target=Some(target.map_or(remaining,|v|v.min(remaining)));
        }
        if let Some(gb)=target {
            anyhow::ensure!((0.001..=1_000_000.0).contains(&gb),"SSD target must be 0.001..1000000 GB/day");
        }
        Ok(target)
    }
}

struct Device {
    name: String,
    count: u64,
    accumulated: u64,
    prior: u64,
    sampled: Instant,
    debt: f64,
    bytes_sec: f64,
    available: bool,
}

fn counter(name:&str) -> Option<u64> {
    let row=std::fs::read_to_string(format!("/sys/class/block/{name}/stat")).ok()?;
    row.split_whitespace().nth(6)?.parse::<u64>().ok()?.checked_mul(512)
}

impl Device {
    fn sample(&mut self,now:Instant) {
        let elapsed=now.saturating_duration_since(self.sampled).as_secs_f64();
        if elapsed<5.0 {return;}
        self.sampled=now;
        self.debt=(self.debt-elapsed*self.bytes_sec).max(0.0);
        if let Some(count)=counter(&self.name) {
            let new=count.saturating_sub(self.count);
            self.count=count;
            self.accumulated=self.accumulated.saturating_add(new);
            if self.bytes_sec>0.0 { self.debt+=new as f64; }
            self.available=true;
        } else {self.available=false;}
    }
}

pub(crate) fn configure(config:&Endurance, explicit:u32, previous:&Value) -> anyhow::Result<()> {
    let target=config.budget()?;
    // A conservative default reserves half the nominal allowance for
    // checkpoints and unmetered costs. This is a proxy, not a drive cap.
    let rate=target.map(|gb|(gb*1e9/48.0/1048576.0).floor().max(1.0) as u32);
    let effective=match rate {Some(limit) if explicit>0=>limit.min(explicit),
        Some(limit)=>limit,None=>explicit};
    let device=if let Some(name)=&config.ssd_device {
        anyhow::ensure!(cfg!(target_os="linux") && !name.is_empty() && name.len()<=128
            && name.bytes().all(|b|b.is_ascii_alphanumeric()||b"_-".contains(&b)),
            "use a Linux block device name without /dev/");
        let count=counter(name).ok_or_else(||anyhow::anyhow!("cannot read block write counter for {name}"))?;
        Some(Device{name:name.clone(),count,accumulated:0,prior:0,sampled:Instant::now(),debt:0.0,
            bytes_sec:target.unwrap_or(0.)*1e9/86400.,available:true})
    } else {None};
    let tracker=TRACKER.get_or_init(||Mutex::new(Gate::new(effective)));
    let mut g=tracker.lock().unwrap();
    *g=Gate::new(effective);
    g.device=device;
    g.daily=target;
    g.restore(previous,crate::store::now());
    Ok(())
}

pub(crate) fn account_input(bytes:u64) {
    if let Some(g)=TRACKER.get() {
        let mut gate=g.lock().unwrap();
        gate.input=gate.input.saturating_add(bytes);
    }
}

pub(crate) fn emergency(reserve_hit:bool, integrity_failed:bool) {
    if let Some(g)=TRACKER.get() {
        let mut gate=g.lock().unwrap();
        gate.reserve_hit=reserve_hit;
        gate.integrity_failed=integrity_failed;
    }
}

pub(crate) fn emergency_active()->bool {
    TRACKER.get().is_some_and(|g|{
        let gate=g.lock().unwrap();
        gate.reserve_hit || gate.integrity_failed
    })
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

pub(crate) fn merge_budget() -> u64 {
    let Some(tracker) = TRACKER.get() else { return u64::MAX };
    let mut gate = tracker.lock().unwrap();
    gate.charge(Instant::now(), 0);
    gate.merge_budget()
}

pub(crate) fn merged(estimate: u64) {
    if let Some(tracker) = TRACKER.get() {
        let mut gate = tracker.lock().unwrap();
        gate.merge_credit = (gate.merge_credit - estimate as f64).max(0.0);
    }
}

pub(crate) fn report() -> Value {
    let Some(tracker)=TRACKER.get() else {return Value::Null};
    let mut gate=tracker.lock().unwrap();
    gate.charge(Instant::now(),0);
    let ratio=|n:u64,d:u64| (d!=0).then(||n as f64/d as f64);
    json!({"wal_page_bytes":gate.total,"wal_mib_per_hour":gate.rate,
        "merge_credit_bytes":gate.merge_credit as u64,
        "merge_bytes_per_second":gate.per_second()*MERGE_SHARE,
        "lifetime_wal_page_bytes":gate.prior.saturating_add(gate.total),
        "input_bytes":gate.input,"lifetime_input_bytes":gate.prior_input.saturating_add(gate.input),
        "wal_bytes_per_input_byte":ratio(gate.total,gate.input),
        "debt_bytes":gate.outstanding.ceil() as u64,"wal_bytes_per_second":gate.per_second(),
        "reserve_hit":gate.reserve_hit,"integrity_failed":gate.integrity_failed,
        "paused":gate.pause(),"available":gate.unavailable_since.is_none(),
        "target_gb_day":gate.daily, "device":gate.device.as_ref().map(|d|
            json!({"block":d.name,"available":d.available,"host_bytes_since_start":d.accumulated,
                "lifetime_host_bytes":d.prior.saturating_add(d.accumulated),
                "debt_bytes":d.debt.ceil() as u64,"bytes_per_second":d.bytes_sec,
                "host_bytes_per_wal_byte":ratio(d.accumulated,gate.total)}))})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maintenance_accumulates_credit_beyond_a_single_minute() {
        let mut gate=Gate::new(8);
        let start=gate.last;
        gate.restore(&json!({}), 100);
        assert!(gate.merge_budget()<32*1024);
        gate.charge(start+std::time::Duration::from_secs(3600),0);
        assert!(gate.merge_budget()>1024*1024);
        gate.charge(gate.last,1024*1024);
        assert_eq!(gate.merge_budget(),0);
        gate.restore(&json!({"write_pacing":{"merge_credit_bytes":57}}), 100);
        assert_eq!(gate.merge_budget(),57);
        assert_eq!(Gate::new(0).merge_budget(),u64::MAX);
    }
    #[test]
    fn restore_drains_only_old_rate_and_survives_clock_rollback() {
        let mut gate=Gate::new(1);
        let state=json!({"updated_at":100,"write_pacing":{"lifetime_wal_page_bytes":98765,
            "lifetime_input_bytes":3000,"debt_bytes":40000,"wal_bytes_per_second":500.0}});
        gate.restore(&state,110);
        assert_eq!((gate.prior,gate.prior_input,gate.total),(98765,3000,0));
        assert_eq!(gate.outstanding,35000.);
        assert!(gate.pause());
        gate.restore(&state,90);
        assert_eq!(gate.outstanding,40000.);
        gate.restore(&state,1000);
        assert!(!gate.pause());
        gate.daily=Some(0.001);
        assert!(gate.per_second()<6.);
        let mut off=Gate::new(0);
        off.reserve_hit=true;
        assert!(off.pause());
    }
    #[test]
    fn endurance_plan_and_limits() -> anyhow::Result<()> {
        let mut s=Endurance{ssd_tbw:Some(1200.0),ssd_target_years:Some(10.0),..Default::default()};
        assert_eq!(s.budget()?.unwrap().floor() as u32,328);
        s.ssd_write_budget_gb_day=Some(100.);
        assert_eq!(s.budget()?, Some(100.));
        s.ssd_written_tb=Some(1200.);
        assert!(s.budget().is_err());
        Ok(())
    }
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
