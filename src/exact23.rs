//! Optional, ephemeral proof of complete token order. No persistent format
//! change. Only the durable ledger can authorize inclusion in a result.
//! A writer disappearing between commit and delivery leaves a coverage gap.
//! In particular an empty process must never report complete cold coverage.
use super::{Doc, Input, MAGIC, MAX_DOCS, MAX_FILE, read_file, unpack_docs};
use crate::{draft19, draft_words, live, query::Search, store::{self, Document, Store}};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::{json,Value};
use std::collections::{BTreeMap,BTreeSet,HashMap,HashSet};
use std::path::{Path,PathBuf};
use std::sync::{Arc,Mutex,OnceLock,RwLock};

#[path="volatile23.rs"] mod volatile;
#[path="lead23.rs"] mod lead;
#[path="score23.rs"] mod score;
#[path="channel23.rs"] mod channel;

struct Shard {
    ids:Vec<i64>,
    docs:Vec<Doc>,
    lens:Vec<u32>,
    display:Vec<Box<[u8]>>,
    index:volatile::Index,
    bytes:usize,
    _grant:crate::volume::Grant,
}

// A display entry knows only the source and its character offsets. No
// term, query, proof, snippet, or ranked response survives in this pool.
// Weak identity prevents both stale hits and pinning retired postings.
struct Display {
    text:String,
    lead:lead::Lead,
    _owner:std::sync::Weak<Shard>,
}

#[derive(Default)]
struct Displays {
    entries:HashMap<(usize,usize),Arc<Display>>,
    order:std::collections::VecDeque<((usize,usize),usize)>,
    bytes:usize,
}

impl Shard {
    fn display(self:&Arc<Self>,i:usize)->Result<Arc<Display>> {
        static CACHE:OnceLock<Mutex<Displays>>=OnceLock::new();
        let limit=(crate::memory::display_cache()*8).min(crate::memory::atlas_bytes()/32);
        let key=(Arc::as_ptr(self) as usize,i);
        let cache=CACHE.get_or_init(Default::default);
        if limit>0 {
            if let Some(hit)=cache.lock().unwrap().entries.get(&key).cloned() {return Ok(hit);}
        }
        let text=if self.display[i].is_empty(){self.docs[i].display.clone()}
                 else {store::unpack(&self.display[i])?};
        let lead=lead::Lead::new(&text);
        let charge=text.capacity()+lead.bytes()+std::mem::size_of::<Display>()+256;
        let item=Arc::new(Display{text,lead,_owner:Arc::downgrade(self)});
        if charge<=limit {
            let mut cache=cache.lock().unwrap();
            if let Some(hit)=cache.entries.get(&key) {return Ok(hit.clone());}
            while cache.bytes>limit-charge || cache.entries.len()>=8192 {
                let Some((old,n))=cache.order.pop_front() else {break;};
                cache.entries.remove(&old);
                cache.bytes-=n;
            }
            cache.entries.insert(key,item.clone());
            cache.order.push_back((key,charge));
            cache.bytes+=charge;
        }
        Ok(item)
    }
}

#[derive(Default,Clone)]
struct Frame {
    epoch:(i64,i64),
    ranges:Vec<Arc<Shard>>,
    masks:Vec<Vec<u8>>,
    documents:u64,
    tokens:u64,
    missing:usize,
    pending_bytes:usize,
    bytes:usize,
    loaded:bool,
    settling: Option<std::time::Instant>,
}

#[derive(Default)]
struct Book {
    frame:Arc<Frame>,
    files:HashSet<String>,
    pending:BTreeMap<i64, Doc>,
}

fn charge(doc:&Doc)->usize {
    std::mem::size_of::<Doc>()+128+doc.url.capacity()+doc.title.capacity()+doc.lang.capacity()+doc.tier.capacity()
}

struct Live {
    dir:PathBuf,
    limit:usize,
    updates:Mutex<Book>,
    visible:RwLock<Arc<Frame>>,
}

