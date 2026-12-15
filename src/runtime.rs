//! Supervises an automatic service. HTTP is bound before collection starts.
//! Archive transfers, crawling and maintenance use separate WAL connections.
use crate::{bootstrap, crawl, ranking, server, store::{now,Store}};
use anyhow::{bail, ensure, Context, Result};
use clap::{Args, ValueEnum};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json,Value};
use std::{
    fs::{self,File,OpenOptions}, net::SocketAddr, path::Path,
    sync::{atomic::{AtomicBool,Ordering},Arc,Mutex},
    thread, time::{Duration,Instant},
};

#[path = "snapshot.rs"]
mod snapshot;
pub use snapshot::backup;
#[path = "watchdog.rs"]
mod watchdog;

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq)]
pub enum Source { Both, Cci, Wet }

#[derive(Args, Debug, Clone)]
pub struct Config {
    #[command(flatten)]
    pub access:server::Access,
    /// HTTP bind address. Non-loopback listeners require --lan.
    #[arg(long,default_value="127.0.0.1:8787")]
    pub bind:SocketAddr,
    /// HTTP query workers.
    #[arg(long,default_value_t=4)]
    pub search_workers:usize,
    /// Maximum simultaneous Common Crawl transfers across both sources (1..16).
    #[arg(long,default_value_t=4)]
    pub seed_workers:usize,
    /// Maximum simultaneous live origins (1..256).
    #[arg(long,default_value_t=16)]
    pub crawl_workers:usize,
    /// Enable optional JavaScript rendering through an isolated Unix socket.
    #[arg(long)]
    pub render_socket:Option<std::path::PathBuf>,
    /// Concurrent browser contexts (1 or 2).
    #[arg(long,default_value_t=1)]
    pub render_workers:usize,
    /// Initial November plan. CCI discovers URLs and WET indexes extracted text.
    #[arg(long,value_enum,default_value="cci")]
    pub seed_source:Source,
    /// New wet/both plans only. WET object count, zero for the full archive.
    #[arg(long,default_value_t=0)]
    pub seed_files:u32,
    /// New plan only. CCI shard count, zero to sample every shard.
    #[arg(long,default_value_t=0)]
    pub cci_files:u32,
    /// New plan only. Maximum HTML URLs sampled per CCI shard.
    #[arg(long,default_value_t=128,value_parser=clap::value_parser!(u32).range(1..=65536))]
    pub cci_urls:u32,
    /// Skip initialization and pause any existing bootstrap during this run.
    #[arg(long)]
    pub no_seed:bool,
    /// Keep live fetching off during this run. Preserve the frontier.
    #[arg(long)]
    pub no_crawl:bool,
    /// Import website seeds once. Repeat for multiple UTF-8 files.
    #[arg(long="seed-list",visible_alias="seed-websites",value_name="FILE")]
    pub seed_lists:Vec<std::path::PathBuf>,
    /// Explicitly register bundled websites, including in --no-seed mode.
    #[arg(long,conflicts_with="no_starter_sites")]
    pub starter_sites:bool,
    /// Omit bundled websites when starting an empty collection.
    #[arg(long)]
    pub no_starter_sites:bool,
    /// Build packed batches directly for automatic WET transfers.
    #[arg(long)]
    pub direct_pack:bool,
    #[command(flatten)]
    pub endurance:crate::wear::Endurance,
    /// Explicit public URL to add to the live frontier. Repeatable.
    #[arg(long="start-url")]
    pub start_urls:Vec<String>,
    /// Capacity including scheduled revisits.
    #[arg(long,default_value_t=100_000)]
    pub max_queue:usize,
    #[arg(long,default_value_t=6)]
    pub max_depth:u16,
    /// Minimum gap between fetches from one origin in milliseconds.
    #[arg(long,default_value_t=2000)]
    pub delay_ms:u64,
    /// Base revisit interval before adaptive scheduling.
    #[arg(long,default_value_t=168)]
    pub refresh_hours:u32,
    /// Optional news revisit cadence in minutes (5..1440). Zero disables.
    #[arg(long,default_value_t=0)]
    pub news_refresh_minutes:u32,
    /// Crawler product token, version and public contact information.
    #[arg(long,default_value="SkimBot/0.3")]
    pub user_agent:String,
    /// Minimum seconds between graph refreshes. Zero disables this timer.
    #[arg(long,default_value_t=21600)]
    pub rank_interval_secs:u32,
    /// Minimum seconds between bounded merges. Zero disables this timer.
    #[arg(long,default_value_t=900)]
    pub maintenance_interval_secs:u32,
    /// Pace automatic collection by SQLite WAL payload MiB per hour. Zero monitors only.
    #[arg(long,default_value_t=0)]
    pub wal_mib_per_hour:u32,
    /// Seconds between bounded integrity samples. Zero disables sampling.
    #[arg(long,default_value_t=86400)]
    pub integrity_interval_secs:u32,
    /// Pause automatic work below this remaining SIFT budget (e.g. 2GiB).
    #[arg(long,value_parser=storage_bytes,default_value="0")]
    pub emergency_free_bytes:u64,
    /// Serve the existing store via read-only handles without starting writers.
    #[arg(long)]
    pub emergency_read_only:bool,
    /// Run only the collector, publisher and maintenance. Pair with a separate read-only service.
    #[arg(long,conflicts_with="emergency_read_only")]
    pub collector_only:bool,
    /// Minimum free bytes on the filesystem, independent of the collection limit.
    #[arg(long,value_parser=storage_bytes,default_value="8MiB")]
    pub min_disk_free:u64,
    /// Preallocate a recovery file on automatic startup. Counts toward --max-storage.
    #[arg(long,value_parser=storage_bytes,default_value="0")]
    pub recovery_reserve:u64,
    /// Replenish an empty rotating workspace after publication. Charged to the same budget.
    #[arg(long,value_parser=storage_bytes,default_value="0")]
    pub swap_workspace:u64,
    /// Pause automatic writes and attempt a checkpoint at this WAL size. Zero disables.
    #[arg(long,value_parser=storage_bytes,default_value="0")]
    pub max_wal_bytes:u64,
    /// Admission limit for decoded rolling segments including reader overlap. Zero disables.
    #[arg(long,value_parser=storage_bytes,default_value="0")]
    pub reader_limit:u64,
    /// Require an existing directory on this separately mounted filesystem (Unix).
    #[arg(long)]
    pub required_mount:Option<std::path::PathBuf>,
    /// Require this token in the existing store's sift.id file.
    #[arg(long)]
    pub store_id:Option<String>,
}

