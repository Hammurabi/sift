//! Exact v6 rolling ranges. Logical positions are token ordinals in three
//! independent streams. The normalized tail is stored once. The visible
//! original bytes supply the first ordinals only if their tokenizer output
//! is byte-for-byte identical to a prefix of the uncut body. No predecessor,
//! crawl input, query log or auxiliary position file is needed to open a range.
use super::{Doc,Input,blob,put,frame,read_file,MAX_FILE};
use crate::{draft_words,query::Search,store,tokenize};
use anyhow::{ensure,Context,Result};
use serde_json::Value;
use std::collections::{BTreeSet,HashMap,HashSet};
use std::io::Read;
use std::path::{Path,PathBuf};
use std::sync::{Arc,Mutex,OnceLock};

#[path="lexicon26.rs"] mod lexicon;
#[path="literals26.rs"] mod literals;
#[path="volatile25.rs"] mod volatile;
#[path="lead25.rs"] mod lead;
#[path="score25.rs"] mod score;

const TAG:&[u8;8]=b"SIFT-X6\0";
const HEADER:usize=24;
const ROWS:usize=4096;
const MAX_ROWS:usize=4352;
const MAX_BYTES:usize=96<<20;
const MAX_TOKENS:usize=1<<24;
const MAX_WORDS:usize=2_000_000;
const FULL:u8=1;
const PASSAGE:u8=2;
const WHOLE_TAPE:u8=4;
const TITLE_PREFIX:u8=8;

pub(crate) type Disk=Shard;
pub(crate) struct Shard {
    ids:Vec<i64>,
    docs:Vec<Doc>,
    lens:Vec<u32>,
    display:literals::Literals,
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
        let text=self.display.text(i, &self.docs[i].title)?;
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

#[derive(Default,Debug,PartialEq)]
struct Page {
    doc:Doc,
    tail:Vec<u8>,
    whole:bool,
}

#[derive(Clone,Copy)]
struct Extent { n:usize, words:usize, tokens:usize, size:usize }

impl Extent {
    // Account for the expanded range before decoding even a highly repetitive
    // block. Includes overlapping raw/decoded buffers, positional chains and
    // output, hash growth, spellings, per-row state and temporary postings.
    // The reader swaps this estimate for the pinned byte count after opening.
    // Like --reader-limit itself, this is an admission estimate, not an RSS cap.
    fn build_estimate(self,wire:u64)->u64 {
        (2*wire).max((128<<10)+4*self.size as u64+32*self.tokens as u64+
            176*self.words as u64+1024*self.n as u64)
    }

