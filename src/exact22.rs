//! Version 5 rolling store. The term index is complete for the accepted
//! unicode61 stream, independently of the excerpt policy. Pin an open
//! descriptor per immutable range so a retired name can be unlinked while
//! an in-flight query continues using that generation.
use super::{doc_frame_at, frame, put, blob, unpack_docs, Doc, Input, MAX_FILE};
use crate::{query::Search, store};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap,BTreeSet};
use std::fs::File;
use std::path::{Path,PathBuf};
use std::sync::Arc;

#[path="position22.rs"]
mod position;
#[path="terms22.rs"]
mod terms;
#[path="grammar22.rs"]
mod grammar;
#[path="rank22.rs"]
mod rank;

const TAG:&[u8]=b"SIFT-EXACT\x01";
const ROWS:usize=4096;
const MAX_ROWS:usize=4352;
const GROUP:usize=16;
const MAX_CHUNK:usize=8<<20;
type Column=(String,Vec<u8>);
type Span=(u64,usize,[u8;16]);

pub(crate) struct Disk {
    file:File,
    ids:Vec<i64>,
    lens:Vec<u32>,
    signals:Vec<(i64,f64,f64,f64)>,
    index:terms::Index,
    shared:grammar::Decoder,
    grammar:bool,
    groups:Vec<Span>,
    tokens:u64,
}

fn pack(docs:&[Doc], rows:Vec<Column>)->Result<Vec<u8>> {
    ensure!((1..=MAX_ROWS).contains(&docs.len()),"split exact snapshot");
    let lens=docs.iter().map(|d| d.len).collect::<Vec<_>>();
    let alternative=grammar::from_columns(&lens,&rows)?;
    let mut dictionary=terms::encode(rows)?;
    let mut shared=Vec::new();
    if let Some((rules,transformed))=alternative {
        let residuals=terms::encode(transformed)?;
        // Include restart keys, block checksums and the complete grammar.
        if residuals.len()+rules.len()+5 < dictionary.len() {
            shared=rules;
            dictionary=residuals;
        }
    }
    let mut header=Vec::new();
    put(&mut header,docs.len());
    for d in docs {
        put(&mut header,d.len as usize);
        header.extend_from_slice(&d.timestamp.to_le_bytes());
        for v in [d.quality,d.seo,d.pagerank] {
            ensure!((0.0..=1.0).contains(&v),"invalid exact ranking metadata");
            header.extend_from_slice(&v.to_le_bytes());
        }
    }
    blob(&mut header,&shared);
    let mut display=Vec::new();
    for group in docs.chunks(GROUP) {
        let order=(0..group.len()).collect::<Vec<_>>();
        let block=doc_frame_at(group,&order,5,true)?;
        ensure!(block.len()<=MAX_CHUNK,"split oversized exact display");
        put(&mut header,block.len());
        header.extend_from_slice(&blake3::hash(&block).as_bytes()[..16]);
        display.extend_from_slice(&block);
    }
    let mut out=TAG.to_vec();
    out.extend(frame(&header,5)?);
    out.extend(display);
    out.extend(dictionary);
    ensure!(out.len()<=MAX_FILE,"split oversized exact range");
    Ok(out)
}

pub(crate) fn encode(source:&[store::Document],digests:&[[u8;32]],signals:&[(f64,f64)])
    ->Result<Vec<u8>> {
    ensure!(!source.is_empty() && source.len()<=MAX_ROWS && digests.len()==source.len()
        && signals.len()==source.len(),"split invalid exact capture extent");
    let mut docs=Vec::with_capacity(source.len());
    let mut bodies=Vec::with_capacity(source.len());
    for ((d,&digest),&(seo,pagerank)) in source.iter().zip(digests).zip(signals) {
        ensure!(crate::draft_words::digest(&d.text)==digest,"exact capture body identity mismatch");
        let (tier,text)=super::retained(d);
        docs.push(Doc{url:d.url.clone(),title:d.title.clone(),lang:d.lang.clone(),
            tier:tier.to_owned(),timestamp:d.timestamp,quality:d.quality,seo,pagerank,
            digest,display:text.to_owned(),..Doc::default()});
        bodies.push(d.text.as_str());
    }
    let (rows,lens)=position::build_count(&docs,&bodies)?;
    drop(bodies);
    for (doc,n) in docs.iter_mut().zip(lens) {doc.len=n;}
    pack(&docs,rows)
}