static LIVE:OnceLock<Live>=OnceLock::new();
pub(crate) fn enabled()->bool {LIVE.get().is_some()}
pub(crate) fn connected(dir:&Path)->bool {channel::connected(dir)}
pub(crate) fn send(dir:&Path,ids:&[i64],docs:&[Document])->Result<()> {
    channel::send(dir,ids,docs)
}

pub(crate) fn deliver(dir:&Path,ids:&[i64],docs:&[Document]) {
    if !docs.is_empty() {
        if let Err(e)=send(dir,ids,docs) {
            eprintln!("Snapshot committed. RAM coverage incomplete, replay original source: {e:#}");
        }
    }
}

pub fn start(dir:&Path,mib:u64)->Result<()> {
    let source=Store::reader(dir)?;
    ensure!(draft19::enabled(&source.db)? && draft19::dynamic(&source.db)?
            && source.db.prepare("SELECT 1 FROM atlas_feed_meta WHERE id=1 AND version=4")?.exists([])?,
        "--ram-positions-mib needs an existing shared-budget v4 snapshot store");
    let limit=usize::try_from(mib)?.checked_mul(1<<20).context("invalid RAM allowance")?;
    let cap=crate::volume::reader_limit();
    let limit=if cap==0 {limit} else {limit.min(cap as usize)};
    ensure!(limit>=16<<20,"reserve at least 16 MiB for RAM positions");
    let base=dir.canonicalize()?;
    ensure!(LIVE.set(Live{dir:base.clone(),limit,updates:Mutex::default(),visible:RwLock::default()}).is_ok(),
            "another positional reader is active");
    reload(&source)?;
    channel::listen(&base)
}

fn epoch(db:&Connection)->Result<(i64,i64)> {
    Ok(db.prepare_cached("SELECT published,invalidated FROM atlas_clock WHERE id=1")?
        .query_row([],|r|Ok((r.get(0)?,r.get(1)?)))?)
}

// Only the identity and ranking plane is needed here. Validate the entire
// immutable file against its manifest before decoding its document plane.
fn metadata(db:&Connection,dir:&Path,name:&str,count:usize)->Result<Vec<Doc>> {
    ensure!(Path::new(name).components().all(|c|matches!(c,std::path::Component::Normal(_))),
        "invalid draft path");
    let path=dir.join(live::ROOT).join(name);
    let (size,tag)=draft19::metadata(db,name)?;
    draft19::validate_file(&dir.join(live::ROOT),name,size,None)?;
    let data=read_file(&path,MAX_FILE)?;
    ensure!(data.starts_with(MAGIC) && blake3::hash(&data).to_hex().as_str()==tag,
            "RAM reader refused modified snapshot");
    let mut r=Input(&data[MAGIC.len()..]);
    r.byte()?;
    ensure!(r.num(MAX_DOCS)?==count,"mismatched RAM snapshot ordinals");
    unpack_docs(&r.frame()?,count)
}

impl Live {
    fn current(&self)->Arc<Frame> {self.visible.read().unwrap().clone()}
    fn publish(&self,book:&Book) {*self.visible.write().unwrap()=book.frame.clone();}

