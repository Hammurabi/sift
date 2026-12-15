//! Native incremental Balanced compiler. Only a new physical run is
//! materialized. Previously published bytes are never edited in place.
use crate::{atlas_file,atlas_source,atlas_terms,live::{Manifest,Part,WIDTH,ROOT},store::{Document,Store}};
use anyhow::{ensure,Context,Result};
use rusqlite::{Connection,OptionalExtension};
use serde_json::{json,Value};
use std::collections::BTreeSet;
use std::fs::{self,File};
use std::io::{BufReader,BufWriter,Read,Write};
use std::path::Path;
use std::time::Duration;

fn emit(stage:&Path, ids:&[i64], docs:&[Document], remaining:&mut u64, out:&mut Vec<Part>)->Result<()> {
    if docs.is_empty() {return Ok(());}
    let (lens,columns)=match atlas_terms::build(docs) {
        Err(e) if docs.len()>1 && e.to_string()=="split atlas input"=>{
            let n=docs.len()/2;
            emit(stage,&ids[..n],&docs[..n],remaining,out)?;
            return emit(stage,&ids[n..],&docs[n..],remaining,out);
        }
        other=>other?
    };
    let folder=format!("{:04}",out.len());
    let dir=stage.join(&folder);
    fs::create_dir(&dir)?;
    let path=dir.join("atlas.sft");
    atlas_file::write(&path,&lens,&columns)?;
    let size=fs::metadata(&path)?.len();
    *remaining=remaining.checked_sub(size).context("Atlas files exceed available space")?;
    let name=stage.file_name().unwrap().to_str().context("invalid stage")?;
    out.push(Part {file:format!("{name}/{folder}/atlas.sft"), ids:ids.to_vec(), bytes:size,
        tokens:lens.iter().map(|&n|u64::from(n)).sum(), ..Part::default()});
    Ok(())
}

// The fast case stays in a small page batch. Spill exceptionally large
// captures to the private stage, releasing the WAL read snapshot before
// tokenization or compression. Never allocate 4096 * 2 MiB.
const CHUNK:usize=8<<20;
#[derive(Default)]
struct Capture {
    spool:Option<BufWriter<File>>, pending:Vec<(i64,Document)>, raw:usize,
    spilled:u64, count:usize, maximum:i64,
}
impl Capture {
    fn push(&mut self, stage:&Path, allowance:u64, id:i64, d:Document)->Result<()> {
        self.maximum=self.maximum.max(id);
        self.count+=1;
        self.raw+=d.text.len()+d.title.len()+d.url.len();
        self.pending.push((id,d));
        if self.raw>=CHUNK {
            if self.spool.is_none() {
                self.spool=Some(BufWriter::new(File::create_new(stage.join(".pages"))?));
            }
            let w=self.spool.as_mut().unwrap();
            let data=serde_json::to_vec(&self.pending)?;
            self.spilled+=data.len() as u64+8;
            ensure!(self.spilled<=allowance,"Atlas capture exceeds available space");
            w.write_all(&(data.len() as u64).to_le_bytes())?;
            w.write_all(&data)?;
            self.pending.clear();
            self.raw=0;
        }
        Ok(())
    }

    fn finish(mut self, stage:&Path, allowance:u64, out:&mut Vec<Part>)->Result<()> {
        let mut remaining=allowance.checked_sub(self.spilled).context("insufficient stage space")?;
        let mut send=|batch:Vec<(i64,Document)>| {
            let (ids,docs):(Vec<_>,Vec<_>)=batch.into_iter().unzip();
            emit(stage,&ids,&docs,&mut remaining,out)
        };
        if let Some(mut file)=self.spool.take() {
            file.flush()?;
            drop(file);
            let path=stage.join(".pages");
            let mut reader=BufReader::new(File::open(&path)?);
            while self.spilled>0 {
                let mut n=[0;8]; reader.read_exact(&mut n)?;
                let n=u64::from_le_bytes(n);
                ensure!(n<=96<<20 && n+8<=self.spilled,"invalid capture length");
                let mut data=vec![0;n as usize];
                reader.read_exact(&mut data)?;
                send(serde_json::from_slice(&data)?)?;
                self.spilled-=n+8;
            }
            drop(reader);
            fs::remove_file(path)?;
        }
        send(self.pending)
    }
}

