//! One immutable November 2026 plan per store. The DB keeps the manifest
//! fingerprint plus one completion bit per selected object, never archive data.
use crate::{cci, crawl, ingest, runtime::{Config, Source}, store::{Document, Store}};
use anyhow::{anyhow, ensure, Context, Result};
use reqwest::blocking::Client;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    cmp::Reverse, collections::BinaryHeap, path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex},
    thread, time::{Duration, Instant},
};

const CCI: usize = 0;


#[derive(Default)]
pub(crate) struct Progress {
    pub state: &'static str,
    pub active: usize,
}

pub(crate) fn init(db: &Connection, cfg: &Config) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS seed_plan(
          source INTEGER PRIMARY KEY CHECK(source IN (0,1)),
          cap INTEGER NOT NULL, sample INTEGER NOT NULL,
          total INTEGER NOT NULL DEFAULT 0, completed INTEGER NOT NULL DEFAULT 0,
          accepted INTEGER NOT NULL DEFAULT 0, fingerprint BLOB, bits BLOB,
          CHECK(completed>=0 AND completed<=total));"
    )?;
    if cfg.no_seed { return Ok(()); }
    let tx = db.unchecked_transaction()?;
    if !tx.prepare("SELECT 1 FROM seed_plan")?.exists([])? {
        ensure!(cfg.seed_source!=Source::Cci || cfg.seed_files==0,
                "--seed-files requires --seed-source wet or --seed-source both");
        ensure!(cfg.seed_source!=Source::Wet || cfg.cci_files==0,
                "--cci-files requires --seed-source cci or --seed-source both");
        if cfg.seed_source != Source::Wet {
            tx.execute("INSERT INTO seed_plan(source,cap,sample) VALUES(0,?,?)",
                       params![cfg.cci_files,cfg.cci_urls])?;
        }
        if cfg.seed_source != Source::Cci {
            tx.execute("INSERT INTO seed_plan(source,cap,sample) VALUES(1,?,0)",
                       [cfg.seed_files])?;
        }
    }
    crate::store::commit_auxiliary(tx)?;
    Ok(())
}

pub(crate) fn summary(db: &Connection, p: &Progress, workers: usize) -> Result<Value> {
    let mut summary = json!({"state":p.state,"active":p.active,"workers":workers,
        "completed":0,"total":0,"documents":0,"urls":0});
    let mut stmt = db.prepare("SELECT source,cap,total,completed,accepted,sample FROM seed_plan")?;
    let mut rows = stmt.query([])?;
    let (mut total,mut completed) = (0_i64,0_i64);
    while let Some(r)=rows.next()? {
        let k=r.get::<_,i64>(0)?;
        let count=r.get::<_,i64>(2)?;
        let done=r.get::<_,i64>(3)?;
        total+=count;
        completed+=done;
        summary[if k==0 {"urls"} else {"documents"}] = json!(r.get::<_,i64>(4)?);
        summary[if k==0 {"cci"} else {"wet"}] = json!({
            "limit":r.get::<_,i64>(1)?, "total":count, "completed":done,
            "urls_per_shard":r.get::<_,i64>(5)?
        });
    }
    summary["completed"]=json!(completed);
    summary["total"]=json!(total);
    Ok(summary)
}