    fn parse(src:&[u8],n:usize)->Result<Self> {
        ensure!(src.len()>=HEADER && src.starts_with(TAG),"invalid compressed snapshot signature");
        let int=|i:usize|u32::from_le_bytes(src[i..i+4].try_into().unwrap()) as usize;
        let s=Self{n:int(8),words:int(12),tokens:int(16),size:int(20)};
        ensure!(n==s.n && (1..=MAX_ROWS).contains(&n) && (n..=MAX_TOKENS).contains(&s.tokens)
            && (1..=MAX_WORDS.min(s.tokens)).contains(&s.words) && s.size<=MAX_BYTES,
            "invalid compressed range dimensions");
        Ok(s)
    }
}

fn identity_map(ids:&[i64])->Result<()> {
    ensure!((1..=MAX_ROWS).contains(&ids.len()) && ids[0]>0
        && ids.windows(2).all(|p|p[0]<p[1]), "invalid compressed document map");
    Ok(())
}

// There is a single alphabet per range at activation. Compute its exact
// size during capture to guarantee the published run fits the decoder.
fn capture(d:&store::Document,digest:[u8;32],signals:(f64,f64),
           words:&mut lexicon::Lexicon<()>)->Result<Page> {
    ensure!(draft_words::digest(&d.text)==digest,"compressed source identity mismatch");
    let (tier,display)=super::retained(d);
    let mut len=0usize;
    let complete=display.len()==d.text.len();
    let mut tail=Vec::with_capacity(if complete {0} else {d.text.len()});
    let mut invalid=false;
    tokenize::visit_words(&d.text,|w| {
        len+=1;
        words.intern(w.as_bytes());
        if !complete {
            invalid |= w.is_empty() || w.len()>32771 || w.as_bytes().contains(&b' ') || w.as_bytes().contains(&0);
            if !tail.is_empty() {tail.push(b' ');}
            tail.extend_from_slice(w.as_bytes());
        }
    })?;
    ensure!(!invalid,"invalid normalized word");
    // Compare the clipped prefix token by token with real word boundaries.
    // If the clip splits a token we retain the whole body, just as in v6.
    let mut whole=false;
    if !complete && !display.is_empty() {
        let mut start=0;
        tokenize::visit_words(display,|w| {
            if whole {return;}
            let end=start+w.len();
            if tail.get(start..end)!=Some(w.as_bytes()) || (end<tail.len() && tail[end]!=b' ') {
                whole=true;
            } else {start=(end+1).min(tail.len());}
        })?;
        if !whole && start!=0 {tail.drain(..start);}
    }
    ensure!(tail.len()<=8<<20,"oversized normalized page");
    for field in [&d.title,&d.url] {
        tokenize::visit_words(field,|w| {words.intern(w.as_bytes());len+=1;})?;
    }
    ensure!(len>0 && len<=4<<20,"invalid compressed page length");
    ensure!(words.len()<=MAX_WORDS,"split large compressed vocabulary");
    let (seo,pagerank)=signals;
    let doc=Doc{url:d.url.clone(),title:d.title.clone(),lang:d.lang.clone(),
        tier:tier.to_owned(),timestamp:d.timestamp,quality:d.quality,seo,pagerank,
        len:len as u32,digest,display:display.to_owned(),..Default::default()};
    Ok(Page{doc,tail,whole})
}

pub(crate) fn encode(source:&[store::Document],digests:&[[u8;32]],signals:&[(f64,f64)])
    ->Result<Vec<u8>> {
    let (rows,count)=prepare_pages(source,digests,signals)?;
    pack(&rows,count)
}

fn prepare_pages(source:&[store::Document],digests:&[[u8;32]],signals:&[(f64,f64)])
    ->Result<(Vec<Page>,usize)> {
    ensure!((1..=MAX_ROWS).contains(&source.len()) && digests.len()==source.len()
        && signals.len()==source.len(),"split invalid compressed extent");
    let mut rows=Vec::with_capacity(source.len());
    let mut words=lexicon::Lexicon::new(source.len()*60);
    let (mut bytes,mut tokens)=(0,0);
    for ((d,&digest),&scores) in source.iter().zip(digests).zip(signals) {
        let page=capture(d,digest,scores,&mut words)?;
        bytes+=page.tail.len()+page.doc.display.len()+d.title.len()+d.url.len()+d.lang.len()+128;
        tokens+=page.doc.len as usize;
        ensure!(bytes<=MAX_BYTES && tokens<=MAX_TOKENS,"split large compressed range");
        rows.push(page);
    }
    Ok((rows,words.len()))
}

fn pack(pages:&[Page],vocabulary:usize)->Result<Vec<u8>> {
    pack_range(pages,vocabulary,&mut [])
}

fn pack_range(pages:&[Page],vocabulary:usize,originals:&mut [store::Document])->Result<Vec<u8>> {
    let n=pages.len();
    let tokens=pages.iter().map(|p|p.doc.len as usize).sum::<usize>();
    ensure!((1..=MAX_ROWS).contains(&n) && tokens<=MAX_TOKENS
        && (1..=MAX_WORDS).contains(&vocabulary),"split large compressed snapshot");
    // Group related content before compressing. The stored ordinal restores
    // the exact ranking tie-break and manifest order after decoding.
    let mut order=(0..n).collect::<Vec<_>>();
    order.sort_by_cached_key(|&i|{
        let d=&pages[i].doc;
        (d.lang.as_str(),d.url.split('/').nth(2).unwrap_or(""),d.display.as_str(),d.url.as_str(),i)
    });
    let mut metadata=Vec::new();
    let mut literals=Vec::new();
    let body_bytes=pages.iter().map(|p|p.doc.display.len()+p.tail.len()
        +usize::from(!p.tail.is_empty())+1).sum::<usize>();
    ensure!(body_bytes<=MAX_BYTES,"split large compressed tape");
    let mut body=Vec::with_capacity(body_bytes);
    let mut hashes=Vec::new();
    for &i in &order {
        let p=&pages[i];
        let d=&p.doc;
        ensure!([d.quality,d.seo,d.pagerank].iter().all(|v|(0.0..=1.0).contains(v)),
            "invalid compressed score");
        let mut tag=match d.tier.as_str() {
            "full"=>FULL, "passage"=>PASSAGE, "compact"=>0,
            _=>anyhow::bail!("invalid compressed tier")
        };
        if p.whole {tag|=WHOLE_TAPE;}
        if d.display.starts_with(&d.title) {tag|=TITLE_PREFIX;}
        put(&mut metadata,i);
        put(&mut metadata,d.len as usize);
        metadata.push(tag);
        put(&mut metadata,d.display.len());
        put(&mut metadata,p.tail.len());
        put(&mut metadata,d.title.len());
        blob(&mut literals,d.lang.as_bytes());
        blob(&mut literals,d.url.as_bytes());
        if tag&TITLE_PREFIX==0 {literals.extend_from_slice(d.title.as_bytes());}
        if tag&FULL==0 {hashes.extend_from_slice(&d.digest);}
        body.extend_from_slice(d.display.as_bytes());
        if !p.tail.is_empty() {body.push(b' ');body.extend_from_slice(&p.tail);}
        body.push(b'\n');
    }
    // Transpose numeric metadata to put repeated significant bytes together.
    for field in 0..4 {
        for shift in (0..64).step_by(8) {
            for &i in &order {
                let d=&pages[i].doc;
                let bits=match field {0=>d.timestamp as u64,1=>d.quality.to_bits(),
                    2=>d.seo.to_bits(),_=>d.pagerank.to_bits()};
                metadata.push((bits>>shift) as u8);
            }
        }
    }
    blob(&mut metadata,&literals);
    metadata.extend_from_slice(&hashes);
    let size=metadata.len()+body.len();
    ensure!(size<=MAX_BYTES,"split large compressed tape");
    // All range splitting decisions are complete. The retained Pages
    // still verify every byte after packing, so the owned input window
    // can release its original text before allocating Zstd workspaces.
    drop((literals,hashes,order));
    for raw in originals {
        raw.text=String::new();
        raw.links=Vec::new();
        raw.description=String::new();
    }
    let mut out=TAG.to_vec();
    for size in [n,vocabulary.min(tokens),tokens,size] {out.extend_from_slice(&(size as u32).to_le_bytes());}
    // Numeric planes and URL prefixes benefit from a deeper parse. Keep
    // the shorter encoding of the same bytes, including the frame length.
    // Small edits and the much larger body stay on the original path.
    let mut meta=frame(&metadata,if n<256 {5} else {12})?;
    if n>=256 {
        let alternative=frame(&metadata,18)?;
        if alternative.len()<meta.len() {meta=alternative;}
    }
    drop(metadata);
    out.extend(meta);
    out.extend(frame(&body,if n<256 {5} else {16})?);
    out.extend_from_slice(blake3::hash(&out).as_bytes());
    // Two frames of at most 96 MiB raw in total fit the 512 MiB file
    // bound. Any unexpected codec failure after release aborts the batch.
    ensure!(out.len()<=MAX_FILE,"oversized compressed range");
    drop(body);
    // Verify the decoded representation, including every normalized suffix
    // byte, before any data or manifest is eligible for publication.
    ensure!(decode(&out,n)?==pages,"compressed round trip mismatch");
    Ok(out)
}

fn payload(input:&mut Input<'_>,limit:usize)->Result<Vec<u8>> {
    let len=input.num(limit)?;
    let encoded=input.blob(MAX_FILE)?;
    let data=zstd::bulk::decompress(encoded,len)?;
    ensure!(data.len()==len,"compressed frame extent mismatch");
    Ok(data)
}

fn decode(file:&[u8],n:usize)->Result<Vec<Page>> {
    let extent=Extent::parse(file,n)?;
    ensure!(file.len()>=HEADER+32,"truncated compressed range");
    let (data,tag)=file.split_at(file.len()-32);
    ensure!(tag==blake3::hash(data).as_bytes(),"corrupt compressed snapshot");
    let mut input=Input(&data[HEADER..]);
    let raw=payload(&mut input,extent.size)?;
    let text=payload(&mut input,extent.size-raw.len())?;
    input.done()?;
    ensure!(raw.len()+text.len()==extent.size,"wrong decoded payload length");
    let mut metadata=Input(&raw);
    let mut body=Input(&text);
    let mut pages=(0..n).map(|_|Page::default()).collect::<Vec<_>>();
    let mut order=Vec::with_capacity(n);
    let mut total=0usize;
    for _ in 0..n {
        let i=metadata.num(n-1)?;
        let d=&mut pages[i].doc;
        let len=metadata.num(4<<20)?;
        ensure!(d.len==0 && len>0,"duplicate or empty compact ordinal");
        total+=len;
        d.len=len as u32;
        let tag=metadata.byte()?;
        ensure!(tag<16 && tag&3!=3,"invalid compressed flags");
        let visible=metadata.num(16384)?;
        let hidden=metadata.num(8<<20)?;
        let title=metadata.num(2<<20)?;
        d.tier=match tag&3 {FULL=>"full",PASSAGE=>"passage",_=>"compact"}.to_owned();
        ensure!((tag&FULL==0 || (hidden==0 && tag&WHOLE_TAPE==0))
            && (tag&3!=0 || visible==0),"inconsistent compressed tier");
        d.display=std::str::from_utf8(body.take(visible)?)?.to_owned();
        if tag&FULL!=0 {d.digest=draft_words::digest(&d.display);}
        if hidden>0 {
            ensure!(body.byte()?==b' ',"missing token boundary");
            let tail=body.take(hidden)?;
            std::str::from_utf8(tail)?;
            ensure!(tail[0]!=b' ' && tail[hidden-1]!=b' ' && !tail.contains(&0)
                && !tail.windows(2).any(|p|p==b"  "),"invalid suffix separators");
            pages[i].tail=tail.to_vec();
        }
        ensure!(body.byte()?==b'\n',"invalid compressed row boundary");
        pages[i].whole=tag&WHOLE_TAPE!=0;
        order.push((i,tag,title));
    }
    body.done()?;
    ensure!(total==extent.tokens,"wrong compressed token total");
    let planes=metadata.take(32*n)?;
    let mut literals=Input(metadata.blob(MAX_BYTES)?);
    for (at,&(i,tag,title)) in order.iter().enumerate() {
        let d=&mut pages[i].doc;
        let bits=|f:usize|u64::from_le_bytes(std::array::from_fn(|b|planes[(f*8+b)*n+at]));
        d.timestamp=bits(0) as i64;
        d.quality=f64::from_bits(bits(1));
        d.seo=f64::from_bits(bits(2));
        d.pagerank=f64::from_bits(bits(3));
        ensure!([d.quality,d.seo,d.pagerank].iter().all(|v|(0.0..=1.0).contains(v)),
                "invalid restored scores");
        d.lang=literals.string(2<<20)?;
        d.url=literals.string(2<<20)?;
        d.title=if tag&TITLE_PREFIX!=0 {d.display.get(..title).context("invalid title boundary")?.to_owned()}
            else {std::str::from_utf8(literals.take(title)?)?.to_owned()};
        if tag&FULL==0 {d.digest.copy_from_slice(metadata.take(32)?);}
    }
    metadata.done()?;
    literals.done()?;
    Ok(pages)
}

pub(crate) fn encoder_workers()->usize {
    let parallel=std::thread::available_parallelism().map_or(1,usize::from);
    let allowance=(crate::memory::atlas_bytes()/(512<<20)).clamp(1,4);
    crate::live::workers().min(parallel).min(allowance)
}

// Use the original boundaries, but start the largest jobs first. Workers
// take another range as soon as they finish. Publication order is restored
// by ordinal, independent of completion order or worker count.
pub(crate) fn shards(source:Vec<store::Document>,digests:&[[u8;32]],signals:&[(f64,f64)])
    ->Result<(Vec<(usize,Vec<u8>)>,usize)> {
    build_ranges(source,digests,signals,ROWS,encoder_workers())
}

fn build_ranges(mut source:Vec<store::Document>,digests:&[[u8;32]],signals:&[(f64,f64)],
                rows:usize,workers:usize)->Result<(Vec<(usize,Vec<u8>)>,usize)> {
    ensure!(!source.is_empty() && source.len()==digests.len() && source.len()==signals.len()
        && rows>0 && workers>0,"invalid compressed publication");
    let width=source.len().div_ceil(source.len().div_ceil(rows));
    let mut ranges=Vec::new();
    let mut at=0;
    let mut pending=source.as_mut_slice();
    while !pending.is_empty() {
        let (mut n,mut size)=(0,0);
        for d in pending.iter().take(width) {
            let bytes=d.text.len()+d.title.len()+d.url.len();
            if n>0 && size+bytes>48<<20 {break;}
            size+=bytes;
            n+=1;
        }
        let (batch,rest)=pending.split_at_mut(n);
        ranges.push((size,at,batch));
        pending=rest;
        at+=n;
    }
    let workers=workers.min(ranges.len());
    ranges.sort_unstable_by_key(|&(size,at,_)|(size,std::cmp::Reverse(at)));
    let ranges=Mutex::new(ranges);
    let compile=|| -> Result<Vec<(usize,usize,Vec<u8>)>> {
        let mut parts=Vec::new();
        loop {
            let task=ranges.lock().unwrap().pop();
            let Some((_,base,docs))=task else {break};
            let mut start=0;
            while start<docs.len() {
                let mut end=docs.len();
                loop {
                    let ids=base+start..base+end;
                    let batch=&mut docs[start..end];
                    let packed=prepare_pages(batch,&digests[ids.clone()],&signals[ids])
                        .and_then(|(pages,n)|pack_range(&pages,n,batch));
                    match packed {
                        Ok(data)=>{parts.push((base+start,end-start,data));break;}
                        Err(e) if end-start>1 && e.to_string().starts_with("split ")=>{
                            end=start+(end-start)/2;
                        }
                        Err(e)=>return Err(e),
                    }
                }
                start=end;
            }
        }
        Ok(parts)
    };
    std::thread::scope(|scope| {
        let mut handles=Vec::new();
        for _ in 1..workers {
            handles.push(std::thread::Builder::new().spawn_scoped(scope,&compile)?);
        }
        let first=compile();
        let remaining=handles.into_iter().map(|h|h.join()).collect::<Vec<_>>();
        let mut out=first?;
        for joined in remaining {
            out.extend(joined.map_err(|_|anyhow::anyhow!("compressed writer failed"))??);
        }
        out.sort_unstable_by_key(|r|r.0);
        Ok((out.into_iter().map(|(_,n,data)|(n,data)).collect(),workers))
    })
}

impl Shard {
    pub(crate) fn open(path:&Path,ids:Vec<i64>,expected:&str,grant:&mut crate::volume::Grant)->Result<Self> {
        identity_map(&ids)?;
        let data=read_file(path,MAX_FILE)?;
        ensure!(blake3::hash(&data).to_hex().as_str()==expected,"compressed manifest mismatch");
        let extent=Extent::parse(&data,ids.len())?;
        if crate::volume::reader_limit()!=0 {
            grant.resize(extent.build_estimate(data.len() as u64))?;
        }
        let pages=decode(&data,ids.len())?;
        drop(data);
        let mut docs=Vec::with_capacity(ids.len());
        let mut tails=Vec::with_capacity(ids.len());
        let mut literals=Vec::new();
        for (i,mut page) in pages.into_iter().enumerate() {
            if page.whole {
                // Tokenization of the excerpt disagreed at a cut. The
                // wire carries all body words for this row independently.
                literals.push((i,std::mem::take(&mut page.doc.display)));
            }
            docs.push(page.doc);
            tails.push(page.tail);
        }
        let (index,lens)=volatile::Index::restore_sized(&docs,&tails,extent.words,extent.tokens)?;
        drop(tails);
        ensure!(docs.iter().zip(&lens).all(|(d,&n)|d.len==n),"restored token count differs");
        for (i,text) in literals {docs[i].display=text;}
        let display=literals::Literals::build(&mut docs)?;
        let bytes=index.bytes()+std::mem::size_of::<Self>()+8*ids.capacity()+4*lens.capacity()
            +std::mem::size_of::<Doc>()*docs.capacity()+display.bytes()
            +docs.iter().map(|d|d.url.capacity()+d.lang.capacity()+d.title.capacity()+d.tier.capacity()).sum::<usize>();
        Ok(Self{ids,docs,lens,index,display,bytes,_grant:Default::default()})
    }