// Only the new capture window is materialized. Keep ranges roughly equal
// so normal rolling compaction has no reason to rewrite a clean pair.
pub(crate) fn shards(source:Vec<store::Document>,digests:&[[u8;32]],signals:&[(f64,f64)])
    ->Result<Vec<(usize,Vec<u8>)>> {
    ensure!(!source.is_empty() && source.len()==digests.len() && source.len()==signals.len(),
        "invalid exact publication");
    let width=source.len().div_ceil(source.len().div_ceil(ROWS));
    let mut out=Vec::new();
    let mut at=0;
    while at<source.len() {
        let mut end=at;
        let mut size=0;
        for d in source[at..].iter().take(width) {
            let bytes=d.text.len()+d.title.len()+d.url.len();
            if end>at && size+bytes>48<<20 {break;}
            size+=bytes;
            end+=1;
        }
        loop {
            match encode(&source[at..end],&digests[at..end],&signals[at..end]) {
                Ok(data)=>{out.push((end-at,data));break;}
                Err(e) if end-at>1 && e.to_string().starts_with("split ")=>{end=at+(end-at)/2;}
                Err(e)=>return Err(e),
            }
        }
        at=end;
    }
    Ok(out)
}

impl Disk {
    pub(crate) fn open(path:&Path,ids:Vec<i64>,tag:Option<&str>)->Result<Self> {
        ensure!((1..=MAX_ROWS).contains(&ids.len()) && ids[0]>0 && ids.windows(2).all(|p|p[0]<p[1]),
                "invalid exact document map");
        let file=File::open(path)?;
        let len=usize::try_from(file.metadata()?.len())?;
        ensure!(len>TAG.len() && len<=MAX_FILE,"invalid exact file length");
        // Validate the full immutable file on activation against the
        // committed manifest. Individual reads also check their block tags.
        if let Some(expected)=tag {
            let mut hash=blake3::Hasher::new();
            let size=std::io::copy(&mut &file,&mut hash)?;
            ensure!(size==len as u64 && hash.finalize().to_hex().as_str()==expected,
                "exact snapshot integrity mismatch");
        }
        // Two at-most-five-byte varints introduce the compressed header.
        // Use the same handle for verification and subsequent offset reads.
        let prefix=terms::read(&file,0,TAG.len()+10)?;
        ensure!(prefix.starts_with(TAG),"invalid exact snapshot");
        let mut input=Input(&prefix[TAG.len()..]);
        let size=input.num(MAX_CHUNK)?;
        let stored=input.num(MAX_CHUNK)?;
        let begin=prefix.len()-input.0.len();
        let compressed=terms::read(&file,begin as u64,stored)?;
        let raw=super::doc20::inflate(&compressed,size)?;
        ensure!(raw.len()==size,"invalid exact header");
        let mut cursor=begin+stored;
        ensure!(cursor<=len,"truncated exact header");
        let mut header=Input(&raw);
        ensure!(header.num(MAX_ROWS)?==ids.len(),"wrong exact row count");
        let mut lens=Vec::with_capacity(ids.len());
        let mut signals=Vec::with_capacity(ids.len());
        for _ in &ids {
            let n=header.num(4<<20)? as u32;
            ensure!(n>0,"invalid exact row length");
            lens.push(n);
            signals.push((i64::from_le_bytes(header.take(8)?.try_into()?),
                          header.score()?,header.score()?,header.score()?));
        }
        let tokens=lens.iter().map(|&n|n as u64).sum();
        let data=header.blob(MAX_CHUNK)?;
        let shared=grammar::Decoder::open(data,&lens)?;
        let mut groups=Vec::with_capacity(ids.len().div_ceil(GROUP));
        for _ in 0..ids.len().div_ceil(GROUP) {
            let size=header.num(MAX_CHUNK)?;
            ensure!(size>0,"empty exact display");
            ensure!(size<=len-cursor,"truncated exact display");
            groups.push((cursor as u64,size,header.take(16)?.try_into()?));
            cursor+=size;
        }
        header.done()?;
        let index=terms::Index::open(&file,cursor as u64,len-cursor)?;
        Ok(Self{file,ids,lens,signals,index,shared,grammar:!data.is_empty(),groups,tokens})
    }
    pub(crate) fn draft_ids(&self)->&[i64] {&self.ids}
    pub(crate) fn uses_grammar(&self)->bool {self.grammar}
    pub(crate) fn memory_bytes(&self)->usize {
        std::mem::size_of::<Self>()+8*self.ids.capacity()+4*self.lens.capacity()
            +32*self.signals.capacity()+self.groups.capacity()*std::mem::size_of::<Span>()
            +self.index.bytes()+self.shared.bytes()
    }
    pub(crate) fn mask_draft(&self,dead:&BTreeSet<i64>)->(Vec<u8>,u64,u64) {
        let mut mask=Vec::new();
        let mut count=self.ids.len() as u64;
        let mut tokens=self.tokens;
        for id in dead.range(self.ids[0]..=self.ids[self.ids.len()-1]) {
            if let Ok(i)=self.ids.binary_search(id) {
                if mask.is_empty(){mask.resize(self.ids.len().div_ceil(8),0);}
                mask[i/8]|=1<<(i%8);
                count-=1;
                tokens-=u64::from(self.lens[i]);
            }
        }
        (mask,count,tokens)
    }
    fn lookup(&self,term:&str)->Result<Vec<(u32,Vec<u32>)>> {
        match self.index.get(&self.file,term)? {
            Some(data)=>self.shared.decode(&data,&self.lens),
            None=>Ok(Vec::new()),
        }
    }
    fn frequencies(&self,term:&str,field:Option<u32>)->Result<Vec<(u32,u32)>> {
        match self.index.get(&self.file,term)? {
            Some(data)=>self.shared.frequencies(&data,&self.lens,field),
            None=>Ok(Vec::new()),
        }
    }
    fn frequency(&self,term:&str)->Result<usize> {
        Ok(self.index.length(&self.file,term)?.unwrap_or(0))
    }
    fn block(&self,i:usize)->Result<Vec<Doc>> {
        let &(start,len,tag)=self.groups.get(i).context("unknown exact display")?;
        let bytes=terms::read_verified(&self.file,start,len,&tag)?;
        let mut input=Input(&bytes);
        let raw=input.frame()?;
        input.done()?;
        let docs=unpack_docs(&raw,GROUP.min(self.ids.len()-i*GROUP))?;
        for (j,d) in docs.iter().enumerate() {
            let at=i*GROUP+j;
            ensure!(d.len==self.lens[at] && self.signals[at]==(d.timestamp,d.quality,d.seo,d.pagerank),
                "inconsistent exact signals");
        }
        Ok(docs)
    }
    fn document(&self,doc:u32)->Result<Doc> {
        let i=doc as usize;
        ensure!(i<self.ids.len(),"unknown exact document");
        Ok(self.block(i/GROUP)?.swap_remove(i%GROUP))
    }
}