pub fn storage_bytes(s:&str)->std::result::Result<u64,String> {
    let s=s.trim();
    let i=s.find(|c:char|!c.is_ascii_digit()).unwrap_or(s.len());
    let n=s[..i].parse::<u64>().map_err(|_|"expected a whole number with optional storage unit")?;
    let scale=match s[i..].trim().to_ascii_lowercase().as_str() {
        ""|"b"=>1, "kb"=>1000, "mb"=>1_000_000, "gb"=>1_000_000_000, "tb"=>1_000_000_000_000,
        "kib"=>1<<10, "mib"=>1<<20, "gib"=>1<<30, "tib"=>1<<40,
        _=>return Err("use bytes, MB, GB, TB, MiB, GiB or TiB".to_owned()),
    };
    n.checked_mul(scale).ok_or_else(||"storage budget overflow".to_owned())
}

// The OS releases this lock after a crash. Never remove or replace the file
// while another instance could still be holding the original inode.
pub fn acquire(dir:&Path)->Result<File> {
    ensure!(!dir.as_os_str().is_empty(),"directory cannot be empty");
    fs::create_dir_all(dir)?;
    let path=dir.join("engine.sift.lock");
    if let Ok(s)=path.symlink_metadata(){ensure!(s.is_file(),"expected a regular lock file");}
    let lock=OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    lock.try_lock().context("another SIFT collector already owns this directory")?;
    Ok(lock)
}

pub fn status(db:&Connection)->Result<Value>{
    if !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='service'")?.exists([])? {
        return Ok(Value::Null);
    }
    let s:Option<String>=db.query_row("SELECT snapshot FROM service WHERE id=1",[],|r|r.get(0)).optional()?;
    let Some(s)=s else{return Ok(Value::Null)};
    let mut info:Value=serde_json::from_str(&s)?;
    if now().saturating_sub(info["updated_at"].as_i64().unwrap_or(0))>30 {
        info["running"]=json!(false);
    }
    Ok(info)
}