fn capture(db:&Connection,bucket:i64,stage:&Path,allowance:u64,full:bool,sealed:bool)
    ->Result<(Manifest,BTreeSet<i64>,Capture)> {
    let low=bucket*WIDTH+1;
    let high=low.saturating_add(WIDTH-1);
    let (token,invalidated):(String,i64)=db.query_row(
        "SELECT lower(hex(token)),invalidated FROM atlas_versions,atlas_clock WHERE bucket=?",
        [bucket],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let prior:Option<String>=db.query_row("SELECT manifest FROM atlas_publications WHERE bucket=?",
        [bucket],|r|r.get(0)).optional()?;
    ensure!(!sealed || prior.is_some(),"missing primary Atlas manifest, restore backup");
    let mut m:Manifest=if full {Manifest::default()} else {
        prior.as_deref().map(serde_json::from_str).transpose()?.unwrap_or_default()
    };
    if sealed || m.watermark!=0 {m.validate(bucket)?;}
    m.token=token;
    m.invalidated=invalidated;
    let mut changes=BTreeSet::new();
    if m.watermark>=low {
        let mut q=db.prepare("SELECT id FROM atlas_touches WHERE id BETWEEN ? AND ?")?;
        for id in q.query_map([low,m.watermark],|row|row.get::<_,i64>(0))? {changes.insert(id?);}
    }
    let mut batch=Capture::default();
    let mut push=|id,d:Document| {
        ensure!(!sealed || d.tier=="full","cannot regenerate sealed postings from excerpts");
        batch.push(stage,allowance,id,d)
    };
    if !changes.is_empty() {
        atlas_source::load_range(db,low,m.watermark,Some(&changes),&mut push)?;
    }
    if m.watermark<high {
        atlas_source::load_range(db,low.max(m.watermark+1),high,None,push)?;
    }
    m.watermark=m.watermark.max(batch.maximum);
    Ok((m,changes,batch))
}

// Dead ordinals occupy a single bit each. Subtract their lengths exactly
// once so a deletion never requires rebuilding the surviving posting lists.
pub(crate) fn mask(m:&mut Manifest,root:&Path,changes:&BTreeSet<i64>)->Result<()> {
    for p in &mut m.parts {
        let mut remove=Vec::new();
        for id in changes.range(p.ids[0]..=*p.ids.last().unwrap()) {
            if let Ok(i)=p.ids.binary_search(id) {
                if !p.dead(i) {remove.push(i);}
            }
        }
        if remove.is_empty() {continue;}
        let dir=atlas_file::Directory::open(&root.join(&p.file))?;
        ensure!(dir.lens().len()==p.ids.len(),"unexpected Atlas row count");
        p.deleted.resize(p.ids.len().div_ceil(8),0);
        for i in remove {
            p.deleted[i/8]|=1<<(i%8);
            p.tokens=p.tokens.checked_sub(u64::from(dir.lens()[i])).context("invalid masked lengths")?;
        }
    }
    m.parts.retain(|p|p.live()>0);
    Ok(())
}

pub(crate) fn build(dir:&Path,bucket:i64,stage:&Path,allowance:u64)->Result<Value> {
    ensure!((0..i64::MAX/WIDTH).contains(&bucket),"invalid snapshot range");
    let store=Store::reader(dir)?;
    store.db.busy_timeout(Duration::from_millis(250))?;
    let tx=store.db.unchecked_transaction()?;
    let full=stage.join(".full").exists();
    let sealed=crate::seal19::sealed(&tx,bucket)?;
    if !sealed {
        if let Some(manifest)=crate::seal19::prepare(&tx,bucket,stage,allowance)? {
            let count=manifest.docs;
            return Ok(json!({"manifest":manifest,"compiled":count}));
        }
    }
    let (mut m,changes,batch)=capture(&tx,bucket,stage,allowance,full && !sealed,sealed)?;
    if sealed {m.measure(&dir.join(ROOT)).context("invalid primary Atlas generation, restore backup")?;}
    tx.commit()?;
    if !changes.is_empty() {mask(&mut m,&dir.join(ROOT),&changes)?;}
    let compiled=batch.count;
    if compiled>0 {
        m.layers+=1;
        let mut parts=Vec::new();
        batch.finish(stage,allowance,&mut parts)?;
        m.parts.extend(parts);
    }
    if sealed && full {
        // A compact store has no independent full-text replay copy.
        // Fail closed on loss or corruption of its primary publication.
        crate::seal19::merge(stage,&dir.join(ROOT),&mut m,allowance)?;
    }
    m.recount();
    Ok(json!({"manifest":m,"compiled":compiled}))
}