fn pending(db: &Connection) -> Result<Vec<(usize,usize)>> {
    let mut s=db.prepare("SELECT source,sample FROM seed_plan WHERE total=0 OR completed<total ORDER BY source")?;
    let jobs=s.query_map([],|r|Ok((r.get::<_,u32>(0)? as usize,r.get::<_,u32>(1)? as usize)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(jobs)
}

// Hash order keeps small samples spread across the archive. Never reuse a
// completed bit for a different path after a manifest change.
fn plan(db: &Connection, source: usize, mut paths: Vec<String>) -> Result<Vec<(usize,String)>> {
    ensure!(!paths.is_empty() && paths.len()<=200_000,"missing or oversized archive manifest");
    paths.sort_by_cached_key(|s| *blake3::hash(s.as_bytes()).as_bytes());
    paths.dedup();
    let (cap,stamp,bits):(usize,Option<Vec<u8>>,Option<Vec<u8>>)=db.query_row(
        "SELECT cap,fingerprint,bits FROM seed_plan WHERE source=?", [source as i64],
        |r|Ok((r.get::<_,u32>(0)? as usize,r.get(1)?,r.get(2)?)))?;
    if cap>0 { paths.truncate(cap); }
    let mut hash=blake3::Hasher::new();
    for s in &paths { hash.update(s.as_bytes()).update(&[0]); }
    let hash=hash.finalize();
    let n=paths.len().div_ceil(8);
    let done=if let Some(before)=stamp {
        ensure!(before.as_slice()==hash.as_bytes(),"archive manifest changed, refusing to mix completion maps");
        let done=bits.context("missing completion map")?;
        ensure!(done.len()==n,"invalid completion map");
        done
    } else {
        let done=vec![0u8;n];
        db.execute("UPDATE seed_plan SET total=?,fingerprint=?,bits=? WHERE source=?",
            params![paths.len() as i64,hash.as_bytes().as_slice(),&done,source as i64])?;
        done
    };
    Ok(paths.into_iter().enumerate().filter(|(i,_)| done[*i/8]&(1<<(*i%8))==0).collect())
}

fn finish(db:&mut Connection,source:usize,i:usize,count:u64)->Result<()> {
    let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (mut bits,total):(Vec<u8>,i64)=tx.query_row(
        "SELECT bits,total FROM seed_plan WHERE source=?",[source as i64],|r|Ok((r.get(0)?,r.get(1)?)))?;
    ensure!(i<total as usize && i/8<bits.len(),"invalid archive checkpoint index");
    let mask=1u8<<(i%8);
    if bits[i/8]&mask==0 {
        bits[i/8]|=mask;
        tx.execute("UPDATE seed_plan SET bits=?,completed=completed+1,accepted=accepted+? WHERE source=?",
            params![&bits,i64::try_from(count)?,source as i64])?;
    }
    if source == CCI {
        ensure!(!tx.prepare_cached("SELECT 1 FROM cci_waiting WHERE shard=?")?.exists([i as i64])?,
                "cannot finish CCI with unplaced URLs");
        tx.execute("DELETE FROM cci_cursor WHERE shard=?", [i as i64])?;
    }
    crate::store::commit_auxiliary(tx)?;
    Ok(())
}

// At most one 64-URL spill per in-flight CCI worker. No archive payloads,
// retries or page bodies live here. The sampler is deterministic per shard.
#[derive(Debug)]
struct FrontierFull;
impl std::fmt::Display for FrontierFull {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.write_str("frontier full")
    }
}
impl std::error::Error for FrontierFull {}

pub(crate) fn waiting(db:&Connection)->Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM cci_waiting LIMIT 1")?.exists([])?)
}