pub fn stop(dir:&Path)->Result<Value>{
    ensure!(dir.join("sift.sqlite3").is_file(),"no SIFT database in this directory");
    let s=Store::open(dir,None)?;
    ensure!(status(&s.db)?["running"]==true,"no active automatic service");
    s.db.execute("UPDATE service SET stop=1 WHERE id=1",[])?;
    Ok(json!({"stop_requested":true}))
}

fn tick(halt:&AtomicBool,ms:u64) {
    let end=Instant::now()+Duration::from_millis(ms);
    while !halt.load(Ordering::Relaxed) && Instant::now()<end {
        thread::sleep(end.saturating_duration_since(Instant::now()).min(Duration::from_millis(250)));
    }
}

#[derive(Default,Clone,serde::Serialize)]
struct Live {
    state:&'static str, workers:usize,jobs:u64,indexed:u64,updated:u64,failed:u64,unchanged:u64,
    refused:u64,retired:u64,next_due:Option<i64>,in_flight:u64,duplicates:u64,removed:u64,
    jobs_per_sec:f64,indexed_per_sec:f64,
    stages:crawl::StageCounts, render_in_flight:u64, render_workers:usize, script_cache_hits:u64,
}

fn live(mut store:Store,mut session:crawl::Session,cfg:crawl::Crawl,
        view:Arc<Mutex<Live>>,halt:Arc<AtomicBool>) {
    // Sample cumulative counters once per second. Polls with no completions
    // must also age out old samples, including when waiting for revisits.
    let mut samples=std::collections::VecDeque::from([(Instant::now(),0_u64,0_u64)]);
    let mut due_check=Instant::now();
    let mut next_seed=Instant::now();
    while !halt.load(Ordering::Relaxed) {
        crate::wear::collect(&store.db);
        if store.pressured().unwrap_or(true) {
            view.lock().unwrap().state="paused";
            if !crate::wear::emergency_active() {
                if let Err(e)=store.relieve_pressure(){ eprintln!("Skim pressure recovery: {e:#}"); }
            }
            tick(&halt,5_000);
            continue;
        }
        // The WAL budget delays new work. It must not pin completed page
        // bodies or defer a removal while the bucket drains. Physical
        // pressure still takes priority over all writes.
        let paused = crate::wear::paused();
        view.lock().unwrap().state = if paused { "paused" } else { "running" };
        if paused && !session.has_in_flight() {
            tick(&halt,500);
            continue;
        }
        if !paused && Instant::now()>=next_seed {
            next_seed=Instant::now()+Duration::from_secs(3);
            if let Err(e)=crate::seeds::resume(&mut store.db,cfg.max_queue) {
                eprintln!("Website seeds deferred: {e:#}");
            }
        }
        let delay=match session.step(&mut store,&cfg) {
            Ok(out)=>{
                let n=|k:&str|out[k].as_u64().unwrap_or(0);
                let idle=n("jobs")==0 && n("in_flight")==0 && out["scanning"]!=true;
                let next=if idle || Instant::now()>=due_check {
                    due_check=Instant::now()+Duration::from_secs(1);
                    Some(store.db.query_row("SELECT min(due) FROM skim_queue",[],|r|r.get(0)).ok().flatten())
                }else{None};
                let mut v=view.lock().unwrap();
                if let Some(deadline)=next { v.next_due=deadline; }
                v.in_flight=n("in_flight");
                v.render_in_flight=n("render_in_flight");
                v.script_cache_hits=n("script_cache_hits");
                if let Ok(delta)=serde_json::from_value(out["stages"].clone()) {
                    v.stages.accumulate(delta);
                }
                v.jobs+=n("jobs");
                v.indexed+=n("indexed");
                v.updated+=n("updated");
                v.failed+=n("failed");
                v.unchanged+=n("unchanged");
                v.refused+=n("refused");
                v.retired+=n("retired");
                v.duplicates+=n("duplicates");
                v.removed+=n("removed");
                let t=Instant::now();
                if t.duration_since(samples.back().unwrap().0)>=Duration::from_secs(1) {
                    while samples.len()>1 && t.duration_since(samples[1].0)>=Duration::from_secs(30) {
                        samples.pop_front();
                    }
                    let (start,jobs,indexed)=samples[0];
                    let secs=t.duration_since(start).as_secs_f64();
                    v.jobs_per_sec=(v.jobs-jobs) as f64 / secs;
                    v.indexed_per_sec=(v.indexed-indexed) as f64 / secs;
                    samples.push_back((t,v.jobs,v.indexed));
                }
                if idle {
                    v.state="idle";
                    // Periodic wakeup also catches newly admitted archive URLs.
                    if v.next_due.is_some_and(|t|t<=now()) {500} else {2_000}
                }else{0}
            }
            Err(e)=>{
                eprintln!("Skim will retry: {e:#}");
                view.lock().unwrap().state="retrying";
                if !crate::wear::emergency_active() { let _=store.relieve_pressure(); }
                5_000
            }
        };
        tick(&halt,delay);
    }
    session.flush(&mut store);
    crate::wear::collect(&store.db);
}

