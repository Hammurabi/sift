//! Continuous Balanced publication. Each immutable range is durable before
//! its SQLite pointer changes. Request threads never run or wait on a build.
use crate::{atlas16::{self,Run}, atlas_file, atlas_feed, query::{self,Search}, store::Store};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize,Serialize};
use serde_json::{json,Value};
use std::{
    collections::{BTreeMap,BTreeSet,HashSet}, fs::{self,File,OpenOptions},
    path::Path, process::{Child,Command,ExitStatus,Stdio},
    sync::{Arc,OnceLock,RwLock,atomic::{AtomicBool,Ordering::Relaxed}},
    thread, time::{Duration,Instant},
};

pub(crate) const ROOT:&str="atlas-live";
pub(crate) const WIDTH:i64=4096;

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


static WORKERS:OnceLock<usize>=OnceLock::new();
static COMPACT:AtomicBool=AtomicBool::new(false);
pub fn configure(request:Option<u32>,ram:u32,compact:bool) {
    let cpus=thread::available_parallelism().map_or(1,usize::from);
    let preferred=request.map_or(cpus.min(4),|n|n as usize);
    WORKERS.get_or_init(||preferred.clamp(1,16).min((ram/256).max(1) as usize));
    COMPACT.store(compact,Relaxed);
}
fn workers()->usize {*WORKERS.get().unwrap_or(&1)}

#[derive(Default,Deserialize,Serialize,Clone,PartialEq)]
pub(crate) struct Part {
    pub file:String, pub ids:Vec<i64>,
    #[serde(default,skip_serializing_if="Vec::is_empty")] pub deleted:Vec<u8>,
    pub bytes:u64, pub tokens:u64, pub modified_ns:u64,
}

impl Part {
    pub fn dead(&self,i:usize)->bool {
        self.deleted.get(i/8).is_some_and(|b|b&(1<<(i%8))!=0)
    }
    pub fn live(&self)->usize {
        self.ids.len().saturating_sub(self.deleted.iter().map(|b|b.count_ones() as usize).sum())
    }
    fn generation(&self)->&str {self.file.split('/').next().unwrap_or("")}
}

#[derive(Default,Deserialize,Serialize)]
pub(crate) struct Manifest {
    pub token:String, pub invalidated:i64, pub parts:Vec<Part>, pub bytes:u64,
    pub watermark:i64, pub docs:u64, pub tokens:u64, pub layers:u32,
}
fn modified(info:&fs::Metadata)->Result<u64> {
    Ok(info.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_nanos().try_into()?)
}

fn generation(name:&str)->bool {
    name.strip_prefix("gen-").is_some_and(|s|s.len()==32 && s.bytes().all(|c|c.is_ascii_hexdigit()))
}

impl Manifest {
    pub fn recount(&mut self) {
        self.docs=self.parts.iter().map(|p|p.live() as u64).sum();
        self.bytes=self.parts.iter().map(|p|p.bytes).sum();
        self.tokens=self.parts.iter().map(|p|p.tokens).sum();
        if self.parts.is_empty() {self.layers=0;}
    }
    fn dead(&self)->usize {self.parts.iter().map(|p|p.ids.len()-p.live()).sum()}
    fn defer(&self)->bool { self.layers>=10 || (self.dead()>=32 && self.dead()*3>=self.docs as usize) }
    pub fn validate(&self,bucket:i64)->Result<()> {
        ensure!(self.token.len()==32 && self.token.bytes().all(|c|c.is_ascii_hexdigit()) &&
            self.parts.len()<=WIDTH as usize && self.layers<=(WIDTH as u32)*4 &&
            (self.watermark==0 || (self.watermark>0 && (self.watermark-1)/WIDTH==bucket)),"invalid publication");
        let mut occupied=[0u64;64];
        let (mut docs,mut bytes,mut tokens)=(0,0u64,0u64);
        for p in &self.parts {
            let path=p.file.split('/').collect::<Vec<_>>();
            ensure!(path.len()==3 && generation(path[0]) && path[1].len()==4 &&
                path[1].bytes().all(|c|c.is_ascii_digit()) && path[2]=="atlas.sft" &&
                !p.ids.is_empty() && p.ids.len()<=WIDTH as usize &&
                (p.deleted.is_empty() || p.deleted.len()==p.ids.len().div_ceil(8)) &&
                (1..=512<<20).contains(&p.bytes) && p.tokens<=1u64<<40,"invalid Atlas part");
            let mut last=0;
            for (i,&id) in p.ids.iter().enumerate() {
                ensure!(id>last && id<=self.watermark && (id-1)/WIDTH==bucket,"invalid Atlas ID map");
                last=id;
                if !p.dead(i) {
                    let k=((id-1)%WIDTH) as usize;
                    ensure!(occupied[k/64]&(1<<(k%64))==0,"duplicate live ID");
                    occupied[k/64]|=1<<(k%64);
                    docs+=1;
                }
            }
            bytes+=p.bytes;
            tokens+=p.tokens;
        }
        ensure!(docs==self.docs && bytes==self.bytes && tokens==self.tokens,"invalid Atlas totals");
        Ok(())
    }
    fn measure(&self,root:&Path)->Result<()> {
        for p in &self.parts {
            let file=root.join(&p.file);
            ensure!(root.join(p.generation()).symlink_metadata()?.is_dir() &&
                file.parent().unwrap().symlink_metadata()?.is_dir(),"invalid Atlas directory");
            let info=file.symlink_metadata()?;
            ensure!(info.is_file() && info.len()==p.bytes && p.modified_ns==modified(&info)?,
                "missing or altered Atlas file");
        }
        Ok(())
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
        thread::sleep(Duration::from_millis(3));
    }
}


