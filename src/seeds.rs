//! A separate, durable inbox for user-supplied sites. A seed is consumed
//! in the same transaction as its frontier entry. Only the hash survives
//! consumption, even after a later crawler eviction or removal.
use crate::{crawl, store::canonical_url};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::{json, Value};
use std::{fs::File, io::{BufRead,BufReader}, path::PathBuf};
use url::Url;

pub const STARTER: &str = include_str!("../seeds/starter.txt");
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LINES: usize = 100_000;

fn normalize(raw: &str) -> Result<String> {
    let value = if raw.contains("://") { raw.to_owned() } else { format!("https://{raw}") };
    ensure!(!value.chars().any(char::is_whitespace), "escape spaces in the URL");
    let url = canonical_url(&value)?;
    Ok(crawl::checked(Url::parse(&url)?)?.to_string())
}

fn insert(db: &Connection, raw: &str) -> Result<usize> {
    let url = normalize(raw)?;
    let key = blake3::hash(url.as_bytes());
    Ok(db.prepare_cached(
        "INSERT OR IGNORE INTO site_seeds(key,url)
         SELECT ?1,CASE WHEN EXISTS(SELECT 1 FROM blocked WHERE url=?2)
                       OR EXISTS(SELECT 1 FROM skim_queue WHERE url=?2)
                       THEN NULL ELSE ?2 END"
    )?.execute(params![&key.as_bytes()[..16],url])?)
}

fn register(db: &Connection, input: impl BufRead, remaining: &mut usize) -> Result<usize> {
    let mut added = 0;
    let mut bytes = 0;
    for (i,line) in input.take(MAX_BYTES + 1).lines().enumerate() {
        let line = line?;
        bytes += line.len() + 1;
        ensure!(bytes <= MAX_BYTES as usize, "seed list exceeds 8 MiB");
        let raw = line.trim_start_matches('\u{feff}').trim();
        if raw.is_empty() || raw.starts_with('#') {continue;}
        ensure!(*remaining > 0, "too many seeds in one registration");
        *remaining -= 1;
        added += insert(db, raw).with_context(||format!("invalid website on line {}",i+1))?;
    }
    Ok(added)
}