fn due(last:Option<i64>,started:i64,interval:u32)->bool{
    interval!=0 && now().saturating_sub(last.unwrap_or(started))>=i64::from(interval)
}

fn periodic(mut s:Store,cfg:Config,halt:Arc<AtomicBool>,started:i64) -> Result<()> {
    let (mut ranked,mut maintained):(Option<i64>,Option<i64>)=s.db.query_row(
        "SELECT ranked,maintained FROM service WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let mut rank_retry=0;
    let mut maintain_retry=0;
    while !halt.load(Ordering::Relaxed) {
        crate::wear::collect(&s.db);
        if crate::wear::paused() { tick(&halt,1000); continue; }
        if due(maintained,started,cfg.maintenance_interval_secs) && now()>=maintain_retry {
            match s.maintain().and_then(|_|{
                s.db.execute("UPDATE service SET maintained=? WHERE id=1",[now()])?;
                Ok(())
            }){
                Ok(())=>maintained=Some(now()),
                Err(e)=>{eprintln!("Maintenance deferred: {e:#}");maintain_retry=now()+60;}
            }
        }
        crate::wear::collect(&s.db);
        if !crate::wear::paused() && due(ranked,started,cfg.rank_interval_secs) && now()>=rank_retry {
            match ranking::refresh(&mut s.db,20,&halt).and_then(|_|{
                s.db.execute("UPDATE service SET ranked=? WHERE id=1",[now()])?;
                Ok(())
            }){
                Ok(())=>ranked=Some(now()),
                Err(e)=>{eprintln!("PageRank deferred: {e:#}");rank_retry=now()+60;}
            }
        }
        tick(&halt,1000);
    }
    crate::wear::collect(&s.db);
    Ok(())
}


// A timestamp-only update still writes a complete WAL frame. Keep the
// three-second sampling interval for changes, renew an idle lease halfway
// through the 30-second expiration period, and always publish shutdown.
#[derive(Default)]
struct Heartbeat {
    last: Option<(i64, Value)>,
}

impl Heartbeat {
    fn publish(&mut self, db: &Connection, clock: i64, mut info: Value) -> Result<()> {
        // An idle debt countdown should cost no more than a lease renewal.
        // Publish changed pause states and new worker writes immediately.
        let mut state = info.clone();
        if let Some(pacing) = state.get_mut("write_pacing").filter(|p| p.is_object()) {
            pacing["debt_bytes"] = Value::Null;
            if pacing["device"].is_object() {
                let available=pacing["device"]["available"].clone();
                pacing["device"]=json!({"available":available});
            }
        }
        if let Some((then, previous)) = &self.last {
            if info["running"] == true && (0..15).contains(&clock.saturating_sub(*then))
                && *previous == state {
                return Ok(());
            }
        }
        info["updated_at"] = json!(clock);
        ensure!(db.execute("UPDATE service SET snapshot=? WHERE id=1", [info.to_string()])? == 1,
                "missing service snapshot");
        // A failed write must never suppress the next renewal.
        self.last = Some((clock, state));
        Ok(())
    }
}

fn heartbeat(lease:&mut Heartbeat,db:&Connection,started:i64,running:bool,
             boot:&Mutex<bootstrap::Progress>,view:&Mutex<Live>,workers:usize,
             integrity:&Value)->Result<()> {
    let (ranked,maintained):(Option<i64>,Option<i64>)=db.query_row(
        "SELECT ranked,maintained FROM service WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let info=json!({
        "running":running, "started_at":started,
        "write_pacing":crate::wear::report(), "memory":crate::memory::report(),
        "integrity":integrity,
        "site_seeds":crate::seeds::stats(db)?,
        "bootstrap":bootstrap::summary(db,&boot.lock().unwrap(),workers)?,
        "crawl":view.lock().unwrap().clone(),
        "last_rank":ranked,"last_maintain":maintained
    });
    lease.publish(db, now(), info)
}