    fn reconcile(&self,db:&Connection,book:&mut Book)->Result<()> {
        let guard=if db.is_autocommit(){Some(db.unchecked_transaction()?)}else{None};
        let version=epoch(db)?;
        if book.frame.loaded && version==book.frame.epoch {return Ok(());}
        ensure!(!book.frame.loaded || version.0>=book.frame.epoch.0 && version.1>=book.frame.epoch.1,
            "snapshot changed during positional lookup");
        let files=draft19::files(db)?;
        let names=files.iter().map(|(name,_)|name.clone()).collect::<HashSet<_>>();
        let mut ids=files.iter().flat_map(|(_,m)|m.iter().copied()).collect::<Vec<_>>();
        if !ids.is_sorted(){ids.sort_unstable();}
        ensure!(ids.windows(2).all(|p|p[0]<p[1]),"duplicated live id");
        let dead=db.prepare("SELECT id FROM draft_dead")?.query_map([],|r|r.get::<_,i64>(0))?
            .collect::<rusqlite::Result<BTreeSet<_>>>()?;
        let mut required=vec![true;ids.len()];
        for &id in &dead {
            let i=ids.binary_search(&id).map_err(|_|anyhow::anyhow!("unknown withdrawal"))?;
            required[i]=false;
        }
        ensure!(crate::draft_keys::count(db)? == (ids.len()-dead.len()) as u64,
                "published population differs from the ledger");
        let mut next=Frame{epoch:version,loaded:true,..Frame::default()};
        let mut cursor=0;
        let mut previous=0;
        for shard in &book.frame.ranges {
            let mut mask=Vec::new();
            let mut present=0;
            for (i,&id) in shard.ids.iter().enumerate() {
                if id<previous {cursor=ids.partition_point(|&v|v<id);}
                previous=id;
                while cursor<ids.len() && ids[cursor]<id {cursor+=1;}
                if ids.get(cursor)==Some(&id) && required[cursor] {
                    required[cursor]=false;
                    present+=1;
                    next.tokens+=u64::from(shard.lens[i]);
                } else {
                    if mask.is_empty(){mask.resize(shard.ids.len().div_ceil(8),0);}
                    mask[i/8]|=1<<(i%8);
                }
            }
            if present!=0 {
                next.documents+=present;
                next.bytes+=shard.bytes;
                next.ranges.push(shard.clone());
                next.masks.push(mask);
            }
        }
        let wanted=|id:i64| ids.binary_search(&id).is_ok_and(|j|required[j]);
        next.pending_bytes=book.pending.iter().filter(|(id,_)|wanted(**id)).map(|(_,d)|charge(d)).sum();
        let mut additions=Vec::new();
        for (name,map) in &files {
            if !book.files.contains(name) {
                if !map.iter().any(|id|wanted(*id)) {
                    let (size,tag)=draft19::metadata(db,name)?;
                    draft19::validate_file(&self.dir.join(live::ROOT),name,size,Some(&tag))?;
                    continue;
                }
                let docs=metadata(db,&self.dir,name,map.len())?;
                for (&id,mut d) in map.iter().zip(docs) {
                    if wanted(id) {
                        d.display=String::new();
                        d.quotes=Vec::new();
                        if let Some(old)=book.pending.get(&id) {next.pending_bytes-=charge(old);}
                        next.pending_bytes+=charge(&d);
                        ensure!(next.bytes.saturating_add(next.pending_bytes)<=self.limit,
                            "RAM limit too small for the pending metadata");
                        additions.push((id,d));
                    }
                }
            }
        }
        drop(guard);
        book.pending.retain(|id,_|wanted(*id));
        book.pending.extend(additions);
        next.missing=required.iter().filter(|&&b|b).count();
        ensure!(next.missing==book.pending.len(),"unresolved snapshot identity");
        // The WAL commit precedes local delivery. Briefly allow the last
        // small batch to arrive before reporting an incomplete generation.
        // Cold readers, failures and large imports remain explicitly partial.
        if book.frame.loaded && book.frame.missing==0 && (1..=128).contains(&next.missing) {
            next.settling=Some(std::time::Instant::now());
        }
        book.frame=Arc::new(next);
        book.files=names;
        self.publish(book);
        Ok(())
    }
}

pub(crate) fn reload(s:&Store)->Result<()> {
    let live=LIVE.get().context("missing RAM state")?;
    ensure!(s.dir==live.dir,"wrong store for positional reload");
    let old=live.current();
    if old.loaded && epoch(&s.db)?==old.epoch {return Ok(());}
    let mut book=live.updates.lock().unwrap();
    live.reconcile(&s.db,&mut book)
}

