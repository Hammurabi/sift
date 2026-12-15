//! Pin one immutable Atlas publication. Loading runs before the live reader
//! swaps its Arc, so queries keep their previous score columns during a build.
//! A writer can invalidate a page before the next snapshot. Re-read only the
//! tombstones on that path and recompute the global document and token counts.
use crate::{atlas16::{self,Segment,exact::Disk}, draft19, live, query::Search, store::Store};
use anyhow::{ensure,Result};
use rusqlite::Connection;
use serde_json::{json,Value};
use std::collections::{BTreeMap,BTreeSet};
use std::path::{Component,Path};
use std::sync::{Arc,RwLock};

// A store has exactly one durable format. Both formats share the same
// manifest pinning and withdrawal epoch, including overlapping generations.
#[derive(Clone)]
enum Range {
    Memory(Arc<Segment>),
    Disk(Arc<Disk>),
}

impl Range {
    fn draft_ids(&self)->&[i64] {
        match self {Self::Memory(s)=>s.draft_ids(),Self::Disk(d)=>d.draft_ids()}
    }
    fn memory_bytes(&self)->usize {
        match self {Self::Memory(s)=>s.memory_bytes(),Self::Disk(d)=>d.memory_bytes()}
    }
    fn mask_draft(&self,dead:&BTreeSet<i64>)->(Vec<u8>,u64,u64) {
        match self {Self::Memory(s)=>s.mask_draft(dead),Self::Disk(d)=>d.mask_draft(dead)}
    }
}

#[derive(Clone,Default)]
struct Visibility {
    masks: Vec<Vec<u8>>,
    documents:u64,
    tokens:u64,
    invalidated:i64,
}

impl Visibility {
    fn read(db:&Connection,segments:&[Range],invalidated:i64,generation:i64)->Result<Self> {
        let mut retired=db.prepare_cached("SELECT id FROM draft_dead ORDER BY id")?
            .query_map([],|r|r.get::<_,i64>(0))?
            .collect::<rusqlite::Result<BTreeSet<_>>>()?;
        // Compaction reclaims tombstones. Readers still holding the prior
        // Arc must not resurrect a removed id between commit and reload.
        let published:i64=db.query_row("SELECT published FROM atlas_clock",[],|r|r.get(0))?;
        if generation!=published {
            let mut ids=draft19::files(db)?.into_iter().flat_map(|(_,ids)|ids).collect::<Vec<_>>();
            if !ids.is_sorted() {ids.sort_unstable();}
            for seg in segments {
                retired.extend(seg.draft_ids().iter().filter(|id|ids.binary_search(id).is_err()).copied());
            }
        }
        let mut current=Self{invalidated,..Self::default()};
        for segment in segments {
            let (mask,docs,tokens)=segment.mask_draft(&retired);
            current.masks.push(mask);
            current.documents+=docs;
            current.tokens+=tokens;
        }
        Ok(current)
    }
}

#[derive(Clone,Default)]
pub(crate) struct View {
    generation:i64,
    names:Vec<String>,
    segments:Vec<Range>,
    exact:bool,
    memory:Vec<Arc<Segment>>,
    disk:Vec<Arc<Disk>>,
    grants:Vec<Arc<crate::volume::Grant>>,
    visible:Arc<RwLock<Arc<Visibility>>>,
    bytes:usize,
}