pub fn run(dir:&Path,budget:Option<u64>,cfg:Config)->Result<Value>{
    run_scheduled(dir,budget,cfg,3600,120)
}

pub fn run_scheduled(dir:&Path,budget:Option<u64>,cfg:Config,interval:u64,timeout:u64)->Result<Value>{
    ensure!((1..=16).contains(&cfg.seed_workers),"use 1 to 16 seed workers");
    cfg.access.validate(cfg.bind)?;
    ensure!((1..=32).contains(&cfg.search_workers),"use 1 to 32 HTTP workers");
    if cfg.emergency_read_only {return emergency(dir,&cfg,false);}
    let mut serving=false;
    match run_writer(dir,budget,&cfg,interval,timeout,&mut serving) {
        Err(err) if !serving && !cfg.collector_only && crate::volume::full(&err)
                && dir.join(crate::store::DB).is_file() => {
            eprintln!("SIFT: automatic startup failed for lack of space ({err:#}). Verifying read-only index.");
            emergency(dir,&cfg,true)
        }
        result=>result,
    }
}

fn emergency(dir:&Path,cfg:&Config,verify:bool)->Result<Value>{
    if verify {
        let s=Store::reader(dir)?;
        let tx=s.db.unchecked_transaction()?;
        ensure!(tx.query_row("PRAGMA quick_check",[],|row|row.get::<_,String>(0))?=="ok",
            "read-only startup failed integrity check");
        crate::atlas_feed::check(&tx)?;
        crate::live::check(&tx,&s.dir)?;
    }
    crate::volume::mark_read_only();
    server::serve_with_access(dir,cfg.bind,cfg.search_workers,cfg.access)?;
    Ok(json!({"stopped":true,"read_only":true}))
}

fn run_writer(dir:&Path,budget:Option<u64>,options:&Config,interval:u64,timeout:u64,serving:&mut bool)->Result<Value> {
    let cfg=options.clone();
    let _owner=acquire(dir)?;
    let result=run_owned(dir,budget,cfg,interval,timeout,serving);
    if result.as_ref().is_err_and(crate::volume::full) && dir.join(crate::store::DB).is_file() {
        if let Err(e)=crate::volume::release(dir){eprintln!("Recovery reserve retained: {e:#}");}
    }
    result
}

