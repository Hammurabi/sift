//! Continuous Balanced publication. Each immutable range is durable before
//! its SQLite pointer changes. Request threads never run or wait on a build.
use crate::{atlas16::{self,Segment}, atlas_feed, query::{self,Search}, store::Store};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize,Serialize};
use serde_json::{json,Value};
use std::{
    collections::{BTreeMap,HashSet}, fs::{self,File,OpenOptions},
    path::Path, process::{Child,Command,ExitStatus,Stdio},
    sync::{Arc,RwLock,atomic::{AtomicBool,Ordering::Relaxed}},
    thread, time::{Duration,Instant},
};

const ROOT:&str="atlas-live";
const WIDTH:i64=4096;

pub fn duration(raw:&str)->std::result::Result<u64,String> {
    let (number,mul)=match raw.as_bytes().last() {
        Some(b's')=>(&raw[..raw.len()-1],1),
        Some(b'm')=>(&raw[..raw.len()-1],60),
        Some(b'h')=>(&raw[..raw.len()-1],3600),
        _=>(raw,1),
    };
    number.parse::<u64>().ok().and_then(|n|n.checked_mul(mul))
        .filter(|&n|(1..=31_536_000).contains(&n))
        .ok_or_else(||"use a positive duration up to one year, e.g. 10s, 5m or 1h".into())
}

#[derive(Deserialize,Serialize)]
struct Part {
    file:String,
    ids:Vec<i64>,
    #[serde(default)] gaps:String,
    #[serde(default)] modified_ns:u64,
}
#[derive(Deserialize,Serialize)]
struct Manifest {
    token:String, invalidated:i64, parts:Vec<Part>,
    #[serde(default)] name:String,
    #[serde(default)] bytes:u64,
}

fn modified(info:&fs::Metadata)->Result<u64> {
    Ok(info.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_nanos().try_into()?)
}

fn generation(name:&str)->bool {
    name.strip_prefix("gen-").is_some_and(|s|s.len()==32 && s.bytes().all(|c|c.is_ascii_hexdigit()))
}

impl Manifest {
    fn validate(&self,bucket:i64)->Result<()> {
        ensure!(generation(&self.name) && self.token.len()==32 && self.token.bytes().all(|c|c.is_ascii_hexdigit())
                && self.parts.len()<=WIDTH as usize,"invalid publication");
        let mut last=0;
        for (i,p) in self.parts.iter().enumerate() {
            ensure!(p.file==format!("{i:04}/atlas.sft") && !p.ids.is_empty(),"invalid Atlas path");
            for &id in &p.ids {
                ensure!(id>last && (id-1)/WIDTH==bucket,"invalid Atlas ID map");
                last=id;
            }
        }
        Ok(())
    }

    fn measure(&self,root:&Path)->Result<u64> {
        let path=root.join(&self.name);
        ensure!(path.symlink_metadata()?.is_dir(),"missing Atlas generation");
        let mut total=0;
        for part in &self.parts {
            let file=path.join(&part.file);
            ensure!(file.parent().unwrap().symlink_metadata()?.is_dir(),"invalid Atlas subdirectory");
            let info=file.symlink_metadata()?;
            ensure!(info.is_file() && (1..=512<<20).contains(&info.len()),"invalid Atlas file");
            ensure!(part.modified_ns==modified(&info)?,"Atlas file modified outside the publisher");
            total+=info.len();
        }
        Ok(total)
    }
}

// A worker that outlives a crashed supervisor may finish its private stage,
// but only the supervisor can publish. Do not collect an orphan still in use.
fn lock(path:&Path)->Result<File> {
    let file=OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    file.try_lock().context("Atlas publication is already running")?;
    Ok(file)
}

pub fn worker(dir:&Path,bucket:i64,stage:&Path,allowance:u64)->Result<Value> {
    ensure!(stage.parent()==Some(dir.join(ROOT).as_path()) &&
        generation(stage.file_name().and_then(|s|s.to_str()).unwrap_or_default()) &&
        stage.symlink_metadata()?.is_dir(),"invalid worker stage");
    let _guard=lock(&stage.join("worker.lock"))?;
    crate::atlas_build::build(dir,bucket,stage,allowance)
}

