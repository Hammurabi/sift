//! Compaction of complete, previously uncompressed ranges. The immutable
//! frequency file becomes primary data together with the retained text.
//! New captures enter the normal transactional writer and form exact deltas.
use crate::{atlas_file::{self,Directory,Columns},atlas_source,book,leaf19,
    live::{Manifest,Part,WIDTH},proof19,sieve19::{self,Vocabulary}};
use anyhow::{ensure,Context,Result};
use rusqlite::Connection;
use std::{cell::RefCell,collections::BTreeMap,fs,path::Path,rc::Rc};

pub(crate) fn enabled(db:&Connection)->Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name='atlas_sealed' AND type='table'")?.exists([])?)
}

pub(crate) const WARNING: &str =
    "Experimental compact ranges retain selected terms and body excerpts. Results and evidence can be incomplete.";

pub(crate) fn any(db:&Connection)->Result<bool> {
    Ok(enabled(db)? && db.prepare_cached("SELECT 1 FROM atlas_sealed LIMIT 1")?.exists([])?)
}

pub(crate) fn sealed(db:&Connection,bucket:i64)->Result<bool> {
    Ok(enabled(db)? && db.prepare_cached("SELECT 1 FROM atlas_sealed WHERE bucket=?")?.exists([bucket])?)
}

// Vocabulary selection is bounded to eight adjacent ID ranges. A worker
// only retains the last census. A replacement or growing cohort expires it.
const COHORT:i64=WIDTH*8;
type CacheKey=(String,i64,i64,i64);
thread_local! {
    static VOCAB: RefCell<Option<(CacheKey,Rc<Vocabulary>)>> = const { RefCell::new(None) };
}
fn dictionary(db:&Connection,lo:i64,hi:i64,last:i64,epoch:i64)->Result<Rc<Vocabulary>> {
    let key=(db.path().unwrap_or_default().to_owned(),lo,last,epoch);
    VOCAB.with(|slot| {
        if let Some((old,v))=slot.borrow().as_ref() {
            if old==&key {return Ok(v.clone());}
        }
        let v=Rc::new(Vocabulary::train(db,lo,hi)?);
        slot.replace(Some((key,v.clone())));
        Ok(v)
    })
}

fn write(stage:&Path,ids:Vec<i64>,lens:Vec<u32>,columns:Columns,allowance:u64)->Result<Part> {
    let dir=stage.join("0000");
    fs::create_dir(&dir)?;
    let path=dir.join("atlas.sft");
    atlas_file::write_compact(&path,&lens,&columns)?;
    let bytes=fs::metadata(&path)?.len();
    ensure!(bytes<=allowance,"compact Atlas exceeds available space");
    let name=stage.file_name().unwrap().to_str().context("invalid stage")?;
    Ok(Part{file:format!("{name}/0000/atlas.sft"),ids,bytes,
        tokens:lens.iter().map(|&n|u64::from(n)).sum(),..Part::default()})
}

