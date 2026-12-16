//! Pin one immutable Atlas publication. Loading runs before the live reader
//! swaps its Arc, so queries keep their previous score columns during a build.
//! A writer can invalidate a page before the next snapshot. Re-read only the
//! tombstones on that path and recompute the global document and token counts.
use crate::{atlas16::{self,Segment,exact::Disk,compact25::Disk as Compressed},
    draft19::{self,Format}, live, query::Search, store::Store};
use anyhow::{ensure,Result};
use rusqlite::Connection;
use serde_json::{json,Value};
use std::collections::{BTreeMap,BTreeSet};
use std::path::{Component,Path};
use std::sync::{Arc,RwLock};

// A store has exactly one durable format. All formats share the same
// manifest pinning and withdrawal epoch, including overlapping generations.
#[derive(Clone)]
enum Range {
    Memory(Arc<Segment>),
    Disk(Arc<Disk>),
    Compressed(Arc<Compressed>),
}

impl Range {
    fn draft_ids(&self)->&[i64] {
        match self {
            Self::Memory(s)=>s.draft_ids(),
            Self::Disk(d)=>d.draft_ids(),
            Self::Compressed(c)=>c.draft_ids(),
        }
    }
    fn memory_bytes(&self)->usize {
        match self {
            Self::Memory(s)=>s.memory_bytes(),
            Self::Disk(d)=>d.memory_bytes(),
            Self::Compressed(c)=>c.memory_bytes(),
        }
    }
    fn mask_draft(&self,dead:&BTreeSet<i64>)->(Vec<u8>,u64,u64) {
        match self {
            Self::Memory(s)=>s.mask_draft(dead),
            Self::Disk(d)=>d.mask_draft(dead),
            Self::Compressed(c)=>c.mask_draft(dead),
        }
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
    format:Format,
    memory:Vec<Arc<Segment>>,
    disk:Vec<Arc<Disk>>,
    compressed:Vec<Arc<Compressed>>,
    grants:Vec<Arc<crate::volume::Grant>>,
    visible:Arc<RwLock<Arc<Visibility>>>,
    bytes:usize,
}

type Loaded=(String,Range,Arc<crate::volume::Grant>);

impl View {
    fn pin(&mut self,(name,segment,grant):Loaded) {
        self.grants.push(grant);
        self.bytes+=segment.memory_bytes()+name.capacity()+128;
        match &segment {
            Range::Memory(s)=>self.memory.push(s.clone()),
            Range::Disk(d)=>self.disk.push(d.clone()),
            Range::Compressed(c)=>self.compressed.push(c.clone()),
        }
        self.segments.push(segment);
        self.names.push(name);
    }