pub(crate) fn search(disks:&[Arc<Disk>],masks:&[Vec<u8>],docs:u64,tokens:u64,q:&Search)->Result<Value>{
    rank::search(disks,masks,docs,tokens,q)
}

// The caller has already checked each file against the committed manifest.
pub(crate) fn identity(path:&Path,ids:Vec<i64>)->Result<Vec<(i64,String,[u8;32],i64)>> {
    let disk=Disk::open(path,ids,None)?;
    let mut rows=Vec::with_capacity(disk.ids.len());
    for i in 0..disk.groups.len() {
        for d in disk.block(i)? {
            rows.push((disk.ids[rows.len()],d.url,d.digest,d.timestamp));
        }
    }
    Ok(rows)
}

// Keep the full input under the same token and vocabulary bounds as
// an initial capture. Read just the header and sparse directory here.
// The publisher verifies each selected manifest hash before merging.
pub(crate) fn merge_prefix(root:&Path,runs:&[(String,Vec<i64>)])->Result<usize> {
    let (mut tokens,mut words)=(0u64,0usize);
    for (i,(name,ids)) in runs.iter().enumerate() {
        let disk=Disk::open(&root.join(name),ids.clone(),None)?;
        tokens+=disk.tokens;
        words+=disk.index.count();
        if tokens>position::MAX_TOKENS as u64 || words>position::MAX_WORDS {
            return Ok(i.max(1));
        }
    }
    Ok(runs.len())
}

pub(crate) fn merge(parts:&[(PathBuf,Vec<i64>)],dead:&BTreeSet<i64>)->Result<(Vec<i64>,Vec<u8>)> {
    let mut ids=parts.iter().flat_map(|(_,m)|m.iter().copied())
        .filter(|id|!dead.contains(id)).collect::<Vec<_>>();
    if ids.is_empty() {return Ok((ids,Vec::new()));}
    ids.sort_unstable();
    ensure!(ids.len()<=MAX_ROWS && ids.windows(2).all(|p|p[0]<p[1]),"overlapping exact ranges");
    let mut docs=(0..ids.len()).map(|_|Doc::default()).collect::<Vec<_>>();
    let mut columns=BTreeMap::<String,Vec<(u32,Vec<u32>)>>::new();
    for (path,map) in parts {
        let dst=map.iter().map(|id|ids.binary_search(id).ok()).collect::<Vec<_>>();
        if dst.iter().all(Option::is_none) {continue;}
        let disk=Disk::open(path,map.clone(),None)?;
        for i in 0..disk.groups.len() {
            for (j,doc) in disk.block(i)?.into_iter().enumerate() {
                if let Some(at)=dst[i*GROUP+j] {docs[at]=doc;}
            }
        }
        // Never retokenize a displayed prefix during compaction. Translate
        // the complete field coordinates into the new immutable ID space.
        for (term,raw) in disk.index.all(&disk.file)? {
            let positions=disk.shared.decode(&raw,&disk.lens)?;
            let target=columns.entry(term).or_default();
            for (old,p) in positions {
                if let Some(at)=dst[old as usize] {target.push((at as u32,p));}
            }
        }
    }
    let mut encoded=Vec::with_capacity(columns.len());
    for (name,mut rows) in columns {
        if rows.is_empty(){continue;}
        rows.sort_unstable_by_key(|r|r.0);
        encoded.push((name,position::encode(&rows,ids.len())?));
    }
    Ok((ids,pack(&docs,encoded)?))
}