// First publication can convert only an unsealed range. On a smaller
// cohort the fixed vocabulary and proof overhead are not economical.
pub(crate) fn prepare(db:&Connection,bucket:i64,stage:&Path,allowance:u64)
        ->Result<Option<Manifest>> {
    if !enabled(db)? || sealed(db,bucket)? {return Ok(None);}
    let start=bucket*WIDTH+1;
    let end=start.saturating_add(WIDTH-1);
    let lo=(start-1)/COHORT*COHORT+1;
    let hi=lo.saturating_add(COHORT-1);
    let (bytes,last):(i64,i64)=db.prepare_cached(
        "SELECT coalesce(sum(size),0),coalesce(max(id),0) FROM docs WHERE id BETWEEN ? AND ?")?
        .query_row([lo,hi],|r|Ok((r.get(0)?,r.get(1)?)))?;
    if bytes<8<<20 {return Ok(None);}
    let input:i64=db.prepare_cached(
        "SELECT coalesce(sum(size),0) FROM docs WHERE id BETWEEN ? AND ?")?
        .query_row([start,end],|r|r.get(0))?;
    if input==0 || input>24<<20 {return Ok(None);}
    let (token,invalidated):(String,i64)=db.query_row(
        "SELECT lower(hex(token)),invalidated FROM atlas_versions,atlas_clock WHERE bucket=?",
        [bucket],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let vocabulary=dictionary(db,lo,hi,last,invalidated)?;
    let mut ids=Vec::new();
    let mut docs=Vec::new();
    atlas_source::load_range(db,start,end,None,|id,d|{
        ensure!(d.tier=="full","unexpected previous compact document");
        ids.push(id);docs.push(d);Ok(())
    })?;
    let (lens,columns)=match sieve19::build(&docs,&vocabulary) {
        Err(e) if e.to_string()=="split atlas input"=>return Ok(None),
        x=>x?
    };
    let proofs=proof19::select(&docs,&lens,&columns,&vocabulary,&ids)?;
    leaf19::stage(stage,&ids,&docs,&proofs)?;
    let left=allowance.checked_sub(fs::metadata(stage.join(".leaves"))?.len())
        .context("insufficient stage space for evidence")?;
    let watermark=*ids.last().context("empty compact range")?;
    let part=write(stage,ids,lens,columns,left)?;
    let mut manifest=Manifest{token,invalidated,parts:vec![part],watermark,layers:1,..Manifest::default()};
    manifest.recount();
    Ok(Some(manifest))
}

// A range is published under the same SQLite transaction as the article
// changes. A newer append is safe; an invalidation was checked by publish().
pub(crate) fn install(db:&Connection,bucket:i64,stage:&Path,manifest:&Manifest)->Result<()> {
    let source=stage.join(".leaves");
    if !source.try_exists()? {return Ok(());}
    let ids=leaf19::install(db,stage)?;
    ensure!(manifest.parts.len()==1 && ids==manifest.parts[0].ids,"compact evidence ID mismatch");
    book::retire(db,&ids)?;
    let mut stmt=db.prepare_cached("UPDATE docs SET body=x'ee',tier='passage'
        WHERE id=? AND substr(body,1,1)=x'ed'")?;
    for &id in &ids {
        ensure!(stmt.execute([id])?==1,"capture changed before seal");
    }
    db.execute("INSERT INTO atlas_sealed VALUES(?)",[bucket])?;
    fs::remove_file(source)?;
    Ok(())
}

// Compaction is a change of basis from each local posting coordinate to
// a surviving global ID, then a rank in the union. Original lengths and
// weights pass through verbatim. Reading the excerpts here would silently
// truncate the index at the first merge.
pub(crate) fn merge(stage:&Path,root:&Path,m:&mut Manifest,allowance:u64)->Result<()> {
    let mut active=BTreeMap::new();
    for p in &m.parts {
        let d=Directory::open(&root.join(&p.file))?;
        ensure!(d.lens().len()==p.ids.len(),"unexpected Atlas row count");
        for (i,&id) in p.ids.iter().enumerate() {
            if !p.dead(i) {ensure!(active.insert(id,d.lens()[i]).is_none(),"overlap in merge");}
        }
    }
    if active.is_empty() {m.parts.clear();m.layers=0;return Ok(());}
    let (ids,lens):(Vec<_>,Vec<_>)=active.into_iter().unzip();
    let mut cols=Columns::new();
    for p in &m.parts {
        let index=p.ids.iter().map(|id|ids.binary_search(id).ok()).collect::<Vec<_>>();
        let source=Directory::open(&root.join(&p.file))?;
        for (key,rows) in source.all()? {
            let dst=cols.entry(key).or_default();
            for (i,w) in rows {
                if !p.dead(i as usize) {
                    let mapped=index[i as usize].context("missing live ordinal")?;
                    dst.push((mapped as u32,w));
                }
            }
        }
    }
    cols.retain(|_,r|!r.is_empty());
    for r in cols.values_mut() {r.sort_unstable_by_key(|v|v.0);}
    // Write to a sibling ordinal while source deltas may still live here.
    let staging=stage.join("0000");
    if staging.exists() {
        let spare=stage.join("old-first");
        fs::rename(&staging,&spare)?;
    }
    let part=write(stage,ids,lens,cols,allowance)?;
    for p in &m.parts {
        let source=root.join(&p.file);
        if source.parent().and_then(Path::parent)==Some(stage) && source.parent()!=Some(&staging) {
            fs::remove_file(source)?;
        }
    }
    let spare=stage.join("old-first");
    if spare.exists() {fs::remove_file(spare.join("atlas.sft"))?;fs::remove_dir(spare)?;}
    m.parts=vec![part];
    m.layers=1;
    Ok(())
}