pub(crate) fn drain(db: &Connection, cap: usize, batch: usize) -> Result<usize> {
    let current: i64 = db.query_row("SELECT n_queue FROM live_counts WHERE id=1",[],|r|r.get(0))?;
    let room = cap.saturating_sub(usize::try_from(current)?).min(batch);
    if room == 0 {return Ok(0);}
    // Materialize a small window before changing the partial index we scan.
    let rows = {
        let mut q = db.prepare_cached("SELECT id,url FROM site_seeds
            WHERE url IS NOT NULL ORDER BY id LIMIT ?")?;
        let rows = q.query_map([room as i64],|r|Ok((r.get::<_,i64>(0)?, r.get::<_,String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut queued = 0;
    let mut clear = db.prepare_cached("UPDATE site_seeds SET url=NULL WHERE id=?")?;
    for (id, url) in rows {
        let n = crawl::seed_urls(db, std::slice::from_ref(&url), cap)?;
        // Zero means an intervening block or an existing schedule. Never
        // drop an unclaimed URL if admission rules change in a later build.
        if n == 0 && !db.prepare_cached("SELECT 1 FROM skim_queue WHERE url=?1
            UNION ALL SELECT 1 FROM blocked WHERE url=?1")?.exists([&url])? {continue;}
        clear.execute([id])?;
        queued += n;
    }
    Ok(queued)
}

pub(crate) fn resume(db: &mut Connection, cap: usize) -> Result<usize> {
    if !db.prepare_cached("SELECT 1 FROM live_counts WHERE id=1 AND n_queue<?
        AND EXISTS(SELECT 1 FROM site_seeds WHERE url IS NOT NULL)")?.exists([i64::try_from(cap)?])? {
        return Ok(0);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let n = drain(&tx,cap,256)?;
    crate::store::commit_auxiliary(tx)?;
    Ok(n)
}

pub fn stats(db: &Connection) -> Result<Value> {
    if !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name='site_seeds'")?.exists([])? {
        return Ok(json!({"registered":0,"waiting":0}));
    }
    let (registered, waiting):(i64,i64) = db.query_row(
        "SELECT (SELECT count(*) FROM site_seeds),
                (SELECT count(*) FROM site_seeds WHERE url IS NOT NULL)",
        [],|r|Ok((r.get(0)?,r.get(1)?)))?;
    Ok(json!({"registered":registered,"waiting":waiting}))
}

pub fn install(db:&mut Connection, files:&[PathBuf], starter:bool, starts:&[String],
               cap:usize) -> Result<Value> {
    ensure!(cap>0 && i64::try_from(cap).is_ok(),"invalid --max-queue");
    ensure!(starts.len()<=MAX_LINES && files.len()<=256, "too many seed inputs");
    let mut remaining=MAX_LINES-starts.len();
    let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut added=0;
    for raw in starts { added+=insert(&tx,raw)?; }
    for file in files {
        let f=File::open(file).with_context(||format!("open seed list {}",file.display()))?;
        ensure!(f.metadata()?.is_file() && f.metadata()?.len()<=MAX_BYTES, "expected seed file up to 8 MiB");
        added+=register(&tx,BufReader::new(f),&mut remaining)
            .with_context(||format!("read seed list {}",file.display()))?;
    }
    if starter { added+=register(&tx,STARTER.as_bytes(),&mut remaining)?; }
    let mut queued=0;
    loop {
        let n=drain(&tx,cap,256)?;
        queued+=n;
        if n<256 {break;}
    }
    let mut report=stats(&tx)?;
    report["new"]=json!(added);
    report["queued"]=json!(queued);
    crate::store::commit_auxiliary(tx)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    #[test]
    fn snapshot_reservation_rolls_back_seed_and_frontier_writes() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let root=temp.path().join("store");
        let s=Store::open(&root,Some(16<<20))?;
        crate::atlas_feed::initialize(&s.db,true,true)?;
        drop(s);
        let mut s=Store::publisher(&root)?;
        let urls=vec!["https://example.org/a".to_owned(),"https://example.org/b".to_owned()];
        assert_eq!(install(&mut s.db,&[],false,&urls,1)?["waiting"],1);
        s.db.execute("DELETE FROM skim_queue",[])?;
        // Simulate overlapping old data and a new stage using all headroom.
        s.db.execute("UPDATE atlas_clock SET bytes=12582912",[])?;
        s.db.execute("UPDATE draft_space SET reserved=4194304",[])?;
        assert!(resume(&mut s.db,1).is_err());
        assert_eq!(stats(&s.db)?["waiting"],1);
        assert!(crawl::seed_urls(&s.db,&urls,1).is_err());
        assert!(install(&mut s.db,&[],false,&["https://example.org/c".to_owned()],1).is_err());
        assert_eq!(stats(&s.db)?["registered"],2);
        assert_eq!(crawl::queue_len(&s.db)?,0);
        s.db.execute("UPDATE draft_space SET reserved=0",[])?;
        assert_eq!(resume(&mut s.db,1)?,1);
        assert_eq!(stats(&s.db)?["waiting"],0);
        Ok(())
    }

    #[test]
    fn frontier_survives_without_rewinding() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let path=dir.path().join("urls");
        std::fs::write(&path,"\u{feff}# example\r\none.example\r\nhttps://one.example/#other\ntwo.example\nthree.example\n")?;
        let mut s=Store::open(dir.path(),None)?;
        let first=install(&mut s.db,std::slice::from_ref(&path),false,&[],1)?;
        assert_eq!(first["new"],3);
        assert_eq!(first["waiting"],2);
        s.db.execute("UPDATE skim_queue SET due=4000000000",[])?;
        drop(s);
        let mut s=Store::open(dir.path(),None)?;
        let next=install(&mut s.db,std::slice::from_ref(&path),false,&[],1)?;
        assert_eq!(next["new"],0);
        assert_eq!(s.db.query_row("SELECT due FROM skim_queue",[],|r|r.get::<_,i64>(0))?,4000000000);
        s.db.execute("DELETE FROM skim_queue",[])?;
        assert_eq!(resume(&mut s.db,1)?,1);
        assert_eq!(s.db.query_row("SELECT url FROM skim_queue",[],|r|r.get::<_,String>(0))?,"https://two.example/");
        s.block("https://three.example/")?;
        assert_eq!(stats(&s.db)?["waiting"],0);
        s.db.execute("DELETE FROM skim_queue",[])?;
        assert_eq!(install(&mut s.db,&[path],false,&[],10)?["queued"],0);
        Ok(())
    }
    #[test]
    fn invalid_file_rolls_back_and_starter_is_public() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut s=Store::open(dir.path(),None)?;
        let path=dir.path().join("list");
        std::fs::write(&path,"example.org\nhttp://127.0.0.1/\n")?;
        assert!(install(&mut s.db,&[path],false,&[],10).is_err());
        assert_eq!(stats(&s.db)?["registered"],0);
        let init=install(&mut s.db,&[],true,&[],1000)?;
        assert!(init["queued"].as_u64().unwrap()>50);
        assert_eq!(install(&mut s.db,&[],true,&[],1000)?["new"],0);
        Ok(())
    }
}