impl View {
    pub(crate) fn load(s:&Store,previous:&Self)->Result<Self> {
        let db=&s.db;
        let _guard=if db.is_autocommit() {Some(db.unchecked_transaction()?)} else {None};
        let (generation,invalidated):(i64,i64)=db.query_row(
            "SELECT published,invalidated FROM atlas_clock WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let base=s.dir.join(live::ROOT);
        let exact=draft19::exact(db)?;
        let mut next=Self{generation,exact,..Self::default()};
        ensure!(previous.segments.is_empty() || exact==previous.exact,"snapshot format changed");
        let mut prior=previous.names.iter().map(String::as_str)
            .zip(previous.segments.iter().zip(previous.grants.iter())).collect::<BTreeMap<_,_>>();
        let mut files=draft19::files(db)?;
        files.sort_unstable_by_key(|(_,ids)|ids.first().copied());
        // A merge can straddle IDs in an untouched file. Compare actual
        // IDs only for overlapping ranges, with no global ID set in RAM.
        let mut ranges:Vec<usize>=Vec::new();
        for (name,ids) in files {
            ensure!(!ids.is_empty(),"empty published draft");
            ranges.retain(|&i| *next.segments[i].draft_ids().last().unwrap()>=ids[0]);
            for &i in &ranges {
                let prev=next.segments[i].draft_ids();
                let (small,large)=if prev.len()<ids.len() {(prev,ids.as_slice())} else {(ids.as_slice(),prev)};
                ensure!(!small.iter().any(|id|large.binary_search(id).is_ok()),"duplicate published draft ID");
            }
            ranges.push(next.segments.len());
            let path=Path::new(&name);
            ensure!(path.components().all(|c|matches!(c,Component::Normal(_))),
                "invalid published draft path");
            let (segment,grant)=if let Some((existing,grant))=prior.remove(name.as_str()) {
                ensure!(existing.draft_ids()==ids.as_slice(),"immutable Atlas IDs changed");
                (existing.clone(),grant.clone())
            } else {
                let file=base.join(path);
                ensure!(file.symlink_metadata()?.is_file(),"invalid published Atlas file");
                let mut grant=crate::volume::Grant::default();
                if !exact && crate::volume::reader_limit()!=0 {
                    grant.resize(file.metadata()?.len().saturating_mul(2))?;
                }
                let seg=if exact {
                    let tag:String=db.query_row("SELECT tag FROM draft_files WHERE file=?",[&name],|r|r.get(0))?;
                    Range::Disk(Arc::new(Disk::open(&file,ids,Some(&tag))?))
                } else {Range::Memory(Arc::new(Segment::open_draft(&file,ids)?))};
                grant.resize((seg.memory_bytes()+name.capacity()+128) as u64)?;
                (seg,Arc::new(grant))
            };
            next.grants.push(grant);
            next.bytes+=segment.memory_bytes()+name.capacity()+128;
            match &segment {
                Range::Memory(s)=>next.memory.push(s.clone()),
                Range::Disk(d)=>next.disk.push(d.clone()),
            }
            next.segments.push(segment);
            next.names.push(name);
        }
        let visible=Visibility::read(db,&next.segments,invalidated,generation)?;
        next.visible=Arc::new(RwLock::new(Arc::new(visible)));
        Ok(next)
    }

    pub(crate) fn generation(&self)->i64 {self.generation}

    pub(crate) fn search(&self,db:&Connection,q:&Search)->Result<Value> {
        let clock=|| -> Result<i64> {
            Ok(db.prepare_cached("SELECT invalidated FROM atlas_clock WHERE id=1")?
                .query_row([],|r|r.get(0))?)
        };
        let score=|visible:&Visibility| if self.exact {
            atlas16::exact::search(&self.disk,&visible.masks,visible.documents,visible.tokens,q)
        } else {
            atlas16::search_draft(&self.memory,&visible.masks,visible.documents,visible.tokens,q)
        };
        // Keep the steady-state query free of SQLite body reads. A withdrawal
        // concurrent with ranking forces a fresh, transaction-pinned rerank.
        let cached=self.visible.read().unwrap().clone();
        // The visibility epoch increases monotonically, so a single
        // post-ranking comparison covers earlier and concurrent edits.
        let page=score(&cached)?;
        if cached.invalidated==clock()? {return Ok(page);}
        let _guard=if db.is_autocommit() {Some(db.unchecked_transaction()?)} else {None};
        let epoch=clock()?;
        let latest=self.visible.read().unwrap().clone();
        if latest.invalidated==epoch {return score(&latest);}
        let visible=Arc::new(Visibility::read(db,&self.segments,epoch,self.generation)?);
        // Refresh each invalidation once. Readers holding an older SQLite
        // snapshot can score it but must not roll the shared cache back.
        if _guard.is_some() {
            let mut active=self.visible.write().unwrap();
            if active.invalidated<epoch {*active=visible.clone();}
        }
        score(&visible)
    }

    pub(crate) fn status(&self)->Value {
        let limit=crate::memory::atlas_bytes();
        let visible=self.visible.read().unwrap();
        let bytes=self.bytes+visible.masks.iter().map(Vec::capacity).sum::<usize>();
        json!({"publication":self.generation,"documents":visible.documents,
            "tokens":visible.tokens,"segments":self.segments.len(),"disk":self.exact,"exact_phrases":self.exact,
            "grammar_segments":self.disk.iter().filter(|d|d.uses_grammar()).count(),
            "routing_groups":self.segments.len(),"resident_bytes_estimate":bytes,
            "limit_bytes":limit,"over_limit":bytes>limit})
    }
}