    pub(crate) fn load(s:&Store,previous:&Self)->Result<Self> {
        let db=&s.db;
        let _guard=if db.is_autocommit() {Some(db.unchecked_transaction()?)} else {None};
        let (generation,invalidated):(i64,i64)=db.query_row(
            "SELECT published,invalidated FROM atlas_clock WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let base=s.dir.join(live::ROOT);
        let format=draft19::snapshot_format(db)?;
        let mut next=Self{generation,format,..Self::default()};
        ensure!(previous.segments.is_empty() || format==previous.format,"snapshot format changed");
        let mut prior=previous.names.iter().map(String::as_str)
            .zip(previous.segments.iter().zip(previous.grants.iter())).collect::<BTreeMap<_,_>>();
        let mut files=draft19::files(db)?;
        files.sort_unstable_by_key(|(_,ids)|ids.first().copied());
        // A merge can straddle IDs in an untouched file. Compare actual
        // IDs only for overlapping ranges, with no global ID set in RAM.
        let mut ranges:Vec<usize>=Vec::new();
        for (idx,(name,ids)) in files.iter().enumerate() {
            ensure!(!ids.is_empty(),"empty published draft");
            ranges.retain(|&i| *files[i].1.last().unwrap()>=ids[0]);
            for &i in &ranges {
                let prev=files[i].1.as_slice();
                let (small,large)=if prev.len()<ids.len() {(prev,ids.as_slice())} else {(ids.as_slice(),prev)};
                ensure!(!small.iter().any(|id|large.binary_search(id).is_ok()),"duplicate published draft ID");
            }
            ranges.push(idx);
            let path=Path::new(name);
            ensure!(path.components().all(|c|matches!(c,Component::Normal(_))),
                "invalid published draft path");
        }
        // Match names and fetch manifest checksums on the SQLite owner.
        // The loaders below never share a connection or consult live state.
        let mut prepare=|name:String,ids:Vec<i64>|->Result<_> {
            let old=prior.remove(name.as_str()).map(|(range,grant)|((*range).clone(),Arc::clone(grant)));
            let tag=if old.is_none() && format.is_exact() {
                db.query_row("SELECT tag FROM draft_files WHERE file=?",[&name],|r|r.get::<_,String>(0))?
            } else {String::new()};
            let file=base.join(&name);
            Ok(move ||->Result<Loaded> {
                let (segment,grant)=if let Some((existing,grant))=old {
                    ensure!(existing.draft_ids()==ids.as_slice(),"immutable Atlas IDs changed");
                    (existing,grant)
                } else {
                    ensure!(file.symlink_metadata()?.is_file(),"invalid published Atlas file");
                    let mut grant=crate::volume::Grant::default();
                    // Both resident readers reserve before opening a range, then
                    // charge the actual resident layout while it remains pinned.
                    if format!=Format::Positional && crate::volume::reader_limit()!=0 {
                        grant.resize(file.metadata()?.len().saturating_mul(2))?;
                    }
                    let seg=if format.is_exact() {
                        if format==Format::Compressed {
                            Range::Compressed(Arc::new(Compressed::open(&file,ids,&tag,&mut grant)?))
                        } else {
                            Range::Disk(Arc::new(Disk::open(&file,ids,Some(&tag))?))
                        }
                    } else {Range::Memory(Arc::new(Segment::open_draft(&file,ids)?))};
                    grant.resize((seg.memory_bytes()+name.capacity()+128) as u64)?;
                    (seg,Arc::new(grant))
                };
                Ok((name,segment,grant))
            })
        };
        // At most two simultaneous builds on a cold start. Keep constrained
        // readers and refreshes serial so a live generation stays serviceable.
        let parallel=format==Format::Compressed && previous.segments.is_empty()
            && crate::volume::reader_limit()==0 && crate::memory::atlas_bytes()>=(512<<20)
            && std::thread::available_parallelism().is_ok_and(|n|n.get()>=2);
        let mut files=files.into_iter();
        while let Some((name,ids))=files.next() {
            let first=prepare(name,ids)?;
            if parallel {
                if let Some((name,ids))=files.next() {
                    let second=prepare(name,ids)?;
                    let (a,b)=std::thread::scope(|scope|->Result<(Loaded,Loaded)> {
                        let worker=std::thread::Builder::new().spawn_scoped(scope,first)?;
                        let b=second();
                        let a=worker.join().map_err(|_|anyhow::anyhow!("snapshot decoder failed"))??;
                        Ok((a,b?))
                    })?;
                    next.pin(a);
                    next.pin(b);
                    continue;
                }
            }
            next.pin(first()?);
        }
        let visible=Visibility::read(db,&next.segments,invalidated,generation)?;
        next.visible=Arc::new(RwLock::new(Arc::new(visible)));
        // Cold construction has finished. Return free heap pages left by
        // the large temporary decoding arenas before serving queries.
        // Keep this process-wide operation off the live refresh path.
        #[cfg(all(target_os="linux",target_env="gnu"))]
        if format==Format::Compressed && previous.segments.is_empty() && !next.segments.is_empty() {
            // SAFETY: glibc accepts zero pad and takes its own arena locks.
            unsafe { libc::malloc_trim(0); }
        }
        Ok(next)
    }

    pub(crate) fn generation(&self)->i64 {self.generation}

    pub(crate) fn search(&self,db:&Connection,q:&Search)->Result<Value> {
        self.with_visibility(db,|visible| match self.format {
            Format::Projected=>atlas16::search_draft(&self.memory,&visible.masks,visible.documents,visible.tokens,q),
            Format::Positional=>atlas16::exact::search(&self.disk,&visible.masks,visible.documents,visible.tokens,q),
            Format::Compressed=>atlas16::compact25::search(&self.compressed,&visible.masks,visible.documents,visible.tokens,q),
        })
    }

    pub(crate) fn compressed_http(&self,db:&Connection,q:&Search)->Result<Option<String>> {
        if self.format!=Format::Compressed {return Ok(None);}
        self.with_visibility(db,|visible| atlas16::compact25::search_http(
            &self.compressed,&visible.masks,visible.documents,visible.tokens,q
        )).map(Some)
    }

    fn with_visibility<T>(&self,db:&Connection,score:impl Fn(&Visibility)->Result<T>)->Result<T> {
        let clock=|| -> Result<i64> {
            Ok(db.prepare_cached("SELECT invalidated FROM atlas_clock WHERE id=1")?
                .query_row([],|r|r.get(0))?)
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
            "tokens":visible.tokens,"segments":self.segments.len(),"disk":self.format.is_exact(),
            "snapshot_version":self.format as i64,"exact_phrases":self.format.is_exact(),
            "compressed_positions":self.format==Format::Compressed,
            "positional_bytes":self.compressed.iter().map(|s|s.positional_bytes()).sum::<usize>(),
            "excerpt_bytes":self.compressed.iter().map(|s|s.excerpt_bytes()).sum::<usize>(),
            "resident_positions":self.format==Format::Compressed,
            "grammar_segments":self.disk.iter().filter(|d|d.uses_grammar()).count(),
            "routing_groups":self.segments.len(),"resident_bytes_estimate":bytes,
            "limit_bytes":limit,"over_limit":bytes>limit})
    }
}