fn run_owned(dir:&Path,budget:Option<u64>,cfg:Config,interval:u64,timeout:u64,serving:&mut bool)->Result<Value> {
    ensure!(cfg.news_refresh_minutes==0 || (5..=1440).contains(&cfg.news_refresh_minutes),
            "news refresh must be zero or 5 to 1440 minutes");
    if dir.join(crate::store::DB).is_file() && crate::volume::room(dir)?==0 {
        // Releasing our own interrupted allocations is the only work
        // permitted below the floor. A failed cleanup leaves its charge.
        if let Ok(existing)=Store::publisher(dir) {
            let _=crate::volume::recover(&existing);
            let _=crate::draft19::recover(&existing);
        }
    }
    crate::volume::require(dir,1)?;
    let s=Store::open(dir,budget)?;
    crate::volume::recover(&s)?;
    if let Err(e)=crate::draft19::recover(&s) {
        eprintln!("Deferring recovery of interrupted snapshot: {e:#}");
    }
    crate::volume::provision(&s,cfg.recovery_reserve)?;
    let previous=status(&s.db)?;
    crate::wear::configure(&cfg.endurance,cfg.wal_mib_per_hour,&previous)?;
    let mut watch=watchdog::Watchdog::new(cfg.integrity_interval_secs,cfg.emergency_free_bytes,&previous);
    let root=s.dir.clone();
    let mut crawl_cfg=crawl::Crawl {
        urls:Vec::new(),limit:cfg.crawl_workers,workers:cfg.crawl_workers,
        delay_ms:cfg.delay_ms,user_agent:cfg.user_agent.clone(),max_queue:cfg.max_queue,
        refresh_hours:cfg.refresh_hours,max_depth:cfg.max_depth,
        news_refresh_minutes:cfg.news_refresh_minutes,
        render_socket:cfg.render_socket.clone(),render_workers:cfg.render_workers,
    };
    let mut writer=Store::open(&root,None)?;
    let session=crawl::Session::new(&mut writer,&crawl_cfg)?;
    // Never unexpectedly expand a site-specific, archived or resumed collection.
    let starter = cfg.starter_sites || (!cfg.no_starter_sites && !cfg.no_seed && !cfg.no_crawl
        && cfg.seed_source!=Source::Wet && cfg.start_urls.is_empty() && cfg.seed_lists.is_empty()
        && !s.db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name='service'
            UNION ALL SELECT 1 FROM site_seeds UNION ALL SELECT 1 FROM docs
            UNION ALL SELECT 1 FROM skim_queue LIMIT 1")?.exists([])?);
    if starter || !cfg.seed_lists.is_empty() || !cfg.start_urls.is_empty() {
        crate::seeds::install(&mut writer.db,&cfg.seed_lists,starter,&cfg.start_urls,cfg.max_queue)?;
    }
    crawl_cfg.urls=cfg.start_urls.clone();
    let maintenance=Store::open(&root,None)?;

    s.db.execute_batch("CREATE TABLE IF NOT EXISTS service(
        id INTEGER PRIMARY KEY CHECK(id=1), stop INTEGER NOT NULL DEFAULT 0,
        snapshot TEXT NOT NULL DEFAULT '{}', ranked INTEGER, maintained INTEGER);
        INSERT INTO service(id) VALUES(1) ON CONFLICT(id) DO UPDATE SET stop=0;")?;
    bootstrap::init(&s.db,&cfg)?;
    // Measure setup once. Lease renewals are control traffic and do not
    // charge the worker budget, which could otherwise never drain at idle.
    crate::wear::collect(&s.db);
    crate::wear::collect(&writer.db);
    crate::wear::collect(&maintenance.db);
    let halt=Arc::new(AtomicBool::new(false));
    let boot=Arc::new(Mutex::new(bootstrap::Progress{
        state:if cfg.no_seed {"disabled"} else {"pending"},active:0,
    }));
    let view=Arc::new(Mutex::new(Live{
        state:if cfg.no_crawl {"paused"} else {"idle"},workers:cfg.crawl_workers,
        render_workers:if cfg.render_socket.is_some() {cfg.render_workers} else {0},
        ..Live::default()
    }));
    let started=now();
    let mut lease = Heartbeat::default();
    let mut publish=|running|{
        watch.poll(&s);
        heartbeat(&mut lease,&s.db,started,running,&boot,&view,cfg.seed_workers,&watch.report)
    };
    let has_feed=crate::atlas_feed::enabled(&s.db)?;
    publish(true)?;
    let http=if cfg.collector_only {Vec::new()} else {
        server::listen_with_access(&root,cfg.bind,cfg.search_workers,cfg.access)?
    };
    *serving=true;
    let mut tasks=Vec::new();
    if has_feed {
        let (dir,stop)=(root.clone(),halt.clone());
        tasks.push(thread::spawn(move || crate::live::schedule(&dir,interval,timeout,stop)));
    }
    if !cfg.no_seed {
        let (state,stop,dir)=(boot.clone(),halt.clone(),root.clone());
        let (workers,cap)=(cfg.seed_workers,cfg.max_queue);
        let direct=cfg.direct_pack || crate::ingest::automatic(u64::MAX, true, u64::MAX, workers);
        tasks.push(thread::spawn(move || {
            if let Err(e)=bootstrap::run(dir,workers,cap,state.clone(),stop,direct) {
                eprintln!("Archive coordinator stopped: {e:#}");
                let mut p=state.lock().unwrap();
                p.active=0;
                p.state="error";
            }
        }));
    }
    if !cfg.no_crawl {
        let (stats,stop)=(view.clone(),halt.clone());
        tasks.push(thread::spawn(move ||live(writer,session,crawl_cfg,stats,stop)));
    }
    {
        let (settings,stop)=(cfg.clone(),halt.clone());
        tasks.push(thread::spawn(move || {
            if let Err(e)=periodic(maintenance,settings,stop,started) {
                eprintln!("Periodic maintenance stopped: {e:#}");
            }
        }));
    }
    let mut last=Instant::now();
    loop {
        tick(&halt,500);
        if http.iter().any(thread::JoinHandle::is_finished) {
            halt.store(true,Ordering::Relaxed);
            let _=publish(false);
            bail!("HTTP worker exited");
        }
        match s.db.query_row("SELECT stop FROM service WHERE id=1",[],|r|r.get::<_,bool>(0)) {
            Ok(true)=>break,
            Ok(false)=>{},
            Err(e)=>eprintln!("Could not read stop flag: {e}"),
        }
        if last.elapsed()>=Duration::from_secs(3) {
            if let Err(e)=publish(true) {
                if crate::volume::full(&e) {
                    crate::volume::set_throttled(true);
                    crate::wear::emergency(true,false);
                    let _=crate::volume::release_for_recovery(&root);
                }
                eprintln!("Heartbeat deferred: {e:#}");
            }
            last=Instant::now();
        }
    }
    halt.store(true,Ordering::Relaxed);
    // Keep shutdown bounded even for slow network reads. Any interrupted
    // transaction rolls back, and only a finished object has a completion bit.
    let grace=Instant::now()+Duration::from_secs(3);
    while Instant::now()<grace && tasks.iter().any(|h|!h.is_finished()) {
        thread::sleep(Duration::from_millis(50));
    }
    publish(false)?;
    Ok(json!({"stopped":true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_units_are_explicit_and_checked() {
        assert_eq!(storage_bytes("2TB").unwrap(),2_000_000_000_000);
        assert_eq!(storage_bytes("128MiB").unwrap(),134_217_728);
        assert_eq!(storage_bytes("160000000").unwrap(),160_000_000);
        assert!(storage_bytes("1.5TB").is_err());
        assert!(storage_bytes("18446744073709551615TiB").is_err());
        assert!(storage_bytes("100watts").is_err());
    }

    #[test]
    fn idle_lease_reduces_writes_but_publishes_changes_and_shutdown() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE service(id INTEGER PRIMARY KEY,snapshot TEXT);
                          INSERT INTO service VALUES(1,'{}');")?;
        let mut lease = Heartbeat::default();
        let writes = || db.query_row("SELECT total_changes()", [], |r| r.get::<_, i64>(0));
        let baseline = writes()?;
        let start = now();
        let info = json!({"running":true,"jobs":0});
        for i in 0..100 {
            lease.publish(&db, start + 3*i, info.clone())?;
        }
        assert_eq!(writes()? - baseline, 20);
        assert_eq!(status(&db)?["updated_at"], start + 285);
        let active = json!({"running":true,"jobs":1});
        lease.publish(&db, start + 298, active.clone())?;
        assert_eq!(status(&db)?["jobs"], 1);
        lease.publish(&db, start, active)?;
        assert_eq!(status(&db)?["updated_at"], start);
        lease.publish(&db, start + 1, json!({"running":false}))?;
        assert_eq!(status(&db)?["running"], false);
        assert_eq!(writes()? - baseline, 23);
        Ok(())
    }

    #[test]
    fn heartbeat_goes_stale_after_abrupt_exit()->Result<()> {
        let db=Connection::open_in_memory()?;
        assert!(status(&db)?.is_null());
        db.execute_batch("CREATE TABLE service(id INTEGER,snapshot TEXT);")?;
        db.execute("INSERT INTO service VALUES(1,?)",
            [json!({"running":true,"updated_at":now()-40}).to_string()])?;
        assert_eq!(status(&db)?["running"],false);
        Ok(())
    }
}