    pub(crate) fn draft_ids(&self)->&[i64] {&self.ids}
    pub(crate) fn positional_bytes(&self)->usize {self.index.bytes()}
    pub(crate) fn excerpt_bytes(&self)->usize {self.display.bytes()}
    pub(crate) fn memory_bytes(&self)->usize {self.bytes}
    pub(crate) fn mask_draft(&self,dead:&BTreeSet<i64>)->(Vec<u8>,u64,u64) {
        let mut mask=Vec::new();
        let mut count=self.ids.len() as u64;
        let mut tokens=self.lens.iter().map(|&n|u64::from(n)).sum::<u64>();
        for id in dead.range(self.ids[0]..=self.ids[self.ids.len()-1]) {
            if let Ok(i)=self.ids.binary_search(id) {
                if mask.is_empty() {mask.resize(self.ids.len().div_ceil(8),0);}
                mask[i/8]|=1<<(i%8);
                count-=1;
                tokens-=u64::from(self.lens[i]);
            }
        }
        (mask,count,tokens)
    }
}

pub(crate) fn search(disks:&[Arc<Disk>],masks:&[Vec<u8>],docs:u64,tokens:u64,q:&Search)->Result<Value>{
    score::search(disks,masks,docs,tokens,q)
}

pub(crate) fn search_http(disks:&[Arc<Disk>],masks:&[Vec<u8>],docs:u64,tokens:u64,q:&Search)->Result<String>{
    score::search_http(disks,masks,docs,tokens,q)
}

pub(crate) fn identity(path:&Path,ids:Vec<i64>)->Result<Vec<(i64,String,[u8;32],i64)>> {
    identity_map(&ids)?;
    let pages=decode(&read_file(path,MAX_FILE)?,ids.len())?;
    Ok(ids.into_iter().zip(pages).map(|(id,p)|(id,p.doc.url,p.doc.digest,p.doc.timestamp)).collect())
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    #[test]
    fn serial_and_parallel_writers_are_byte_identical()->Result<()> {
        let rows=(0..33).map(|i|store::Document {
            text:format!("Journal {i}\nCafé amber echo {}", "valley ".repeat(i*17)),
            url:format!("https://example.test/p/{i}"),title:format!("Journal {i}"),
            quality:0.6,..Default::default()
        }).collect::<Vec<_>>();
        let hashes=rows.iter().map(|d|draft_words::digest(&d.text)).collect::<Vec<_>>();
        let signals=vec![(0.1,0.2);rows.len()];
        let (one,_)=build_ranges(rows.clone(),&hashes,&signals,7,1)?;
        let (many,n)=build_ranges(rows.clone(),&hashes,&signals,7,3)?;
        assert_eq!(n,3);
        assert_eq!(one,many);
        for (i,(n,data)) in one.iter().enumerate() {
            let range=i*7..i*7+n;
            assert_eq!(data,&encode(&rows[range.clone()],&hashes[range.clone()],&signals[range])?);
        }
        assert_eq!(one.iter().map(|p|p.0).sum::<usize>(),rows.len());
        Ok(())
    }

    #[test]
    fn reserve_expanded_chains_even_if_the_wire_is_tiny() {
        let x=Extent{n:16,words:1,tokens:MAX_TOKENS,size:2*MAX_TOKENS};
        assert!(x.build_estimate(2048)>=(MAX_TOKENS*16) as u64);
        let small=Extent{n:10,words:40,tokens:100,size:1100};
        assert!(small.build_estimate(1024)<1<<20);
    }

    #[test]
    fn fallback_round_trip_and_corrupt_frames()->Result<()> {
        let tail="alpine echo echo university".as_bytes().to_vec();
        let page=Page{doc:Doc{tier:"passage".into(),display:"Alpine ec".into(),
            title:"Alpine".into(),url:"https://example.test".into(),len:8,
            digest:[2;32],..Default::default()},tail,whole:true};
        let original=vec![page];
        let mut bytes=pack(&original,6)?;
        assert_eq!(decode(&bytes,1)?,original);
        assert!(decode(&bytes,2).is_err());
        for end in [0,HEADER,bytes.len()-1] {
            assert!(decode(&bytes[..end],1).is_err());
        }
        bytes[HEADER+1]^=16;
        assert!(decode(&bytes,1).is_err());
        Ok(())
    }
}

// The scheduler only reads headers. Each ordinal below 128 saves one byte
// relative to a two-byte ordinal (MAX_ROWS < 16384). Repacking combines
// those savings into one range. All remaining row bytes are additive, and
// a varint for the combined literals cannot exceed the sum of their varints.
pub(crate) fn merge_prefix(root:&Path,runs:&[(String,Vec<i64>)])->Result<usize> {
    let (mut words,mut tokens,mut size,mut rows)=(0,0,0,0);
    let mut short_ordinals=0;
    for (i,(name,ids)) in runs.iter().enumerate() {
        let mut header=[0;HEADER];
        std::fs::File::open(root.join(name))?.read_exact(&mut header)?;
        let info=Extent::parse(&header,ids.len())?;
        words+=info.words;
        tokens+=info.tokens;
        size+=info.size;
        short_ordinals+=info.n.min(128);
        rows+=info.n;
        let bound=size+short_ordinals-rows.min(128);
        if words>MAX_WORDS || tokens>MAX_TOKENS || bound>MAX_BYTES || rows>MAX_ROWS {
            return Ok(i.max(1));
        }
    }
    Ok(runs.len())
}

// Only use the sum of input cardinalities for scheduling. Persisting that
// bound would charge shared and withdrawn words again on every compaction.
// Borrow normalized tails in place, then drop the set before compression.
fn retained_vocabulary(pages:&[Page])->Result<usize> {
    use std::borrow::Cow;
    let mut words=HashSet::<Cow<'_,str>>::new();
    for p in pages {
        let d=&p.doc;
        let mut tokens=0;
        if !p.tail.is_empty() {
            for word in std::str::from_utf8(&p.tail)?.split(' ') {
                words.insert(Cow::Borrowed(word));
                ensure!(words.len()<=MAX_WORDS,"split large compressed vocabulary");
                tokens+=1;
            }
        }
        let lead=if p.whole {""} else {d.display.as_str()};
        for field in [lead,d.title.as_str(),d.url.as_str()] {
            for word in tokenize::stream_words(field)? {
                words.insert(Cow::Owned(word));
                ensure!(words.len()<=MAX_WORDS,"split large compressed vocabulary");
                tokens+=1;
            }
        }
        ensure!(tokens==d.len as usize,"merged token count differs");
    }
    Ok(words.len())
}

pub(crate) fn merge(parts:&[(PathBuf,Vec<i64>)],dead:&BTreeSet<i64>)->Result<(Vec<i64>,Vec<u8>)> {
    let mut rows=Vec::new();
    for (path,map) in parts {
        identity_map(map)?;
        if map.iter().all(|id|dead.contains(id)) {continue;}
        let input=read_file(path,MAX_FILE)?;
        for (&id,page) in map.iter().zip(decode(&input,map.len())?) {
            if !dead.contains(&id) {rows.push((id,page));}
        }
    }
    if rows.is_empty() {return Ok(Default::default());}
    rows.sort_unstable_by_key(|r|r.0);
    let (ids,pages):(Vec<_>,Vec<_>)=rows.into_iter().unzip();
    identity_map(&ids)?;
    let words=retained_vocabulary(&pages)?;
    Ok((ids,pack(&pages,words)?))
}

#[cfg(test)]
mod compaction_tests {
    use super::*;