fn supervise(mut child:Child, timeout:Duration, stop:&AtomicBool)->Result<ExitStatus> {
    let start=Instant::now();
    loop {
        if let Some(status)=child.try_wait()? {return Ok(status);}
        if stop.load(Relaxed) || start.elapsed()>=timeout {
            let _=child.kill();
            // The thread performing the refresh must never wait indefinitely
            // for a stuck filesystem or process after requesting termination.
            let reap=Instant::now();
            while reap.elapsed()<Duration::from_secs(1) {
                if child.try_wait()?.is_some() {break;}
                thread::sleep(Duration::from_millis(10));
            }
            bail!("snapshot worker cancelled or timed out after {:.2}s",start.elapsed().as_secs_f64());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn clean(root:&Path,db:&Connection)->Result<()> {
    let keep=db.prepare("SELECT json_extract(manifest,'$.name') FROM atlas_publications")?
        .query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
    for entry in fs::read_dir(root)? {
        let entry=entry?;
        let name=entry.file_name().to_string_lossy().to_string();
        if generation(&name) && !keep.contains(&name) && entry.file_type()?.is_dir() {
            let path=entry.path();
            if !path.join(".sift-stage").is_file() {continue;}
            if let Ok(guard)=lock(&path.join("worker.lock")) {
                drop(guard);
                fs::remove_dir_all(&path)?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir:&Path)->Result<()> { File::open(dir)?.sync_all()?; Ok(()) }
#[cfg(not(unix))]
fn sync_dir(_: &Path)->Result<()> {Ok(())}

fn compile(s:&Store,root:&Path,bucket:i64,timeout:u64,stop:&AtomicBool)->Result<()> {
    let allowance=s.atlas_available(atlas_feed::published_bytes(&s.db)?)?;
    let name:String=s.db.query_row("SELECT 'gen-'||lower(hex(randomblob(16)))",[],|r|r.get(0))?;
    let path=root.join(&name);
    fs::create_dir(&path)?;
    File::create_new(path.join(".sift-stage"))?;
    let output=path.join("result.json");
    let errors=path.join("worker.log");
    let mut cmd=Command::new(std::env::current_exe()?);
    for (key,_) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("SIFT_") {cmd.env_remove(key);}
    }
    let child=cmd.arg("--dir").arg(&s.dir)
        .arg("--ram-mib").arg(crate::memory::worker_mib().to_string())
        .arg("snapshot-worker").arg(bucket.to_string()).arg(&path).arg(allowance.to_string())
        .env("SIFT_IMPACT_POSTINGS_BYTES","32")
        .env("TMPDIR",&path).env("TEMP",&path).env("TMP",&path).env("SQLITE_TMPDIR",&path)
        .stdin(Stdio::null()).stdout(File::create_new(&output)?).stderr(File::create_new(&errors)?)
        .spawn()?;
    let status=supervise(child,Duration::from_secs(timeout),stop)?;
    if !status.success() {
        let log=fs::read_to_string(&errors).unwrap_or_default();
        bail!("Atlas worker failed ({status}): {}",log.chars().rev().take(1200).collect::<String>().chars().rev().collect::<String>());
    }
    ensure!(output.metadata()?.len()<=32<<20,"unexpected snapshot report");
    let mut manifest:Manifest=serde_json::from_slice(&fs::read(&output)?)?;
    manifest.name=name;
    manifest.validate(bucket)?;
    for part in &mut manifest.parts {
        part.modified_ns=modified(&path.join(&part.file).symlink_metadata()?)?;
    }
    manifest.bytes=manifest.measure(root)?;
    fs::remove_file(output)?;
    fs::remove_file(errors)?;
    for part in &manifest.parts {sync_dir(path.join(&part.file).parent().unwrap())?;}
    sync_dir(&path)?;
    sync_dir(root)?;
    ensure!(!stop.load(Relaxed),"shutdown requested");
    let body=serde_json::to_string(&manifest)?;
    let token=(0..32).step_by(2).map(|i|u8::from_str_radix(&manifest.token[i..i+2],16))
        .collect::<std::result::Result<Vec<_>,_>>()?;
    // No compile, file read or checksum under the write lock. If writers
    // appended after capture their newer token stays dirty for the next pass.
    ensure!(manifest.bytes<=s.atlas_available(atlas_feed::published_bytes(&s.db)?)?,
            "insufficient space to publish Atlas files");
    let prior:Option<String>=s.db.query_row(
        "SELECT json_extract(manifest,'$.name') FROM atlas_publications WHERE bucket=?",
        [bucket],|r|r.get(0)).optional()?;
    let changed=s.db.execute(
        "INSERT INTO atlas_publications(bucket,token,manifest)
         SELECT ?1,?2,?3 WHERE NOT EXISTS(
           SELECT 1 FROM atlas_invalidations WHERE bucket=?1 AND rev>?4)
         ON CONFLICT(bucket) DO UPDATE SET token=excluded.token,manifest=excluded.manifest",
         params![bucket,token,body,manifest.invalidated])?;
    ensure!(changed==1,"bucket changed during refresh, retrying on next pass");
    if let Some(old)=prior.filter(|n|generation(n) && *n!=manifest.name) {
        let retired=root.join(&old);
        if retired.join(".sift-stage").is_file() {
            if let Err(e)=fs::remove_dir_all(&retired) {
                eprintln!("Deferring cleanup of {old}: {e}");
            }
        }
    }
    Ok(())
}

pub fn refresh(dir:&Path,timeout:u64,stop:&AtomicBool)->Result<Value> {
    pass(dir,timeout,stop,true)
}

fn pass(dir:&Path,timeout:u64,stop:&AtomicBool,audit:bool)->Result<Value> {
    if !audit {
        // Even a very short interval should cost no writes when idle.
        let reader=Store::reader(dir)?;
        if !reader.db.prepare("SELECT 1 FROM atlas_pending LIMIT 1")?.exists([])? {
            return Ok(json!({"rebuilt_buckets":0}));
        }
    }
    ensure!(dir.join("sift.sqlite3").is_file(),"initialize a Balanced store first");
    let s=Store::open(dir,None)?;
    ensure!(atlas_feed::enabled(&s.db)?,"this store was not initialized with --balanced");
    s.db.busy_timeout(Duration::from_millis(500))?;
    let root=s.dir.join(ROOT);
    if !root.try_exists()? {fs::create_dir(&root)?;}
    ensure!(root.symlink_metadata()?.is_dir(),"expected an Atlas directory");
    let _owner=lock(&root.join("publish.lock"))?;
    sync_dir(&s.dir)?;
    let mut changed=Vec::new();
    if audit {
        clean(&root,&s.db)?;
        let mut q=s.db.prepare("SELECT v.bucket,p.manifest,v.token IS p.token
            FROM atlas_versions v LEFT JOIN atlas_publications p USING(bucket) ORDER BY v.bucket")?;
        let mut rows=q.query([])?;
        while let Some(row)=rows.next()? {
            let bucket=row.get::<_,i64>(0)?;
            if row.get::<_,bool>(2)? {
                let m:Manifest=serde_json::from_str(&row.get::<_,String>(1)?)?;
                m.validate(bucket)?;
                if m.measure(&root).ok()==Some(m.bytes) {continue;}
            }
            changed.push(bucket);
        }
    } else {
        changed=s.db.prepare("SELECT bucket FROM atlas_pending ORDER BY bucket")?
            .query_map([],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?;
    }
    let mut failures=Vec::new();
    let mut rebuilt=0;
    for bucket in changed {
        if stop.load(Relaxed) {bail!("shutdown requested");}
        match compile(&s,&root,bucket,timeout,stop) {
            Ok(())=>rebuilt+=1,
            Err(e)=>{
                // After a failure collect the aborted stage before admitting
                // another worker. Normal swaps retire just their own old path.
                clean(&root,&s.db)?;
                failures.push(format!("range {bucket}: {e:#}"));
            }
        }
    }
    ensure!(failures.is_empty(),"{} failed ranges. {}",failures.len(),failures[0]);
    if !audit {return Ok(json!({"rebuilt_buckets":rebuilt}));}
    let (files,documents):(i64,i64)=s.db.query_row(
        "SELECT count(*),coalesce(sum(json_array_length(part.value,'$.ids')),0)
         FROM atlas_publications p,json_each(p.manifest,'$.parts') part",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
    Ok(json!({"rebuilt_buckets":rebuilt,"files":files,"documents":documents,
              "bytes":atlas_feed::published_bytes(&s.db)?}))
}

pub(crate) fn schedule(dir:&Path,interval:u64,timeout:u64,stop:Arc<AtomicBool>) {
    let mut audit=true;
    while !stop.load(Relaxed) {
        let start=Instant::now();
        match pass(dir,timeout,&stop,audit) {
            Ok(report)=>{
                if audit || report["rebuilt_buckets"]!=0 {eprintln!("Atlas refresh {report}");}
                audit=false;
            },
            Err(e) if !stop.load(Relaxed)=>eprintln!("Atlas refresh deferred: {e:#}"),
            _=>{}
        }
        while start.elapsed()<Duration::from_secs(interval) && !stop.load(Relaxed) {
            thread::sleep(Duration::from_millis(200));
        }
    }
}

// Requests clone one Arc, then release the lock before parsing or scoring.
// The loader is the only writer and reuses untouched segments across swaps.
#[derive(Default)]
struct View {
    generation:i64,
    over_limit:bool,
    check_hits:bool,
    invalidated:i64,
    segments:Vec<Arc<Segment>>,
    ranges:BTreeMap<String,std::ops::Range<usize>>,
    memory:usize,
}

#[derive(Default)]
pub struct Reader {
    view:Arc<RwLock<Arc<View>>>,
}

impl Reader {
    fn over_limit(&self,generation:i64)->Result<()> {
        // Mark this generation attempted so the poller never decodes an
        // over-budget index in a tight loop. A new publication can retry.
        let prior=std::mem::replace(&mut *self.view.write().unwrap(),
            Arc::new(View{generation,over_limit:true,..Default::default()}));
        drop(prior);
        eprintln!("Atlas exceeds resident memory share, using the live index");
        Ok(())
    }

    fn reload(&self,s:&Store)->Result<()> {
        let old=self.view.read().unwrap().clone();
        let tx=s.db.unchecked_transaction()?;
        let (generation,invalidated):(i64,i64)=tx.query_row(
            "SELECT published,invalidated FROM atlas_clock WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        if old.generation==generation {return Ok(());}
        let limit=crate::memory::atlas_bytes();
        if atlas_feed::published_bytes(&tx)?>limit as u64 {
            return self.over_limit(generation);
        }
        let mut next=View{generation,invalidated,..Default::default()};
        let rows=tx.prepare("SELECT p.bucket,p.manifest,coalesce(i.rev,0) FROM atlas_publications p
                LEFT JOIN atlas_invalidations i USING(bucket) ORDER BY p.bucket")?
            .query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        let root=s.dir.join(ROOT);
        for (bucket,body,rev) in rows {
            let m:Manifest=serde_json::from_str(&body)?;
            m.validate(bucket)?;
            next.check_hits |= rev>m.invalidated;
            let start=next.segments.len();
            if let Some(range)=old.ranges.get(&m.name) {
                next.segments.extend_from_slice(&old.segments[range.clone()]);
            } else {
                ensure!(m.measure(&root)?==m.bytes,"missing or truncated Atlas range");
                for part in m.parts {
                    let seg=Segment::open(&root.join(&m.name).join(part.file),part.ids)?.with_gaps(&part.gaps)?;
                    next.segments.push(Arc::new(seg));
                }
            }
            next.ranges.insert(m.name,start..next.segments.len());
            for seg in &next.segments[start..] {
                next.memory=next.memory.saturating_add(seg.memory_bytes());
                if next.memory>limit {return self.over_limit(generation);}
            }
        }
        let previous=std::mem::replace(&mut *self.view.write().unwrap(),Arc::new(next));
        drop(previous);
        Ok(())
    }

    pub fn open(s:&Store)->Result<Option<Self>> {
        if !atlas_feed::enabled(&s.db)? {return Ok(None);}
        let reader=Self::default();
        if let Err(e)=reader.reload(s) {
            eprintln!("Using live search: {e:#}");
        }
        Ok(Some(reader))
    }

    pub(crate) fn follow(s:&Store)->Result<Option<Self>> {
        if !atlas_feed::enabled(&s.db)? {return Ok(None);}
        let reader=Self::default();
        let weak=Arc::downgrade(&reader.view);
        let db=Store::reader(&s.dir)?;
        thread::Builder::new().name("atlas-reader".into()).spawn(move|| {
            let mut last_error=None;
            while let Some(view)=weak.upgrade() {
                let reader=Self{view};
                let delay=match reader.reload(&db) {
                    Ok(())=>{last_error=None;250}
                    Err(e)=>{
                        let msg=format!("{e:#}");
                        if last_error.as_ref()!=Some(&msg) {eprintln!("Atlas reader deferred: {msg}");}
                        let prior=std::mem::take(&mut *reader.view.write().unwrap());
                        drop(prior);
                        last_error=Some(msg);
                        5000
                    }
                };
                drop(reader);
                thread::sleep(Duration::from_millis(delay));
            }
        })?;
        Ok(Some(reader))
    }

    pub(crate) fn lookup(&self,db:&Connection,q:&Search)->Result<Option<Value>> {
        let Ok(current)=self.view.try_read().map(|view|view.clone()) else {return Ok(None);};
        if current.segments.is_empty() {return Ok(None);}
        // An append can wait for the next snapshot. Withdrawals cannot.
        // Querying after ranking also covers an edit during a long search.
        let result=atlas16::search_segments(&current.segments,q)?;
        if let Some(page)=&result {
            let changed:i64=db.prepare_cached("SELECT invalidated FROM atlas_clock WHERE id=1")?
                .query_row([],|r|r.get(0))?;
            if current.check_hits || changed!=current.invalidated {
                // A retired hit before this page could have shifted its start.
                if q.offset!=0 {return Ok(None);}
                // IDs in docs are AUTOINCREMENT. A body or title replacement
                // retires that ID. A metadata-only change may keep the ID.
                // Recheck the returned page in one consistent read instead
                // of disabling Atlas globally for every unrelated update.
                let _tx=if db.is_autocommit() {Some(db.unchecked_transaction()?)} else {None};
                let mut visible=db.prepare_cached(
                    "SELECT 1 FROM docs WHERE id=? AND timestamp=? AND lang=?")?;
                for hit in page["results"].as_array().context("missing result page")? {
                    if !visible.exists(params![hit["id"].as_i64(),hit["timestamp"].as_i64(),
                                               hit["lang"].as_str()])? {return Ok(None);}
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn status(&self)->Value {
        let current=self.view.read().unwrap();
        json!({"publication":current.generation,"segments":current.segments.len(),
            "resident_bytes_estimate":current.memory,"over_limit":current.over_limit,"limit_bytes":crate::memory::atlas_bytes()})
    }
}

pub fn search(db:&Connection,reader:Option<&Reader>,q:&Search)->Result<Value> {
    if let Some(reader)=reader {
        if let Some(page)=reader.lookup(db,q)? {return Ok(page);}
    }
    query::search(db,q)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intervals() {
        for (s,n) in [("1h",3600),("2m",120),("7s",7),("14",14)] {
            assert_eq!(duration(s),Ok(n));
        }
        for bad in ["","0","0s","3hr","18446744073709551615h"] {assert!(duration(bad).is_err());}
    }
    #[test]
    fn sleeping_worker() {
        if std::env::var_os("SIFT_TEST_SLEEP").is_some() {thread::sleep(Duration::from_secs(30));}
    }
    #[test]
    fn stalled_workers_are_killed()->Result<()> {
        let now=Instant::now();
        let proc=Command::new(std::env::current_exe()?)
            .args(["--exact","live::tests::sleeping_worker"]).env("SIFT_TEST_SLEEP","yes")
            .stdout(Stdio::null()).spawn()?;
        let result=supervise(proc, Duration::from_millis(100),&AtomicBool::new(false));
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(now.elapsed()<Duration::from_secs(5));
        Ok(())
    }
}