fn receive(dir:&Path,batch:Vec<(i64,Document)>)->Result<()> {
    let live=LIVE.get().context("no RAM receiver")?;
    ensure!(dir.canonicalize()?==live.dir,"RAM store identity mismatch");
    let s=Store::reader(dir)?;
    let mut book=live.updates.lock().unwrap();
    live.reconcile(&s.db,&mut book)?;
    let mut source=Vec::new();
    let mut docs=Vec::new();
    let mut ids=Vec::new();
    let mut display=Vec::new();
    let mut seen=HashSet::new();
    let mut bytes=0;
    for (id,mut raw) in batch {
        let Some(meta)=book.pending.get(&id) else {continue;};
        if !seen.insert(id) {continue;}
        ensure!(meta.url==raw.url && meta.digest==draft_words::digest(&raw.text),
                "source does not reproduce the published URL and normalized body");
        raw.title=meta.title.clone();
        raw.quality=meta.quality;
        let mut d=meta.clone();
        let (tier,text)=super::retained(&raw);
        d.tier=tier.to_owned();
        let packed=if text.len()>320 {store::pack(text)?} else {d.display=text.to_owned();vec![]};
        bytes+=std::mem::size_of::<Doc>()+d.url.capacity()+d.title.capacity()+d.tier.capacity()
            +d.lang.capacity()+d.display.capacity()+packed.len()+32;
        display.push(packed.into_boxed_slice());
        source.push(raw);
        ids.push(id);
        docs.push(d);
    }
    if source.is_empty() {return Ok(());}
    let (index,lens)=volatile::Index::build(&source)?;
    drop(source);
    ensure!(docs.iter().zip(&lens).all(|(d,n)|d.len==*n),"replayed token count differs from published page");
    bytes+=index.bytes()+256;
    let remaining=book.frame.pending_bytes-ids.iter().map(|id|charge(&book.pending[id])).sum::<usize>();
    ensure!(book.frame.bytes.saturating_add(bytes).saturating_add(remaining)<=live.limit,
            "RAM posting budget reached, restart with more RAM and replay");
    ids.shrink_to_fit();
    docs.shrink_to_fit();
    display.shrink_to_fit();
    let mut grant=crate::volume::Grant::default();
    grant.resize(bytes as u64)?;
    let shard=Arc::new(Shard{ids,docs,lens,index,display,bytes,_grant:grant});
    for id in &shard.ids {book.pending.remove(id);}
    let snapshot=Arc::make_mut(&mut book.frame);
    snapshot.documents+=shard.ids.len() as u64;
    snapshot.missing-=shard.ids.len();
    snapshot.tokens+=shard.lens.iter().map(|&v|u64::from(v)).sum::<u64>();
    snapshot.bytes+=bytes;
    snapshot.pending_bytes=remaining;
    snapshot.ranges.push(shard);
    snapshot.masks.push(Vec::new());
    live.publish(&book);
    Ok(())
}

pub(crate) fn search(db:&Connection,q:&Search)->Result<Value> {
    let live=LIVE.get().context("missing positional reader")?;
    ensure!(db.path().is_some_and(|p| Path::new(p)==live.dir.join(store::DB)), "wrong store for positional search");
    for _ in 0..3 {
        let mut snap=live.current();
        while snap.missing!=0 && snap.settling.is_some_and(|t|t.elapsed().as_millis()<100) {
            std::thread::sleep(std::time::Duration::from_millis(1));
            snap=live.current();
        }
        let mut page=score::search(&snap.ranges,&snap.masks,snap.documents,snap.tokens,q)?;
        if epoch(db)?==snap.epoch {
            if snap.missing!=0 || !snap.loaded {
                page["partial"]=json!(true);
                page["phrase_exact"]=json!(false);
                page["unverified_pages"]=json!(snap.missing);
                page["warnings"]=json!(["Incomplete RAM coverage. Supply the original source for remaining pages."]);
            }
            return Ok(page)
        }
        let mut book=live.updates.lock().unwrap();
        live.reconcile(db,&mut book)?;
    }
    anyhow::bail!("snapshot changing during verification, retry")
}

pub(crate) fn status()->Value {
    let Some(live)=LIVE.get() else {return Value::Null;};
    let frame=live.current();
    json!({"publication":frame.epoch.0,"documents":frame.documents,"tokens":frame.tokens,
           "segments":frame.ranges.len(),"ram_positions":true,"disk":false,
           "unverified_pages":frame.missing,"exact_phrases":frame.missing==0 && frame.loaded,
           "resident_bytes_estimate":frame.bytes+frame.pending_bytes,"pending_bytes":frame.pending_bytes,"limit_bytes":live.limit,"over_limit":frame.bytes>live.limit})
}