// Called under the same write lock as the retirement that made room.
// Blocked and already queued URLs count as processed but not as admissions.
pub(crate) fn drain(db:&Connection, cap:usize, slots:usize)->Result<usize> {
    if slots==0 || !waiting(db)? { return Ok(0); }
    let limit=slots.min(cap.saturating_sub(crawl::queue_len(db)?)).min(64);
    if limit==0 { return Ok(0); }
    let items=db.prepare_cached("SELECT shard,offset,url FROM cci_waiting ORDER BY shard,offset LIMIT ?")?
        .query_map([limit as i64],|r| Ok((r.get::<_,u32>(0)?,r.get::<_,u32>(1)?,r.get::<_,String>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut added=0;
    for (shard,offset,url) in items {
        let n=crawl::seed_urls(db,&[url],cap)?;
        db.prepare_cached("DELETE FROM cci_waiting WHERE shard=? AND offset=?")?
            .execute(params![shard,offset])?;
        if n!=0 {
            db.prepare_cached("UPDATE cci_cursor SET accepted=accepted+1 WHERE shard=?")?
                .execute([shard])?;
            added+=1;
        }
    }
    Ok(added)
}

fn accept_batch(db:&mut Connection, shard:usize, offset:usize, urls:&[String],
                cap:usize, sample:usize)->Result<()> {
    let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let count=urls.len().min(cap.saturating_sub(crawl::queue_len(&tx)?));
    let added=crawl::seed_urls(&tx,&urls[..count],cap)?;
    let end=offset+urls.len();
    tx.execute("INSERT INTO cci_cursor(shard,consumed,accepted,complete) VALUES(?,?,?,?)
        ON CONFLICT(shard) DO UPDATE SET consumed=excluded.consumed,
        accepted=accepted+excluded.accepted, complete=excluded.complete",
        params![shard as i64,end as i64,added as i64,end==sample || urls.len()<cci::BATCH])?;
    for (pos,url) in urls.iter().enumerate().skip(count) {
        tx.prepare_cached("INSERT INTO cci_waiting(shard,offset,url) VALUES(?,?,?)")?
            .execute(params![shard as i64,(offset+pos) as i64,url])?;
    }
    crate::store::commit_auxiliary(tx)?;
    if count<urls.len() { return Err(FrontierFull.into()); }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Job {
    source:usize, sample:usize, object:Option<(usize,String)>,
}
type Manifest=Option<Vec<String>>;

fn perform(job:&Job, client:&Client, dir:&std::path::Path, max_queue:usize,
           stop:&AtomicBool, direct:bool)->Result<Manifest> {
    let Some((i,path))=&job.object else {
        return Ok(Some(if job.source==CCI {cci::manifest(client)?}
                       else {ingest::wet_manifest(client)?}));
    };
    let mut store=Store::open(dir,None)?;
    let guard=||ensure_running(stop);
    guard()?;
    ensure!(!store.pressured()?,"storage pressure");
    let accepted=if job.source==CCI {
        let (skip,complete):(usize,bool)=store.db.query_row(
            "SELECT consumed,complete FROM cci_cursor WHERE shard=?", [*i as i64],
            |r|Ok((r.get::<_,u32>(0)? as usize,r.get(1)?))).optional()?.unwrap_or_default();
        if !complete {
            let mut pos=0;
            cci::stream(client,path,job.sample,|urls| {
                guard()?;
                let start=pos;
                pos+=urls.len();
                if pos<=skip { return Ok(()); }
                ensure!(start>=skip, "changed CCI sample boundary");
                accept_batch(&mut store.db,*i,start,&urls,max_queue,job.sample)?;
                crate::wear::collect(&store.db);
                Ok(())
            })?;
            ensure!(pos>=skip, "short CCI sample replay");
        }
        store.db.query_row("SELECT accepted FROM cci_cursor WHERE shard=?",[*i as i64],
            |r|r.get::<_,i64>(0)).optional()?.unwrap_or(0).try_into()?
    } else {
        let mut sampled=0;
        let mut staging=Vec::new();
        let mut bytes=0usize;
        let cap=(crate::memory::tape_bytes()/4).clamp(512*1024,2*1024*1024);
        let count=ingest::stream_wet(client,path,|batch:Vec<Document>| {
            guard()?;
            // Give WET-only plans and sparse URL-index samples a small path
            // into the live frontier. Reserve most space for discovery.
            let urls:Vec<_>=batch.iter().take(8_usize.saturating_sub(sampled))
                .map(|d|d.url.clone()).collect();
            sampled+=urls.len();
            if direct {
                for doc in batch {
                    bytes+=doc.url.len()+doc.title.len()+doc.text.len()+doc.description.len();
                    staging.push(doc);
                    if bytes>=cap || staging.len()>=4*crate::memory::batch_docs() {
                        store.admit_direct_batch(std::mem::take(&mut staging))?;
                        bytes=0;
                    }
                }
            } else { store.admit_batch(batch)?; }
            crate::wear::collect(&store.db);
            if !urls.is_empty() {
                let tx=store.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                crawl::seed_urls(&tx,&urls,(max_queue/4).max(1))?;
                crate::store::commit_auxiliary(tx)?;
            }
            Ok(())
        })?;
        if !staging.is_empty() {
            guard()?;
            store.admit_direct_batch(staging)?;
        }
        count
    };
    // Failure, cancellation or partial output leaves this bit unset. A later
    // replay is safe because admission checks URL, capture time and content.
    finish(&mut store.db,job.source,*i,accepted)?;
    crate::wear::collect(&store.db);
    Ok(None)
}

fn ensure_running(stop:&AtomicBool)->Result<()> {
    ensure!(!stop.load(Ordering::Relaxed),"stopping");
    Ok(())
}

pub(crate) fn run(
    dir: PathBuf, workers: usize, max_queue:usize, state:Arc<Mutex<Progress>>,stop:Arc<AtomicBool>,direct:bool,
) -> Result<()> {
    let mut store=Store::open(&dir,None)?;
    let mut jobs=BinaryHeap::new();
    let start=Instant::now();
    for (source,sample) in pending(&store.db)? {
        jobs.push(Reverse((start,0u32,Job{source,sample,object:None})));
    }
    if jobs.is_empty() {
        state.lock().unwrap().state="complete";
        return Ok(());
    }
    let client=ingest::archive_client()?;
    let (tx,rx)=mpsc::channel::<(Job,u32,Result<Manifest>)>();
    let mut active=0usize;
    let mut retrying=0usize;
    let mut release=start;
    let mut paused=false;
    let mut pressure_check=start;
    let mut groups=[0usize,0usize];
    let mut delayed: BinaryHeap<Reverse<(Instant,u32,Job)>>=BinaryHeap::new();
    let mut held=Vec::new();
    while !jobs.is_empty() || !delayed.is_empty() || !held.is_empty() || active!=0 {
        if stop.load(Ordering::Relaxed) { return Ok(()); }
        let clock=Instant::now();
        while delayed.peek().is_some_and(|Reverse((when,_,_))| *when<=clock) {
            let Reverse((_,attempt,job))=delayed.pop().unwrap();
            jobs.push(Reverse((start,attempt,job)));
        }
        if clock>=pressure_check {
            paused=store.pressured().unwrap_or(true);
            if paused && !crate::wear::emergency_active() {
                // This also runs in archive-only mode with both timers off.
                if let Err(e)=store.relieve_pressure(){eprintln!("Archive pressure recovery: {e:#}");}
                paused=store.pressured().unwrap_or(true);
            }
            pressure_check=clock+Duration::from_secs(3);
        }
        crate::wear::collect(&store.db);
        let backoff = paused || crate::wear::paused();
        if !backoff && active<workers && clock>=release {
            if waiting(&store.db)? && crawl::queue_len(&store.db)?<max_queue {
                let tx=store.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                drain(&tx,max_queue,64)?;
                crate::store::commit_auxiliary(tx)?;
            }
            if waiting(&store.db)? {
                // Park only CDXJ transfers. A mixed plan can keep indexing WET.
                while jobs.peek().is_some_and(|Reverse((_,_,j))| j.source==CCI && j.object.is_some()) {
                    held.push(jobs.pop().unwrap());
                }
            } else { jobs.extend(held.drain(..)); }
        }
        if !backoff && active<workers && clock>=release &&
            jobs.peek().is_some_and(|Reverse((when,_,_))|*when<=clock) {
            let Reverse((_,attempt,job))=jobs.pop().unwrap();
            if attempt>0 { retrying-=1; }
            let (out,client,root,halt)=(tx.clone(),client.clone(),dir.clone(),stop.clone());
            let name=format!("sift-seed-{}",active+1);
            thread::Builder::new().name(name).spawn(move || {
                let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                    perform(&job,&client,&root,max_queue,&halt,direct)))
                    .unwrap_or_else(|_|Err(anyhow!("archive worker panic")));
                let _=out.send((job,attempt,result));
            })?;
            active+=1;
            // Only transfer starts are spaced. Decompression, transfer and
            // ingestion of different objects can proceed concurrently.
            release=clock+Duration::from_secs(1);
        }
        {
            let mut p=state.lock().unwrap();
            p.active=active;
            p.state=if backoff {"paused"} else if !held.is_empty() && active==0 {"waiting_for_queue"}
                else if retrying>0 && active==0 {"retrying"} else {"running"};
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((job,attempt,result))=>{
                active-=1;
                let result=result.and_then(|files|{
                    if let Some(paths)=files {
                        let kind=job.source;
                        for (idx,path) in plan(&store.db,kind,paths)? {
                            // Interleave WET and URL shards even when one
                            // manifest loads much earlier than the other.
                            let ticket=start+Duration::from_nanos(groups[kind] as u64);
                            groups[kind]+=1;
                            jobs.push(Reverse((ticket,0,Job{source:kind,sample:job.sample,object:Some((idx,path))})));
                        }
                    }
                    Ok(())
                });
                if let Err(e)=result {
                    if e.is::<FrontierFull>() {
                        held.push(Reverse((start,0,job)));
                        continue;
                    }
                    let delay=30u64<<attempt.min(6);
                    eprintln!("SIFT bootstrap source {} deferred {delay}s: {e:#}",job.source);
                    retrying+=1;
                    delayed.push(Reverse((Instant::now()+Duration::from_secs(delay),attempt.saturating_add(1),job)));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout)=>{}
            Err(e)=>return Err(e.into()),
        }
    }
    let mut p=state.lock().unwrap();
    p.active=0;
    p.state="complete";
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[derive(Parser)]
    struct Options {
        #[command(flatten)]
        cfg: Config,
    }
    fn opts(args:&[&str])->Config { Options::parse_from(args).cfg }

    #[test]
    fn default_collects_urls_only_and_never_implicitly_starts_wet()->Result<()> {
        let db=Connection::open_in_memory()?;
        assert!(init(&db,&opts(&["sift","--seed-files","1"])).is_err());
        init(&db,&opts(&["sift"]))?;
        assert_eq!(pending(&db)?,vec![(0,128)]);
        init(&db,&opts(&["sift","--seed-source","both"]))?;
        assert_eq!(pending(&db)?,vec![(0,128)]);
        Ok(())
    }

    #[test]
    fn restart_keeps_completed_objects_and_plan_across_worker_changes()->Result<()> {
        let root=tempfile::tempdir()?;
        let paths:Vec<_>=(0..13).map(|i|format!("shard-{i}")).collect();
        let cfg=opts(&["sift","--seed-source","wet","--seed-files","11"]);
        {
            let mut db=Store::open(root.path(),None)?;
            init(&db.db,&cfg)?;
            let files=plan(&db.db,1,paths.clone())?;
            assert_eq!(files.len(),11);
            for index in [0,3,8,10,10] {finish(&mut db.db,1,index,5)?;}
        }
        let mut db=Store::open(root.path(),None)?;
        init(&db.db,&opts(&["sift","--seed-workers","7"]))?;
        assert_eq!(pending(&db.db)?,vec![(1,0)]);
        let todo=plan(&db.db,1,paths.into_iter().rev().collect())?;
        assert_eq!(todo.iter().map(|r|r.0).collect::<Vec<_>>(),vec![1,2,4,5,6,7,9]);
        assert!(plan(&db.db,1,vec!["different".into()]).is_err());
        for (i,_) in todo {finish(&mut db.db,1,i,5)?;}
        assert!(pending(&db.db)?.is_empty());
        assert_eq!(summary(&db.db,&Progress::default(),7)?["documents"],55);
        drop(db);
        let state=Arc::new(Mutex::new(Progress::default()));
        run(root.path().to_owned(),7,10,state.clone(),Arc::new(AtomicBool::new(false)),false)?;
        assert_eq!(state.lock().unwrap().state,"complete");
        Ok(())
    }

    #[test]
    fn cci_spill_is_atomic_and_survives_restart()->Result<()> {
        let dir=tempfile::tempdir()?;
        let urls=vec!["https://a.example/".into(),"https://b.example/".into(),"https://c.example/".into()];
        {
            let mut s=Store::open(dir.path(),None)?;
            init(&s.db,&opts(&["sift","--cci-urls","3"]))?;
            plan(&s.db,CCI,vec!["a".to_string()])?;
            assert!(accept_batch(&mut s.db,0,0,&urls,1,3).unwrap_err().is::<FrontierFull>());
            assert!(finish(&mut s.db,CCI,0,1).is_err());
            assert_eq!(crawl::queue_len(&s.db)?,1);
        }
        let mut s=Store::open(dir.path(),None)?;
        for url in &urls[..2] {
            let tx=s.db.transaction()?;
            assert_eq!(tx.execute("DELETE FROM skim_queue WHERE url=?",[url])?,1);
            assert_eq!(drain(&tx,1,64)?,1);
            tx.commit()?;
        }
        assert!(!waiting(&s.db)?);
        assert_eq!(s.db.query_row("SELECT accepted FROM cci_cursor",[],|r|r.get::<_,i64>(0))?,3);
        finish(&mut s.db,CCI,0,3)?;
        assert!(pending(&s.db)?.is_empty());
        Ok(())
    }

    #[test]
    fn disabled_or_incomplete_does_not_consume_another_source()->Result<()> {
        let mut db=Connection::open_in_memory()?;
        crawl::init(&db)?;
        init(&db,&opts(&["sift","--no-seed"]))?;
        assert!(pending(&db)?.is_empty());
        init(&db,&opts(&["sift","--seed-source","both","--cci-urls","12"]))?;
        let paths=vec!["a".to_string(),"b".to_string()];
        plan(&db,0,paths.clone())?;
        plan(&db,1,paths.clone())?;
        finish(&mut db,0,0,5)?;
        finish(&mut db,0,1,4)?;
        assert_eq!(pending(&db)?,vec![(1,0)]);
        assert!(plan(&db,0,paths.clone())?.is_empty());
        assert_eq!(plan(&db,1,paths)?.len(),2);
        assert_eq!(summary(&db,&Progress::default(),2)?["urls"],9);
        Ok(())
    }
}