fn remove_stage(root:&Path,name:&str) ->Result<()> {
    let path=root.join(name);
    if generation(name) && path.symlink_metadata().is_ok_and(|m|m.is_dir()) &&
       path.join(".sift-stage").is_file() {
        if let Ok(guard)=lock(&path.join("worker.lock")) {
            drop(guard);
            fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

// The manual integrity check verifies data blocks, including damage that
// preserves file size and timestamp. Normal refresh audits just metadata.
pub(crate) fn check(db:&Connection,dir:&Path)->Result<()> {
    if !atlas_feed::enabled(db)? {return Ok(());}
    let root=dir.join(ROOT);
    let mut statement=db.prepare("SELECT bucket,manifest FROM atlas_publications")?;
    let mut rows=statement.query([])?;
    let (mut docs,mut tokens,mut files)=(0u64,0u64,0usize);
    while let Some(row)=rows.next()? {
        let m:Manifest=serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        m.validate(row.get(0)?)?;
        m.measure(&root)?;
        docs+=m.docs;
        tokens+=m.tokens;
        files+=m.parts.len();
        for p in m.parts {
            let d=atlas_file::Directory::open(&root.join(&p.file))?;
            d.verify()?;
            ensure!(d.lens().len()==p.ids.len() &&
                d.lens().iter().enumerate().filter(|(i,_)|!p.dead(*i))
                    .map(|(_,n)|u64::from(*n)).sum::<u64>()==p.tokens,"invalid live document lengths");
        }
    }
    let totals:(i64,i64,i64)=db.query_row("SELECT documents,tokens,files FROM atlas_totals WHERE id=1",
        [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    ensure!((docs,tokens,files)==(u64::try_from(totals.0)?,u64::try_from(totals.1)?,usize::try_from(totals.2)?),
        "invalid Atlas corpus counters");
    Ok(())
}

fn clean(root:&Path,keep:&HashSet<String>)->Result<()> {
    for entry in fs::read_dir(root)? {
        let name=entry?.file_name().to_string_lossy().to_string();
        if !keep.contains(&name) && generation(&name) {
            remove_stage(root,&name)?;
            // A surviving compiler still owns this stage. Its space cannot
            // safely be granted a second time until the next audit.
            ensure!(!root.join(&name).join(".sift-stage").try_exists()?,
                "waiting for a previous Atlas worker to stop");
        }
    }
    Ok(())
}
struct Job {bucket:i64,name:String,full:bool}
#[derive(Deserialize)]
struct Prepared {manifest:Manifest,compiled:usize}
#[cfg(unix)]
fn sync_dir(dir:&Path)->Result<()> { File::open(dir)?.sync_all()?; Ok(()) }
#[cfg(not(unix))]
fn sync_dir(_: &Path)->Result<()> {Ok(())}

fn compile(dir:&Path,root:&Path,job:&Job,allowance:u64,timeout:u64,stop:&AtomicBool)->Result<Prepared> {
    let bucket=job.bucket;
    let name=&job.name;
    let path=root.join(name);
    fs::create_dir(&path)?;
    File::create_new(path.join(".sift-stage"))?;
    if job.full {File::create_new(path.join(".full"))?;}
    let output=path.join("result.json");
    let errors=path.join("worker.log");
    let mut cmd=Command::new(std::env::current_exe()?);
    for (key,_) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("SIFT_") {cmd.env_remove(key);}
    }
    let child=cmd.arg("--dir").arg(dir)
        .arg("--ram-mib").arg((crate::memory::worker_mib()/workers() as u32).max(32).to_string())
        .arg("snapshot-worker").arg(bucket.to_string()).arg(&path).arg(allowance.to_string())
        .env("TMPDIR",&path).env("TEMP",&path).env("TMP",&path).env("SQLITE_TMPDIR",&path)
        .stdin(Stdio::null()).stdout(File::create_new(&output)?).stderr(File::create_new(&errors)?)
        .spawn()?;
    let status=supervise(child,Duration::from_secs(timeout),stop)?;
    if !status.success() {
        let log=fs::read_to_string(&errors).unwrap_or_default();
        bail!("Atlas worker failed ({status}): {}",log.chars().rev().take(1200).collect::<String>().chars().rev().collect::<String>());
    }
    ensure!(output.metadata()?.len()<=32<<20,"unexpected snapshot report");
    let mut built:Prepared=serde_json::from_slice(&fs::read(&output)?)?;
    let m=&mut built.manifest;
    m.validate(bucket)?;
    let mut added=0;
    for p in &mut m.parts {
        if p.generation()==name {
            let file=root.join(&p.file);
            p.modified_ns=modified(&file.symlink_metadata()?)?;
            added+=p.bytes;
            sync_dir(file.parent().unwrap())?;
        }
    }
    ensure!(added<=allowance,"worker exceeded assigned disk budget");
    m.measure(root)?;
    fs::remove_file(output)?;
    fs::remove_file(errors)?;
    sync_dir(&path)?;
    sync_dir(root)?;
    ensure!(!stop.load(Relaxed),"shutdown requested");
    Ok(built)
}

fn publish(s:&Store,root:&Path,job:&Job,m:Manifest)->Result<()> {
    let bucket=job.bucket;
    let body=serde_json::to_string(&m)?;
    let token=(0..32).step_by(2).map(|i|u8::from_str_radix(&m.token[i..i+2],16))
        .collect::<std::result::Result<Vec<_>,_>>()?;
    let old:Option<String>=s.db.query_row("SELECT manifest FROM atlas_publications WHERE bucket=?",
        [bucket],|r|r.get(0)).optional()?;
    let old:Manifest=old.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default();
    if !old.token.is_empty() {old.validate(bucket)?;}
    let added=m.parts.iter().filter(|p|p.generation()==job.name).map(|p|p.bytes).sum::<u64>();
    ensure!(added<=s.atlas_available(atlas_feed::published_bytes(&s.db)?)?,
            "insufficient space to publish Atlas files");
    // All publication metadata and exact live totals become visible at once.
    // The dirty queue trigger clears an entry only if its version still matches.
    let tx=s.db.unchecked_transaction()?;
    let changed=tx.execute(
        "INSERT INTO atlas_publications(bucket,token,manifest)
         SELECT ?1,?2,?3 WHERE NOT EXISTS(
           SELECT 1 FROM atlas_invalidations WHERE bucket=?1 AND rev>?4)
         ON CONFLICT(bucket) DO UPDATE SET token=excluded.token,manifest=excluded.manifest",
         params![bucket,token,body,m.invalidated])?;
    ensure!(changed==1,"bucket changed during refresh, retrying on next pass");
    tx.execute("DELETE FROM atlas_touches WHERE id BETWEEN ? AND ?",
        [bucket*WIDTH+1,(bucket*WIDTH).saturating_add(WIDTH)])?;
    tx.execute("UPDATE atlas_totals SET documents=documents+?,tokens=tokens+?,files=files+? WHERE id=1",
        params![m.docs as i64-old.docs as i64,m.tokens as i64-old.tokens as i64,
                m.parts.len() as i64-old.parts.len() as i64])?;
    tx.execute("INSERT INTO atlas_editions VALUES(?,(SELECT published FROM atlas_clock WHERE id=1),?)
        ON CONFLICT(bucket) DO UPDATE SET edition=excluded.edition,deferred=excluded.deferred",
        params![bucket,m.defer()])?;
    tx.commit()?;
    // A generation may contain several blocks. Keep it until its last
    // reference goes away, but retire emptied files from the same directory.
    let mut retire=HashSet::new();
    retire.insert(job.name.as_str());
    for p in &old.parts {
        retire.insert(p.generation());
        if !m.parts.iter().any(|q|q.file==p.file) && m.parts.iter().any(|q|q.generation()==p.generation()) {
            let _=fs::remove_file(root.join(&p.file));
        }
    }
    for name in retire {
        if !m.parts.iter().any(|p|p.generation()==name) {
            if let Err(e)=remove_stage(root,name) {eprintln!("Deferring Atlas cleanup: {e}");}
        }
    }
    Ok(())
}

pub fn refresh(dir:&Path,timeout:u64,stop:&AtomicBool)->Result<Value> {
    pass(dir,timeout,stop,true,false)
}

fn plan(db:&Connection,root:&Path,audit:bool,maintenance:bool)->Result<Vec<(i64,bool)>> {
    if !audit {
        // Piggyback a merge on the next change to a fragmented range.
        // Also let old, quiet ranges make progress under continuous writes.
        let mut jobs=db.prepare("SELECT p.bucket,coalesce(e.deferred,0)
            FROM atlas_pending p LEFT JOIN atlas_editions e USING(bucket) ORDER BY p.bucket")?
            .query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,bool>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if maintenance {
            let quota=if jobs.is_empty() {workers()} else {1};
            let mut statement=db.prepare("SELECT e.bucket FROM atlas_editions e WHERE deferred=1
                AND NOT EXISTS(SELECT 1 FROM atlas_pending p WHERE p.bucket=e.bucket)
                ORDER BY e.edition LIMIT ?")?;
            for row in statement.query_map([quota as i64],|r|r.get::<_,i64>(0))? {
                let b=row?;
                if !jobs.iter().any(|&(k,_)|k==b) {jobs.push((b,true));}
            }
        }
        return Ok(jobs);
    }
    let mut keep=HashSet::new();
    let mut jobs=Vec::new();
    let mut q=db.prepare("SELECT v.bucket,p.manifest,v.token IS p.token
        FROM atlas_versions v LEFT JOIN atlas_publications p USING(bucket) ORDER BY v.bucket")?;
    let mut rows=q.query([])?;
    while let Some(row)=rows.next()? {
        let bucket=row.get::<_,i64>(0)?;
        let mut full=false;
        if let Some(raw)=row.get::<_,Option<String>>(1)? {
            let m:Manifest=serde_json::from_str(&raw)?;
            m.validate(bucket)?;
            for p in &m.parts {keep.insert(p.generation().to_owned());}
            let current=row.get::<_,bool>(2)?;
            full=m.measure(root).is_err() || (!current && m.defer()) ||
                (COMPACT.load(Relaxed) && (m.layers>1 || m.dead()>0));
            if current && !full {continue;}
        }
        jobs.push((bucket,full));
    }
    clean(root,&keep)?;
    Ok(jobs)
}

fn pass(dir:&Path,timeout:u64,stop:&AtomicBool,audit:bool,maintenance:bool)->Result<Value> {
    if !audit {
        let reader=Store::reader(dir)?;
        if !reader.db.prepare("SELECT 1 FROM atlas_pending UNION ALL
                        SELECT 1 FROM atlas_editions WHERE deferred=1 LIMIT 1")?.exists([])? {
            return Ok(json!({"rebuilt_buckets":0}));
        }
    }
    ensure!(dir.join("sift.sqlite3").is_file(),"initialize a Balanced store first");
    let s=Store::open(dir,None)?;
    ensure!(atlas_feed::enabled(&s.db)?,"this store was not initialized with --balanced");
    s.db.busy_timeout(Duration::from_millis(500))?;
    let dir=s.dir.as_path();
    let root=dir.join(ROOT);
    fs::create_dir_all(&root)?;
    ensure!(root.symlink_metadata()?.is_dir(),"expected an Atlas directory");
    let _owner=lock(&root.join("publish.lock"))?;
    sync_dir(&s.dir)?;
    let changed=plan(&s.db,&root,audit,maintenance)?;
    let mut failures=Vec::new();
    let (mut rebuilt,mut compiled,mut compacted,mut parallel)=(0,0usize,0,0);
    let mut cursor=0;
    while cursor<changed.len() {
        ensure!(!stop.load(Relaxed),"shutdown requested");
        // Fresh space is split among in-flight jobs. A single supervisor
        // serializes the small commits; each child has its own wall deadline.
        let headroom=s.atlas_available(atlas_feed::published_bytes(&s.db)?)?;
        let width=(changed.len()-cursor).min(workers()).min((headroom/(64<<20)).max(1) as usize);
        let allowance=headroom/width as u64;
        parallel=parallel.max(width);
        let mut batch=Vec::with_capacity(width);
        for &(bucket,full) in &changed[cursor..cursor+width] {
            let name:String=s.db.query_row("SELECT 'gen-'||lower(hex(randomblob(16)))",[],|r|r.get(0))?;
            batch.push(Job{bucket,name,full});
        }
        let completed=if width==1 {vec![compile(dir,&root,&batch[0],allowance,timeout,stop)]}
        else {thread::scope(|scope| {
            let parent=&root;
            let handles=batch.iter().map(|job|scope.spawn(move||compile(dir,parent,job,allowance,timeout,stop)))
                .collect::<Vec<_>>();
            handles.into_iter().map(|h|h.join().unwrap_or_else(|_|Err(anyhow::anyhow!("compiler supervisor failed"))))
                .collect::<Vec<_>>()
        })};
        for (job,result) in batch.iter().zip(completed) {
            let attempt=result.and_then(|out| {
                ensure!(!stop.load(Relaxed),"shutdown requested");
                publish(&s,&root,job,out.manifest)?;
                compiled+=out.compiled;
                Ok(())
            });
            match attempt {
                Ok(())=>{rebuilt+=1; if job.full {compacted+=1;}},
                Err(e)=>{
                    // A failed job cannot have published its private directory.
                    remove_stage(&root,&job.name)?;
                    failures.push(format!("range {}: {e:#}",job.bucket));
                }
            }
        }
        cursor+=width;
    }
    ensure!(failures.is_empty(),"{} failed ranges. {}",failures.len(),failures[0]);
    let (files,documents,tokens):(i64,i64,i64)=s.db.query_row(
        "SELECT files,documents,tokens FROM atlas_totals WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    Ok(json!({"rebuilt_buckets":rebuilt,"files":files,"documents":documents,
        "tokens":tokens,"compiled_documents":compiled,"compacted_buckets":compacted,
        "parallel_workers":parallel,"bytes":atlas_feed::published_bytes(&s.db)?}))
}

// Forecast the work in a pass from its moving average cost per bucket.
// Start early if waiting the entire interval would consume the available
// budget. Back off failed passes and use spare time for bounded compaction.
pub(crate) fn schedule(dir:&Path,interval:u64,timeout:u64,stop:Arc<AtomicBool>) {
    let mut audit=true;
    let mut seconds=0.25;
    let mut next=Instant::now();
    let mut failed=false;
    while !stop.load(Relaxed) {
        let start=Instant::now();
        if start>=next {
            match pass(dir,timeout,&stop,audit,true) {
                Ok(report)=>{
                    let done=report["rebuilt_buckets"].as_u64().unwrap_or(0);
                    if done>0 {
                        let observed=start.elapsed().as_secs_f64()/done as f64;
                        seconds=if audit {observed} else {0.7*seconds+0.3*observed};
                    }
                    if audit || done>0 {eprintln!("Atlas refresh {report}");}
                    audit=false;
                    failed=false;
                }
                Err(e)=>{
                    if !stop.load(Relaxed) {eprintln!("Atlas refresh deferred: {e:#}");}
                    failed=true;
                    audit=true;
                }
            }
            next=start+Duration::from_secs(interval);
            if failed {next=Instant::now()+Duration::from_secs(interval.min(30));}
        }
        let mut probe=Instant::now();
        while Instant::now()<next && !stop.load(Relaxed) {
            thread::sleep(Duration::from_millis(200));
            if !failed && probe.elapsed()>=Duration::from_secs(2) {
                probe=Instant::now();
                let pending=Store::reader(dir).ok().and_then(|s|s.db.query_row(
                    "SELECT count(*),EXISTS(SELECT 1 FROM atlas_editions WHERE deferred=1) FROM atlas_pending",
                    [],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,bool>(1)?))).ok());
                if let Some((n,deferred))=pending {
                    let seconds_left=next.saturating_duration_since(Instant::now()).as_secs_f64();
                    if (n>0 && (n as f64*seconds*1.25>=seconds_left || n>=32*workers() as i64))
                        || (n==0 && deferred) {
                        next=Instant::now();
                    }
                }
            }
        }
    }
}

// The root holds one reusable route per group of 16 neighboring ID ranges.
// Hash positions in a smaller power-of-two Bloom plane are congruent to
// those in a larger one. Folding then taking a union never loses a posting.
const GROUP:i64=16;
struct Entry {
    path:String,
    deleted:Vec<u8>,
    run:Arc<Run>,
}

#[derive(Default,Clone)]
struct Group {
    ranges:BTreeMap<i64,Arc<Vec<Entry>>>,
    filter:Arc<Vec<u8>>,
    memory:usize, count:usize, docs:u64, tokens:u64,
}

impl Group {
    fn index(&mut self) {
        let n=self.ranges.values().flat_map(|x|x.iter())
            .map(|r|r.run.filter().len()).min().unwrap_or(0).min(1<<18);
        let mut filter=vec![0;n];
        self.memory=n+128;
        self.docs=0;
        self.tokens=0;
        self.count=0;
        for entries in self.ranges.values() {
            for e in entries.iter() {
                self.memory+=e.run.memory_bytes()+e.path.capacity()+e.deleted.capacity()+128;
                self.docs+=e.run.len() as u64;
                self.tokens+=e.run.tokens();
                self.count+=1;
                if n>0 {
                    for (i,&v) in e.run.filter().iter().enumerate() {filter[i&(n-1)]|=v;}
                }
            }
        }
        self.filter=Arc::new(filter);
    }
}

#[derive(Default)]
struct View {
    generation:i64,
    disk:bool,
    check_hits:bool,
    invalidated:i64,
    groups:BTreeMap<i64,Arc<Group>>,
    memory:usize,
    count:usize,
    docs:u64,
    tokens:u64,
}
impl View {
    fn routes(&self,q:&Search)->Result<Vec<Arc<Run>>> {
        let keys=if self.count>8 {atlas16::routing_keys(q)?} else {None};
        let mut selected=Vec::new();
        for group in self.groups.values() {
            if let Some(keys)=&keys {
                if !keys.iter().any(|k|atlas_file::probe(&group.filter,k)) {continue;}
            }
            for entries in group.ranges.values() {
                for e in entries.iter() {
                    if keys.as_ref().is_none_or(|ks|ks.iter().any(|k|e.run.may_contain(k))) {
                        selected.push(e.run.clone());
                    }
                }
            }
        }
        Ok(selected)
    }
}

#[derive(Default)]
pub struct Reader {
    view:Arc<RwLock<Arc<View>>>,
}

impl Reader {
    fn reload(&self,s:&Store)->Result<()> {
        let old=self.view.read().unwrap().clone();
        let limit=crate::memory::atlas_bytes();
        let mut force_disk=false;
        loop {
            let tx=s.db.unchecked_transaction()?;
            let (generation,invalidated,bytes,docs,tokens,count,check_hits):(i64,i64,i64,i64,i64,i64,bool)=tx.query_row(
                "SELECT published, invalidated, bytes, documents, tokens, files, EXISTS(SELECT 1 FROM atlas_touches)
                 FROM atlas_clock,atlas_totals",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)))?;
            if old.generation==generation {return Ok(());}
            let (bytes,docs,tokens,count)=(u64::try_from(bytes)?,u64::try_from(docs)?,
                                          u64::try_from(tokens)?,usize::try_from(count)?);
            let disk=force_disk || docs.saturating_mul(1900)>limit as u64 ||
                bytes.saturating_mul(5)>limit as u64 || (old.disk && old.docs<=docs);
            let reuse=old.disk==disk && old.generation<=generation;
            let since=if reuse {old.generation} else {0};
            let mut next=View{generation,disk,invalidated,docs,tokens,count,check_hits,
                groups:if reuse {old.groups.clone()} else {BTreeMap::new()},memory:0};
            // Indexed last-change sequence. A loader that missed twenty
            // publications of a range opens just the newest one.
            // Stream manifests from a consistent generation. In particular
            // do not retain all JSON ID arrays at cold start on disk.
            let mut statement=tx.prepare(
                "SELECT e.bucket,p.manifest FROM atlas_editions e INDEXED BY atlas_by_edition
                 JOIN atlas_publications p USING(bucket) WHERE e.edition>?")?;
            let mut rows=statement.query([since])?;
            let root=s.dir.join(ROOT);
            let mut changed=BTreeSet::new();
            let mut projected=if reuse {old.memory} else {0};
            let mut overflow=false;
            'load: while let Some(row)=rows.next()? {
                let bucket=row.get::<_,i64>(0)?;
                let m:Manifest=serde_json::from_str(row.get_ref(1)?.as_str()?)?;
                m.validate(bucket)?;
                m.measure(&root)?;
                let k=bucket/GROUP;
                changed.insert(k);
                let group=Arc::make_mut(next.groups.entry(k).or_default());
                let prior=group.ranges.remove(&bucket).unwrap_or_default();
                for e in prior.iter() {projected=projected.saturating_sub(e.run.memory_bytes());}
                let mut entries=Vec::new();
                for p in m.parts {
                    let run=if let Some(e)=prior.iter().find(|e|e.path==p.file) {
                        if e.deleted==p.deleted {e.run.clone()} else {Arc::new(e.run.remask(p.deleted.clone())?)}
                    } else {
                        Arc::new(Run::open(&root.join(&p.file),p.ids,p.deleted.clone(),!disk,&s.db)?)
                    };
                    projected=projected.saturating_add(run.memory_bytes());
                    if projected>limit && !disk {overflow=true;break 'load;}
                    entries.push(Entry {path:p.file,deleted:p.deleted,run});
                }
                if !entries.is_empty() {group.ranges.insert(bucket,Arc::new(entries));}
            }
            drop(rows);
            drop(statement);
            tx.commit()?;
            if overflow {force_disk=true;continue;}
            for k in changed {
                let g=Arc::make_mut(next.groups.get_mut(&k).unwrap());
                g.index();
                if g.count==0 {next.groups.remove(&k);}
            }
            let mut totals=(0u64,0u64,0usize);
            for g in next.groups.values() {
                next.memory+=g.memory;
                totals.0+=g.docs;
                totals.1+=g.tokens;
                totals.2+=g.count;
            }
            ensure!(totals==(docs,tokens,count),"inconsistent Atlas corpus counters");
            if next.memory>limit && !disk {force_disk=true;continue;}
            let previous=std::mem::replace(&mut *self.view.write().unwrap(),Arc::new(next));
            drop(previous);
            return Ok(());
        }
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
                    Ok(())=>{last_error=None;40}
                    Err(e)=>{
                        let msg=format!("{e:#}");
                        if last_error.as_ref()!=Some(&msg) {eprintln!("Atlas reader deferred: {msg}");}
                        last_error=Some(msg);
                        250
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
        if current.count==0 {return Ok(None);}
        // An append can wait for the next snapshot. Withdrawals cannot.
        // Querying after ranking also covers an edit during a long search.
        let selected=current.routes(q)?;
        let result=match atlas16::search_runs(db,&selected,current.docs,current.tokens,q) {
            Ok(page)=>page,
            // A retired file, failed checksum or missing shared record
            // must not take down search. The ordinary reader handles
            // request validation again as well as its own storage errors.
            Err(_)=>return Ok(None),
        };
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
        json!({"publication":current.generation,"segments":current.count,"disk":current.disk,
            "documents":current.docs,"tokens":current.tokens,"routing_groups":current.groups.len(),
            "resident_bytes_estimate":current.memory,"over_limit":current.memory>crate::memory::atlas_bytes(),"limit_bytes":crate::memory::atlas_bytes()})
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