    #[test]
    fn prefix_accounts_for_all_widened_ordinals()->Result<()> {
        let dir=tempfile::tempdir()?;
        let write=|name:&str,size:usize| {
            let mut header=TAG.to_vec();
            for value in [128,1,128,size] {
                header.extend_from_slice(&(value as u32).to_le_bytes());
            }
            std::fs::write(dir.path().join(name),header)
        };
        let runs=[("a".into(),(1..=128).collect()),("b".into(),(129..=256).collect())];
        // Each input has only one-byte ordinals. In the joined range
        // all 128 ordinals from 128 through 255 need another byte.
        let half=(MAX_BYTES-128)/2;
        write("a",half)?;
        write("b",half)?;
        assert_eq!(merge_prefix(dir.path(),&runs)?,2);
        write("b",half+1)?;
        assert_eq!(merge_prefix(dir.path(),&runs)?,1);
        Ok(())
    }

    #[test]
    fn merged_header_counts_only_distinct_retained_spellings()->Result<()> {
        let dir=tempfile::tempdir()?;
        let page=|display:&str,tail:&str,whole:bool,len:u32| Page {
            doc:Doc{display:display.into(),tier:"passage".into(),title:"Shared title".into(),
                url:"host".into(),len,..Doc::default()},
            tail:tail.as_bytes().to_vec(),whole,
        };
        let a=dir.path().join("a");
        let b=dir.path().join("b");
        let left=[page("Lead CAFÉ","shared tail",false,7),page("retired","",false,4)];
        // The cut display is not an indexed spelling when the whole body
        // is on the tape. The accented lead in the first row normalizes to cafe.
        let right=[page("Le","lead cafe shared tail",true,7)];
        std::fs::write(&a,pack(&left,7)?)?;
        std::fs::write(&b,pack(&right,6)?)?;
        let (ids,data)=merge(&[(a,vec![11,15]),(b,vec![12])],&BTreeSet::from([15]))?;
        assert_eq!(ids,[11,12]);
        let extent=Extent::parse(&data,2)?;
        assert_eq!((extent.words,extent.tokens),(6,14));
        let [first,_]=left;
        let [second]=right;
        assert_eq!(decode(&data,2)?,[first,second]);
        Ok(())
    }
}
