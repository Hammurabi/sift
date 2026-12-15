//! A sealed lexical search file. Open reconstructs resident score columns
//! from checked compressed frames. No SQLite store is consulted by search.
use super::{Candidate, Plan, Search, WINDOW, evidence, order_prefix};
use crate::{blocks15, columns, compile15, edges16, matcher, packed, passage,
            placement16, proofs, reference::Corpus, store::{self, Store}};
use anyhow::{bail, ensure, Context, Result};
use clap::{Subcommand, ValueEnum};
use ring::digest::{Context as Hash, SHA256};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[path = "atlas_rank.rs"]
mod rank;
pub use rank::{Segment,search_segments};
pub(crate) use rank::{Run,search_runs,routing_keys};
pub(crate) use rank::{draft_identity,search_draft};

#[path = "draft_codec.rs"]
mod draft_codec;
pub(crate) use draft_codec::{encode_draft,encode_shards,merge_drafts,retained};

type Rows = Vec<(u32,u32)>;
type Columns = BTreeMap<String,Rows>;
const MAGIC: &[u8] = b"SIFT-ATLAS\x02";
const MAX_DOCS:usize = 100_000;
const MAX_ROWS:usize = 50_000_000;
const MAX_KEYS:usize = 500_000;
const MAX_RAW:usize = 256 << 20;
const MAX_FILE:usize = 512 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
#[repr(u8)]
pub enum Profile { Complete, Balanced, Compact, Dense, Focus, Passages }

#[derive(Subcommand,Debug)]
pub enum Command {
    /// Rebuild changed Balanced segments for the live store.
    Refresh,
    /// Source must be a clean streaming compile with current score columns.
    Build {
        source: PathBuf,
        #[arg(long,value_enum,default_value="complete")]
        profile: Profile,
    },
    Check,
    Search {
        query:String,
        #[arg(long,default_value_t=10)]
        limit:usize,
        #[arg(long)]
        evidence_only:bool,
    },
    /// Score ordinary and strict results for each line in one resident process.
    Audit {
        questions:PathBuf,
        #[arg(long,default_value_t=10)]
        limit:usize,
    },
}

#[derive(Debug,PartialEq,Default)]
struct Doc {
    url:String, title:String, lang:String, tier:String,
    digest:[u8;32], timestamp:i64, len:u32,
    quality:f64, seo:f64, pagerank:f64,
    display:String,
    quotes:Vec<(usize,String)>,
}

struct Atlas {
    docs:Vec<Doc>, columns:Columns, lens:Vec<u32>, avg:f64, profile:Profile,
}

fn sha(docs:&[Doc])->String {
    let mut hash=Hash::new(&SHA256);
    for (i,d) in docs.iter().enumerate() {
        hash.update(&((i+1) as u64).to_le_bytes());
        hash.update(d.url.as_bytes()); hash.update(&[0]); hash.update(&d.digest);
    }
    hex(hash.finish().as_ref())
}

fn hex(bs:&[u8])->String {
    use std::fmt::Write;
    let mut s=String::new();
    for x in bs {write!(&mut s,"{x:02x}").unwrap();}
    s
}

fn read_docs(db:&Connection,model:&Corpus)->Result<Vec<Doc>> {
    let (_,join,signals)=super::layout(db)?;
    let sql=format!("SELECT d.id,d.url,d.title,d.lang,d.tier,d.body,d.description,d.digest,
                     d.timestamp,{signals} FROM docs d {join} ORDER BY d.id");
    let mut q=db.prepare(&store::urls::expand(db,&sql)?)?;
    let mut rows=q.query([])?;
    let mut reader=columns::Reader::default();
    let mut docs=Vec::new();
    let mut total=0usize;
    while let Some(r)=rows.next()? {
        let id:i64=r.get(0)?;
        ensure!(id as usize==docs.len()+1,"atlas requires contiguous source IDs");
        let url:String=r.get(1)?;
        let packed=r.get_ref(5)?.as_blob()?;
        let (title,display):(String,String)=if packed.is_empty() {(r.get(2)?,r.get(6)?)}
            else {reader.decode(db,id,packed,r.get_ref(2)?.as_str()?,&url)?};
        let quotes=proofs::read(db,id)?;
        total+=url.len()+title.len()+display.len()+quotes.iter().map(|x|x.1.len()).sum::<usize>();
        ensure!(total<=MAX_RAW,"split oversized documents into smaller stores");
        docs.push(Doc{url,title,lang:r.get(3)?,tier:r.get(4)?,digest:r.get_ref(7)?.as_blob()?.try_into()?,
            timestamp:r.get(8)?,len:model.len(id)?,quality:model.quality(id)?,
            seo:r.get::<_,f64>(9)?.clamp(0.,1.),pagerank:r.get::<_,f64>(10)?.clamp(0.,1.),
            display,quotes});
    }
    ensure!(docs.len() as u64==model.total && docs.len()+1==model.lens.len(),"missing documents");
    Ok(docs)
}

fn attach_passages(db:&Connection,docs:&mut [Doc],gen:i64)->Result<()> {
    let mut stmt=db.prepare("SELECT id,payload,tag FROM atlas_passages
            WHERE generation=? ORDER BY id").context("compile with --atlas-passages first")?;
    let mut rows=stmt.query([gen])?;
    let mut total=0usize;
    for (i,d) in docs.iter_mut().enumerate() {
        let row=rows.next()?.context("incomplete passage stage")?;
        let id:i64=row.get(0)?;
        let data=row.get_ref(1)?.as_blob()?;
        ensure!(id as usize==i+1 && data.len()<=32768 &&
            row.get_ref(2)?.as_blob()?==compile15::passage_tag(id,gen,&d.digest,data).as_bytes(),
            "passage identity mismatch");
        let text=String::from_utf8(zstd::bulk::decompress(data,16384)?)?;
        total+=text.len();
        ensure!(total<=MAX_RAW,"split large passage snapshot");
        // These are intact byte prefixes ending at a token boundary.
        // Leave the original tier intact for the display verifier.
        d.quotes.clear();
        if !text.is_empty() {d.quotes.push((0,text));}
        if d.tier=="compact" {d.display.clear();}
    }
    ensure!(rows.next()?.is_none(),"unexpected passage rows");
    Ok(())
}

// Word lists, field lists and adjacent phrases are all decoded back to
// exact typed rows. Never derive rare memberships from a hash or a prefix.
fn read_keys(db:&Connection,model:&Corpus,gen:i64)->Result<(Columns,BTreeSet<String>)> {
    let max=model.total as u32;
    let mut q=db.prepare("SELECT term FROM packed_champions WHERE generation=? AND universe=? ORDER BY term")?;
    let mut keys=q.query(rusqlite::params![gen,max])?;
    let mut out=Columns::new();
    let mut main=BTreeSet::new();
    let mut count=0usize;
    let mut add=|key:String,bytes:&[u8]|->Result<()> {
        let rows=blocks15::decode(bytes,model)?;
        count+=rows.len();
        ensure!(count<=MAX_ROWS && out.len()<MAX_KEYS && !rows.is_empty(),"excessive or empty column");
        ensure!(out.insert(key,rows).is_none(),"repeated source key");
        Ok(())
    };
    while let Some(r)=keys.next()? {
        let key:String=r.get(0)?;
        if key.is_empty() || key.starts_with(['!','@']) {continue;}
        let data=compile15::stored_column(db,max,gen,&key)?.context("missing source operand")?;
        if key.starts_with('~') {
            let frame=zstd::bulk::decompress(&data,1<<20)?;
            let mut s=frame.as_slice();
            let mut first=true;
            while let Some((&n,rest))=s.split_first() {
                let n=n as usize;
                ensure!((1..=128).contains(&n) && rest.len()>=n+2,"truncated pooled word");
                let w=std::str::from_utf8(&rest[..n])?;
                ensure!(!first || key[1..]==*w,"misplaced tail block");
                first=false;
                let len=u16::from_le_bytes(rest[n..n+2].try_into()?) as usize;
                ensure!(rest.len()>=n+2+len,"truncated pooled column");
                add(w.to_owned(),&rest[n+2..n+2+len])?;
                s=&rest[n+2+len..];
            }
            ensure!(!first,"empty word block");
        } else {
            if !key.starts_with(['^',':']) { main.insert(key.clone()); }
            add(key,&data)?;
        }
    }
    ensure!(!main.is_empty(),"no main vocabulary");
    Ok((out,main))
}


// Cost policy only sees source terms and the available display intervals.
// A decision to skip a key is reported at query time and can never
// establish the truth of a negative condition.
fn select(profile:Profile,docs:&mut [Doc],keys:&mut Columns,head:&BTreeSet<String>)->Value {
    let count=keys.len();
    let mut budget=match profile {
        Profile::Dense => (12_000usize, 1_600usize),
        Profile::Compact => (36_000,4_800),
        Profile::Focus => (32_768,MAX_KEYS),
        _ => (MAX_KEYS,MAX_KEYS),
    };
    let mut order=keys.iter().filter(|(k,_)|!head.contains(*k) && !k.starts_with(':'))
        .map(|(key,rows)|{
            // Corpus-only marginal gain. Tilt toward script coverage and
            // reusable, short literal phrases without giving IDs to queries.
            let n=rows.len() as u64;
            // The bilingual profile reserves priority for alphabetic Arabic
            // script words, even at very low document frequencies.
            let arabic=profile==Profile::Focus && key.chars().all(char::is_alphabetic) &&
                key.chars().any(|c|matches!(c,'\u{0600}'..='\u{06ff}'|'\u{0750}'..='\u{077f}'|'\u{08a0}'..='\u{08ff}'));
            let utility=if arabic {1_000_000+n} else if key.starts_with('^') {
                (1+n)*if key.matches(' ').count()==1 {3} else {1}
            } else {
                (n+1)*if key.is_ascii(){1}else{15}*
                    if key.chars().all(char::is_alphabetic){3}else{1}
            };
            (std::cmp::Reverse(utility),key.len(),key.as_str())
        }).collect::<Vec<_>>();
    order.sort_unstable();
    let mut kept=BTreeSet::<String>::new();
    for (_,_,k) in order {
        let n=if k.starts_with('^') {&mut budget.1} else {&mut budget.0};
        if *n>0 {*n-=1; kept.insert(k.to_owned());}
    }
    keys.retain(|k,_|head.contains(k)||k.starts_with(':')||kept.contains(k));
    let before=docs.iter().map(|d| d.display.len()+d.quotes.iter().map(|x|x.1.len()).sum::<usize>()).sum::<usize>();
    if !matches!(profile,Profile::Complete|Profile::Passages) {
        let mut wanted=vec![Vec::<&str>::new();docs.len()];
        let avg=docs.iter().map(|d|u64::from(d.len)).sum::<u64>() as f64/docs.len() as f64;
        let mut choices=0usize;
        for (k,rows) in keys.iter() {
            if k.starts_with(':') {continue;}
            let word=k.strip_prefix('^').unwrap_or(k);
            let phrase=k.starts_with('^');
            let depth=match (profile,phrase) {
                (Profile::Balanced,true)=>512, (Profile::Balanced,false)=>100,
                (Profile::Compact,true)=>256, (Profile::Compact,false)=>64,
                (Profile::Focus,true)=>256, (Profile::Focus,false)=>72,
                (_,true)=>96, (_,false)=>36,
            };
            let mut candidates=rows.iter().filter_map(|&(id,weight)|{
                let d=&docs[id as usize];
                if d.quotes.is_empty() {return None;}
                let norm=1.2*(0.25+0.75*d.len as f64/avg);
                Some((id,packed::saturation(weight,norm)))
            }).collect::<Vec<_>>();
            if candidates.len()>depth {
                candidates.select_nth_unstable_by(depth,|a,b|b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                candidates.truncate(depth);
            }
            for (id,_) in candidates {
                if choices<8_000_000 {wanted[id as usize].push(word);choices+=1;}
            }
        }
        let radius=match profile {Profile::Balanced=>32,Profile::Compact=>12,Profile::Focus=>8,_=>4};
        for (d,needs) in docs.iter_mut().zip(wanted) {
            let mut out=Vec::new();
            for (offset,s) in std::mem::take(&mut d.quotes) {
                let folded=s.to_ascii_lowercase();
                let mut ranges=Vec::<(usize,usize)>::new();
                for term in &needs {
                    let Some((at,_))=folded.match_indices(*term).find(|(i,_)|{
                        !s[..*i].chars().next_back().is_some_and(boundary) &&
                        !s[*i+term.len()..].chars().next().is_some_and(boundary)
                    }) else {continue};
                    let end=at+term.len();
                    // Only cut at whitespace or a known source boundary.
                    let start=s[..at].char_indices().rev().take_while(|(i,_)|at-*i<=radius)
                        .filter(|(_,c)|c.is_whitespace()).map(|(i,c)|i+c.len_utf8()).last().unwrap_or(at);
                    let stop=s[end..].char_indices().take_while(|(i,_)|*i<=radius)
                        .filter(|(_,c)|c.is_whitespace()).map(|(i,_)|end+i).last().unwrap_or(end);
                    ranges.push((start,stop));
                }
                ranges.sort_unstable();
                let mut union=Vec::<(usize,usize)>::new();
                for (a,b) in ranges {
                    if let Some(prev)=union.last_mut().filter(|p|p.1+8>=a) {
                        prev.1=prev.1.max(b);
                    } else {union.push((a,b));}
                }
                for (a,b) in union {out.push((offset+a,s[a..b].to_owned()));}
            }
            d.quotes=out;
            if d.tier=="compact" && profile!=Profile::Balanced {d.display.clear();}
        }
    }
    let after=docs.iter().map(|d|d.display.len()+d.quotes.iter().map(|x|x.1.len()).sum::<usize>()).sum::<usize>();
    json!({"input_keys":count,"retained_keys":keys.len(),"display_input_bytes":before,
           "display_retained_bytes":after,"primary_keys":head.len()})
}

fn boundary(c:char)->bool {
    c.is_alphanumeric()||matches!(c,'\u{0300}'..='\u{036f}'|'\u{064b}'..='\u{065f}'|'\u{0670}')
}

fn put(out:&mut Vec<u8>,mut x:usize) {
    while x>=128 {out.push((x as u8)|128);x>>=7;}
    out.push(x as u8);
}
fn blob(out:&mut Vec<u8>,s:&[u8]) {put(out,s.len());out.extend(s);}

struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn take(&mut self,n:usize)->Result<&'a [u8]> {
        ensure!(n<=self.0.len(),"truncated atlas");
        let (a,b)=self.0.split_at(n); self.0=b; Ok(a)
    }
    fn byte(&mut self)->Result<u8> {Ok(self.take(1)?[0])}
    fn num(&mut self,limit:usize)->Result<usize> {
        let mut n=0u64;
        for shift in (0..35).step_by(7) {
            let x=self.byte()?;
            n|=u64::from(x&127)<<shift;
            if x<128 {
                ensure!(n<=limit as u64 && (shift==0 || x!=0),"invalid atlas integer");
                return Ok(n as usize);
            }
        }
        bail!("long atlas integer")
    }
    fn blob(&mut self,limit:usize)->Result<&'a [u8]> {
        let len=self.num(limit)?;
        self.take(len)
    }
    fn string(&mut self,limit:usize)->Result<String> {
        Ok(std::str::from_utf8(self.blob(limit)?)?.to_owned())
    }
    fn score(&mut self)->Result<f64> {
        let x=f64::from_le_bytes(self.take(8)?.try_into()?);
        ensure!((0.0..=1.0).contains(&x),"invalid rank signal");
        Ok(x)
    }
    fn frame(&mut self)->Result<Vec<u8>> {
        let n=self.num(MAX_RAW)?;
        let bytes=zstd::bulk::decompress(self.blob(MAX_FILE)?,n)?;
        ensure!(bytes.len()==n,"atlas frame size mismatch");
        Ok(bytes)
    }
    fn done(self)->Result<()> {ensure!(self.0.is_empty(),"trailing atlas bytes");Ok(())}
}

fn frame(data:&[u8],level:i32)->Result<Vec<u8>> {
    ensure!(data.len()<=MAX_RAW,"split large atlas frame");
    let mut out=Vec::new();
    put(&mut out,data.len());
    blob(&mut out,&zstd::bulk::compress(data,level)?);
    Ok(out)
}

fn feature(kind:u8,key:&str)->u64 {
    let mut h=blake3::Hasher::new();
    h.update(&[kind]).update(key.as_bytes());
    u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap())
}

fn plan_layout(docs:&[Doc],columns:&Columns)->Vec<usize> {
    layout(docs,columns,false)
}
fn layout(docs:&[Doc],columns:&Columns,draft:bool)->Vec<usize> {
    let mut fs=docs.iter().map(|d|{
        let mut f=vec![feature(1,d.url.split('/').nth(2).unwrap_or_default())];
        f.extend(d.title.split_whitespace().take(6).map(|w|feature(2,&w.to_lowercase())));
        if draft {
            f.extend(d.display.split_whitespace().take(2).map(|w|feature(3,w)));
        }
        for (_,s) in &d.quotes {
            f.extend(s.split_whitespace().take(2).map(|w|feature(3,w)));
        }
        f
    }).collect::<Vec<_>>();
    for (key,list) in columns {
        if !(2..=128).contains(&list.len()) {continue;}
        let h=feature(if key.starts_with('^'){4}else{5},key);
        for &(d,_) in list {
            let row=&mut fs[d as usize];
            if row.len()<160 {row.push(h);}
        }
    }
    placement16::order(&fs)
}

fn doc_frame(docs:&[Doc],order:&[usize])->Result<Vec<u8>> {
    doc_frame_at(docs,order,9,false)
}

fn doc_frame_at(docs:&[Doc],order:&[usize],level:i32,delta:bool)->Result<Vec<u8>> {
    let mut raw=Vec::new();
    // The old first item is a zero-based ordinal. The exclusive
    // upper bound is an unambiguous escape for grouped interval codes.
    if delta {put(&mut raw,docs.len());}
    // A common frame permits prefix and substring reuse. Group digests
    // separately so their entropy cannot break repeated text matches.
    for &i in order {
        let d=&docs[i];
        put(&mut raw,i);put(&mut raw,d.len as usize);
        raw.extend(d.timestamp.to_le_bytes());
        for v in [d.quality,d.seo,d.pagerank] {raw.extend(v.to_le_bytes());}
        for s in [&d.url,&d.title,&d.lang,&d.tier,&d.display] {blob(&mut raw,s.as_bytes());}
        put(&mut raw,d.quotes.len());
        if delta {
            // Gap lengths cluster near zero. Separate them from the
            // literal streams so they cannot interrupt repeated substrings.
            let mut end=0;
            for (off,s) in &d.quotes {
                ensure!(*off>=end && *off<=2<<20 && (1..=16384).contains(&s.len()),
                        "invalid grouped quotation");
                put(&mut raw,*off-end);
                put(&mut raw,s.len());
                end=*off+s.len();
            }
            for (_,s) in &d.quotes {raw.extend_from_slice(s.as_bytes());}
        } else {
            for (off,s) in &d.quotes {put(&mut raw,*off);blob(&mut raw,s.as_bytes());}
        }
        ensure!(raw.len()<=MAX_RAW,"atlas documents overflow");
    }
    for d in docs {raw.extend(d.digest);}
    frame(&raw,level)
}

fn unpack_docs(raw:&[u8],n:usize)->Result<Vec<Doc>> {
    let mut r=Input(raw);
    ensure!((1..=MAX_DOCS).contains(&n),"invalid atlas document count");
    let delta=r.num(n)?==n;
    if !delta {r=Input(raw);}
    let mut out=Vec::with_capacity(n);
    let mut seen=vec![false;n];
    for _ in 0..n {
        let i=r.num(n-1)?;
        ensure!(!seen[i],"duplicate atlas document");
        seen[i]=true;
        let len=r.num(4<<20)? as u32;
        ensure!(len>0,"empty document norm");
        let timestamp=i64::from_le_bytes(r.take(8)?.try_into()?);
        let (quality,seo,pagerank)=(r.score()?,r.score()?,r.score()?);
        let url=r.string(65536)?;
        let title=r.string(2<<20)?;
        let lang=r.string(4096)?;
        let tier=r.string(16)?;
        ensure!(matches!(tier.as_str(),"full"|"compact"|"passage"),"invalid tier");
        let display=r.string(2<<20)?;
        let mut quotes=Vec::new();
        let mut end=0;
        let count=r.num(1024)?;
        if delta {
            let mut spans=Vec::with_capacity(count);
            for _ in 0..count {
                let offset=end+r.num(2<<20)?;
                let width=r.num(16384)?;
                ensure!(offset<=2<<20 && width>0,"invalid grouped quotation");
                end=offset+width;
                spans.push((offset,width));
            }
            for (offset,width) in spans {
                quotes.push((offset,std::str::from_utf8(r.take(width)?)?.to_owned()));
            }
        } else {
            for _ in 0..count {
                let offset=r.num(2<<20)?;
                let s=r.string(16384)?;
                ensure!(!s.is_empty() && offset>=end,"invalid quotation");
                end=offset+s.len();quotes.push((offset,s));
            }
        }
        out.push((i,Doc{url,title,lang,tier,display,digest:[0;32],timestamp,len,quality,seo,pagerank,quotes}));
    }
    out.sort_unstable_by_key(|x|x.0);
    let mut docs=Vec::with_capacity(n);
    for (_,mut d) in out {d.digest=r.take(32)?.try_into()?;docs.push(d);}
    r.done()?;
    Ok(docs)
}


// The caller seeds only columns that can consume a prediction. Walk the
// documents in posting order and emit sorted coordinates directly. Keep
// the original alphanumeric boundaries and ASCII-only case folding, even
// where they differ from the query tokenizer. Corrections depend on them.
fn predictions<K:std::borrow::Borrow<str> + Eq + std::hash::Hash>(
    docs:&[Doc], order:&[usize], index:&mut HashMap<K,Rows>,
)->Result<()> {
    ensure!(docs.len()<=MAX_DOCS && order.len()==docs.len() && index.len()<=MAX_KEYS,
            "invalid predictor dimensions");
    if index.is_empty() {return Ok(());}
    let mut seen=vec![false;docs.len()];
    let mut folded=String::new();
    let mut count=0usize;
    for (i,&id) in order.iter().enumerate() {
        ensure!(id<docs.len() && !seen[id],"invalid predictor order");
        seen[id]=true;
        let d=&docs[id];
        for (s,c) in std::iter::once((d.title.as_str(),25u32))
            .chain(std::iter::once((d.url.as_str(),2u32)))
            .chain(std::iter::once((d.display.as_str(),5u32)))
            .chain(d.quotes.iter().map(|(_,q)|(q.as_str(),5u32))) {
            ensure!(s.len()<=2<<20,"oversized predictor field");
            folded.clear();
            folded.push_str(s);
            folded.make_ascii_lowercase();
            for word in folded.split(|x:char|!x.is_alphanumeric()).filter(|w|!w.is_empty() && w.len()<=128) {
                let Some(rows)=index.get_mut(word) else {continue;};
                if let Some((_,w))=rows.last_mut().filter(|x|x.0==i as u32) {
                    *w=w.checked_add(c).context("predictor weight overflow")?;
                } else {
                    ensure!(count<16_000_000,"oversized predictor");
                    rows.push((i as u32,c));
                    count+=1;
                }
            }
        }
    }
    index.retain(|_,rows|!rows.is_empty());
    Ok(())
}

fn height(key:&str,bytes:&[u8],depth:&BTreeMap<String,usize>)->Result<usize> {
    let mut h=0;
    for k in edges16::parents(key,bytes)? {
        h=h.max(1+depth.get(k).copied().context("missing or forward reference")?);
    }
    ensure!(h<=3,"atlas dependency depth exceeded");
    Ok(h)
}

fn pack_columns(docs:&[Doc],columns:&Columns)->Result<(Vec<u8>,Value)> {
    pack_columns_at(docs,columns,9)
}

// Lexical saturation leaves a residual concentrated in documents with
// a long unseen suffix. Group these by language and approximate suffix
// mass, then by host. Both ends derive this permutation from stored values.
// No table of ranks, locale-dependent sort or floating point is on disk.
fn score_order(docs:&[Doc])->Vec<usize> {
    let mut order=(0..docs.len()).collect::<Vec<_>>();
    order.sort_by_cached_key(|&i|{
        let d=&docs[i];
        let tail=if d.tier=="full" {0} else {d.len.saturating_sub((d.display.len()/6) as u32)};
        (d.lang.as_str(),(tail+1).ilog2(),d.url.split('/').nth(2).unwrap_or_default(),d.len,i)
    });
    order
}
fn transport(rows:&mut Rows,map:&[usize]) {
    for row in rows.iter_mut() {row.0=map[row.0 as usize] as u32;}
    rows.sort_unstable_by_key(|r|r.0);
}
fn pack_columns_at(docs:&[Doc],columns:&Columns,level:i32)->Result<(Vec<u8>,Value)> {
    pack_ordered(docs,columns,level,false)
}
fn pack_ordered(docs:&[Doc],columns:&Columns,level:i32,ranked:bool)->Result<(Vec<u8>,Value)> {
    ensure!((1..=MAX_DOCS).contains(&docs.len()) && (1..=MAX_KEYS).contains(&columns.len()),
            "invalid atlas dimensions");
    let n=docs.len() as u32;
    let order=if ranked {score_order(docs)} else {(0..docs.len()).collect()};
    let mut predictor=columns.keys()
        .filter(|k|k.len()<=128 && !k.starts_with([':', '^']))
        .map(|k|(k.as_str(),Rows::new())).collect::<HashMap<_,_>>();
    predictions(docs,&order,&mut predictor)?;
    let mut inverse=Vec::new();
    if ranked {
        inverse.resize(docs.len(),0);
        for (i,id) in order.into_iter().enumerate() {inverse[id]=i;}
    }
    let mut prior=Columns::new();
    let mut depth=BTreeMap::<String,usize>::new();
    let mut nearest=vec![None::<&str>;docs.len()];
    let mut modes=BTreeMap::<u8,usize>::new();
    let mut sizes=BTreeMap::<u8,usize>::new();
    let mut keys=columns.iter().collect::<Vec<_>>();
    // Sort only by group with an explicit lexical tie-break for prefix coding.
    keys.sort_unstable_by(|(a,_),(b,_)|a.starts_with([':', '^']).cmp(&b.starts_with([':', '^'])).then(a.cmp(b)));
    let mut prefix:&str="";
    let mut raw=Vec::new();
    let mut delta=0usize;
    let mut postings=0usize;
    // Rank order and edge semantics stay fixed. Group the short integer
    // streams, suffixes and codec tags before entropy coding so a large
    // posting list never breaks the next dictionary match.
    let grouped=ranked && keys.len()>=256;
    let mut streams:[Vec<u8>;6]=Default::default();
    if ranked {raw.push(0);}
    if grouped {raw.push(0);}
    put(&mut raw,keys.len());
    for (name,original) in keys {
        let key=name.as_str();
        ensure!(!key.is_empty() && key.len()<=512,"invalid key");
        ensure!(!original.is_empty() && original.len()<=docs.len() && original.len()<=MAX_ROWS-postings
            && original.iter().all(|&(id,_)|id<n),"invalid atlas postings");
        // Move each transformed list into the dependency map after use.
        // A second complete remapped copy of the index is unnecessary.
        let mut rows=original.clone();
        if ranked {transport(&mut rows,&inverse);}
        postings+=rows.len();
        let mut choices=vec![""];
        if !ranked && rows.len()>=4 {
            for &(i,_) in rows.iter().take(12) {
                if let Some(k)=nearest[i as usize] {
                    if !choices.contains(&k) && prior[k].len()<=rows.len()*3 {
                        choices.push(k);
                        if choices.len()>=4 {break;}
                    }
                }
            }
        }
        prior.remove("");
        if let Some(base)=predictor.remove(key) {prior.insert(String::new(),base);}
        let data=edges16::encode(key,&rows,n,&prior,&choices)?;
        let h=height(key,&data,&depth)?;
        if !ranked && data[0]!=0 {
            let direct=crate::codec16::encode(&rows,n)?;
            delta+=(1+direct.len()).saturating_sub(data.len());
        }
        if !ranked && h<2 && rows.len()>=4 && !key.starts_with([':', '^']) {
            for &(i,_) in rows.iter().take(24) {nearest[i as usize]=Some(key);}
        }
        *modes.entry(data[0]).or_default()+=1;
        *sizes.entry(data[0]).or_default()+=data.len();
        let same=key.bytes().zip(prefix.bytes()).take_while(|(a,b)|a==b).count();
        if grouped {
            put(&mut streams[0],same);
            put(&mut streams[1],key.len()-same);
            put(&mut streams[2],data.len());
            streams[3].extend_from_slice(&key.as_bytes()[same..]);
            streams[4].push(data[0]);
            streams[5].extend_from_slice(&data[1..]);
            ensure!(streams.iter().map(Vec::len).sum::<usize>()<=MAX_RAW,"atlas column limit exceeded");
        } else {
            put(&mut raw,same);
            blob(&mut raw,&key.as_bytes()[same..]);
            blob(&mut raw,&data);
            ensure!(raw.len()<=MAX_RAW,"atlas column limit exceeded");
        }
        prefix=key;
        prior.insert(name.clone(),rows);
        depth.insert(name.clone(),h);
    }
    drop(prior);
    drop(predictor);
    drop(nearest);
    if grouped {
        for stream in streams {blob(&mut raw,&stream);}
    }
    let bytes=frame(&raw,level)?;
    Ok((bytes,json!({"modes":modes,"mode_payload_bytes":sizes,"max_depth":depth.values().max(),
        "conditional_savings_before_zstd":delta,"raw_bytes":raw.len(),"postings":postings})))
}

// Both passes use identical checks. A common byte prefix may end in the
// middle of a Unicode scalar, so validate UTF-8 after joining the suffix.
fn read_column<'a,'b>(input:&mut Input<'a>,last:&'b mut Vec<u8>)->Result<(&'b str,&'a [u8])> {
    let prefix=input.num(last.len().min(512))?;
    last.truncate(prefix);
    last.extend_from_slice(input.blob(512-prefix)?);
    ensure!(!last.is_empty(),"invalid key");
    let key=std::str::from_utf8(last)?;
    let bytes=input.blob(32<<20)?;
    ensure!(!bytes.is_empty(),"missing Atlas codec tag");
    Ok((key,bytes))
}

fn prediction_keys(raw:&[u8],count:usize)->Result<HashMap<String,Rows>> {
    ensure!((1..=MAX_KEYS).contains(&count) && raw.len()<=MAX_RAW,"invalid atlas columns");
    let mut scan=Input(raw);
    let mut last=Vec::new();
    let mut keys=HashMap::new();
    for _ in 0..count {
        let (key,bytes)=read_column(&mut scan,&mut last)?;
        // Atlas v2 edges16 QUOTE_PATCH, QUOTE_SUBSET and QUOTE_SPLIT.
        // All other modes depend only on previously decoded columns.
        if matches!(bytes[0],3|4|7) {
            ensure!(key.len()<=128 && keys.insert(key.to_owned(),Rows::new()).is_none(),
                    "invalid predicted column");
        }
    }
    scan.done()?;
    Ok(keys)
}

// A zero ranked count was invalid in earlier files. It now introduces a
// bounded, nonrecursive transpose. The legacy decoder still verifies every
// UTF-8 suffix, dependency and reconstructed integer frequency.
fn interleave(raw:&[u8],n:usize)->Result<Vec<u8>> {
    ensure!((1..=MAX_KEYS).contains(&n) && raw.len()<=MAX_RAW,"invalid column count");
    let mut input=Input(raw);
    let mut prefixes=Input(input.blob(MAX_RAW)?);
    let mut widths=Input(input.blob(MAX_RAW)?);
    let mut sizes=Input(input.blob(MAX_RAW)?);
    let mut labels=Input(input.blob(MAX_RAW)?);
    let mut tags=Input(input.blob(n)?);
    let mut data=Input(input.blob(MAX_RAW)?);
    input.done()?;
    ensure!(tags.0.len()==n,"missing grouped tags");
    let mut out=Vec::with_capacity(raw.len());
    let mut last=0;
    for _ in 0..n {
        let prefix=prefixes.num(last)?;
        let width=widths.num(512-prefix)?;
        let size=sizes.num(32<<20)?;
        ensure!(size>0,"empty grouped posting");
        last=prefix+width;
        put(&mut out,prefix);
        blob(&mut out,labels.take(width)?);
        put(&mut out,size);
        out.push(tags.byte()?);
        out.extend_from_slice(data.take(size-1)?);
    }
    prefixes.done()?; widths.done()?; sizes.done()?;
    labels.done()?; tags.done()?; data.done()?;
    Ok(out)
}

fn unpack_columns(raw:&[u8],docs:&[Doc])->Result<Columns> {
    ensure!((1..=MAX_DOCS).contains(&docs.len()) && raw.len()<=MAX_RAW,"invalid atlas dimensions");
    let mut input=Input(raw);
    let mut out=Columns::new();
    let mut depth=BTreeMap::new();
    let mut last=Vec::new();
    let mut total=0usize;
    let mut count=input.num(MAX_KEYS)?;
    let ranked=count==0;
    let restored;
    let order=if ranked {
        count=input.num(MAX_KEYS)?;
        if count==0 {
            count=input.num(MAX_KEYS)?;
            restored=interleave(input.0,count)?;
            input=Input(&restored);
        }
        score_order(docs)
    } else {(0..docs.len()).collect()};
    let mut predictor=prediction_keys(input.0,count)?;
    predictions(docs,&order,&mut predictor)?;
    for _ in 0..count {
        let (key,bytes)=read_column(&mut input,&mut last)?;
        ensure!(!out.contains_key(key),"duplicate column");
        let h=height(key,bytes,&depth)?;
        out.remove("");
        if let Some(base)=predictor.remove(key) {out.insert(String::new(),base);}
        let list=edges16::decode(key,bytes,docs.len() as u32,&out)?;
        total+=list.len();
        ensure!(!list.is_empty() && total<=MAX_ROWS,"invalid atlas postings");
        out.insert(key.to_owned(),list);
        depth.insert(key.to_owned(),h);
    }
    input.done()?;
    out.remove("");
    if ranked {
        for list in out.values_mut() {transport(list,&order);}
    }
    Ok(out)
}

// Predictor output can vary across toolchains if Unicode tables change.
// Verify the reconstructed postings as well as the encoded bytes.
fn fingerprint(columns:&Columns)->blake3::Hash {
    let mut hash=blake3::Hasher::new();
    let mut buf=Vec::with_capacity(65_536);
    for (key,rows) in columns {
        put(&mut buf,key.len());
        buf.extend_from_slice(key.as_bytes());
        put(&mut buf,rows.len());
        for &(id,w) in rows {
            buf.extend_from_slice(&id.to_le_bytes());
            buf.extend_from_slice(&w.to_le_bytes());
        }
        if buf.len()>=65_536 {hash.update(&buf);buf.clear();}
    }
    hash.update(&buf).finalize()
}

impl Atlas {
    fn load(bytes:&[u8])->Result<Self> {
        ensure!(bytes.len()>=MAGIC.len()+33 && bytes.len()<=MAX_FILE,"invalid atlas length");
        let (body,digest)=bytes.split_at(bytes.len()-32);
        ensure!(digest==blake3::hash(body).as_bytes(),"corrupt atlas snapshot");
        let mut input=Input(body);
        ensure!(input.take(MAGIC.len())?==MAGIC,"unknown atlas version");
        let profile=match input.byte()? {
            0=>Profile::Complete,1=>Profile::Balanced,2=>Profile::Compact,3=>Profile::Dense,
            4=>Profile::Focus,5=>Profile::Passages,
            _=>bail!("unknown atlas profile")
        };
        let n=input.num(MAX_DOCS)?;
        ensure!(n>0,"empty atlas");
        let docs=unpack_docs(&input.frame()?,n)?;
        let columns=unpack_columns(&input.frame()?,&docs)?;
        ensure!(input.take(32)?==fingerprint(&columns).as_bytes(),
                "reconstructed postings differ from writer");
        input.done()?;
        let lens=docs.iter().map(|d|d.len).collect::<Vec<_>>();
        let avg=lens.iter().map(|&len|u64::from(len)).sum::<u64>() as f64/n as f64;
        Ok(Self{docs,columns,lens,avg,profile})
    }
}

fn read_file(path:&Path,limit:usize)->Result<Vec<u8>> {
    let file=fs::File::open(path)?;
    ensure!(file.metadata()?.len()<=limit as u64,"file exceeds atlas limit");
    let mut data=Vec::new();
    file.take(limit as u64+1).read_to_end(&mut data)?;
    ensure!(data.len()<=limit,"file changed size");
    Ok(data)
}

fn build(dir:&Path,source:&Path,profile:Profile)->Result<Value> {
    ensure!(!dir.try_exists()?,"atlas build requires a new directory");
    let db=Store::reader(source)?;
    let tx=db.db.unchecked_transaction()?;
    let (max,gen,header):(u32,i64,Vec<u8>)=tx.query_row(
        "SELECT universe,generation,payload FROM packed_champions c JOIN sift_mutation m
        ON m.id=1 AND m.visible=c.generation WHERE c.term=''",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))
        .context("compile a fresh source store before building atlas")?;
    ensure!((1..=MAX_DOCS).contains(&(max as usize)),"split atlas at 100k documents");
    let model=Corpus::decode(max as usize,header.strip_prefix(b"SD15").context("requires streaming compile")?)?;
    let mut docs=read_docs(&tx,&model)?;
    if profile==Profile::Passages {attach_passages(&tx,&mut docs,gen)?;}
    let (mut columns,head)=read_keys(&tx,&model,gen)?;
    tx.commit()?;
    drop(db);
    let identity=sha(&docs);
    let policy=select(profile,&mut docs,&mut columns,&head);
    drop(head);
    let order=plan_layout(&docs,&columns);
    ensure!(order.len()==docs.len() && order.iter().all(|&i|i<docs.len()),"invalid placement");
    let source_frame=doc_frame(&docs,&(0..docs.len()).collect::<Vec<_>>())?;
    let trial=doc_frame(&docs,&order)?;
    let (baseline,geometric)=(source_frame.len(),trial.len());
    let pages=if geometric<baseline {trial} else {source_frame};
    let (scores,stats)=pack_columns(&docs,&columns)?;
    let mut data=MAGIC.to_vec();
    data.push(profile as u8);
    put(&mut data,docs.len());
    data.extend_from_slice(&pages);
    data.extend_from_slice(&scores);
    let identity_columns=fingerprint(&columns);
    data.extend_from_slice(identity_columns.as_bytes());
    let (page_bytes,score_bytes)=(pages.len(),scores.len());
    drop(pages);
    drop(scores);
    let tag=blake3::hash(&data);
    data.extend_from_slice(tag.as_bytes());
    ensure!(data.len()<=MAX_FILE,"atlas size limit exceeded");
    // Match every column and every byte of metadata before publication.
    let check=Atlas::load(&data)?;
    ensure!(check.docs==docs && check.columns==columns,"atlas round trip mismatch");
    drop(check);
    let name=dir.file_name().context("invalid destination name")?.to_string_lossy();
    let parent=dir.parent().context("missing parent")?;
    fs::create_dir_all(parent)?;
    let stage=parent.join(format!(".{name}.atlas-{}",std::process::id()));
    fs::create_dir(&stage)?;
    let publish=(||->Result<()>{
        let mut f=fs::OpenOptions::new().create_new(true).write(true).open(stage.join("atlas.sft"))?;
        f.write_all(&data)?;
        f.sync_all()?;
        drop(f);
        ensure!(!dir.try_exists()?,"destination appeared during atlas build");
        fs::rename(&stage,dir)?;
        Ok(())
    })();
    if publish.is_err() {let _=fs::remove_dir_all(&stage);}
    publish?;
    Ok(json!({"profile":format!("{profile:?}"),"bytes":data.len(),"documents":docs.len(),
        "docs_sha256":identity,"bytes_per_document":data.len() as f64/docs.len() as f64,
        "columns_blake3":hex(identity_columns.as_bytes()),
        "document_bytes":page_bytes,"posting_bytes":score_bytes,"policy":policy,"coding":stats,
        "source_frame_bytes":baseline,"geometric_frame_bytes":geometric,"geometry_selected":geometric<baseline,
        "verified_operands":columns.len(),"verified_documents":docs.len()}))
}


fn excerpt(d:&Doc, plan:&Plan, anchors:&[String], inspect:bool, strict:bool,
           report:bool) -> (Option<evidence::Evidence>, String) {
    let mut proof=None;
    let mut snippet=String::new();
    if inspect {
        let digest=hex(&d.digest);
        let range=passage::excerpt_range(&d.display,anchors);
        if let Some(e)=evidence::inspect(plan,range.clone(),&d.title,&d.url,&d.display,
            &d.tier,digest.clone(),strict) {
            proof=Some(e);
            if !report {snippet=passage::render(&d.display,range);}
        } else {
            for (offset,quote) in &d.quotes {
                let range=passage::excerpt_range(quote,anchors);
                if let Some(mut e)=evidence::inspect(plan,range.clone(),&d.title,&d.url,quote,
                    "full",digest.clone(),true) {
                    e.rebase(*offset);
                    proof=Some(e);
                    if !report {snippet=passage::render(quote,range);}
                    break;
                }
            }
        }
        if proof.is_none() {
            if let Some((e,first))=evidence::separate(plan,&d.tier,&d.display,&d.quotes,digest) {
                proof=Some(e);
                if !report {snippet=first;}
            }
        }
    } else {
        snippet=passage::excerpt(&d.display,anchors);
        if snippet.is_empty() {
            if let Some((_,s))=d.quotes.first() {snippet=passage::excerpt(s,anchors);}
        }
    }
    (proof,snippet)
}

impl Atlas {
    fn rank(&self,plan:&Plan)->Result<(Vec<Candidate>,Vec<String>)> {
        let expr=plan.expression.as_ref().context("missing lexical query")?;
        ensure!(plan.filters.is_empty() && !plan.recent,"atlas requires unfiltered lexical terms");
        let atoms=plan.atoms()?;
        let mut missing=BTreeSet::<String>::new();
        let evaluation=matcher::evaluate_with(&atoms,expr,&self.lens,
            |_,_|bail!("unexpected position lookup"),|a|{
                ensure!(!a.prefix,"atlas does not store prefix expansions");
                let key=compile15::key(&a.terms,a.field).context("unsupported atlas field or phrase length")?;
                if let Some(list)=self.columns.get(&key) {return Ok(Some(list.clone()));}
                missing.insert(key);
                Ok(Some(Vec::new()))
            })?;
        let missing=missing.into_iter().collect::<Vec<_>>();
        // Never interpret absent coverage as proof of absence.
        if plan.has_exclusions && !missing.is_empty() {return Ok((Vec::new(),missing));}
        let mut ranked=Vec::with_capacity(evaluation.hits.len());
        let idf=evaluation.df.into_iter().map(|df|packed::inverse_frequency(self.docs.len() as u64,
            u64::from(df))).collect::<Vec<_>>();
        for hit in evaluation.hits {
            let d=&self.docs[hit.doc as usize];
            let norm=1.2*(0.25+0.75*d.len as f64/self.avg);
            let bm25=hit.frequencies.iter().map(|&(i,w)|idf[i]*packed::saturation(w,norm)).sum::<f64>();
            ranked.push(Candidate{id:i64::from(hit.doc)+1,bm25,score:bm25,timestamp:d.timestamp,
                quality:d.quality,pagerank:d.pagerank,seo:d.seo,..Candidate::default()});
        }
        order_prefix(&mut ranked,WINDOW);
        ranked.truncate(WINDOW);
        let now=store::now();
        for row in &mut ranked {row.score=row.bm25*row.boost(now);}
        let n=ranked.len();
        order_prefix(&mut ranked,n);
        Ok((ranked,missing))
    }

    fn result(&self,question:&str,limit:usize,report:bool,strict_only:bool)->Result<Value> {
        ensure!(question.len()<=2048 && (1..=100).contains(&limit),"invalid atlas query size or limit");
        let plan=Plan::parse(&Search{q:question.to_owned(),lexical:true,..Search::default()})?;
        let (ranked,missing)=self.rank(&plan)?;
        let mut anchors=plan.terms.clone();
        anchors.sort_by_key(|s|std::cmp::Reverse(s.len()));
        let mut urls=Vec::new();
        let mut strict=Vec::new();
        let mut hits=Vec::new();
        for c in &ranked {
            let d=&self.docs[c.id as usize-1];
            if urls.len()<limit {urls.push(&d.url);}
            let (proof,snippet)=excerpt(d,&plan,&anchors,report || strict_only,true,report);
            if proof.is_some() {strict.push(&d.url);}
            if !report && (!strict_only || proof.is_some()) {
                hits.push(json!({"id":c.id,"url":d.url,"title":d.title,"lang":d.lang,
                    "timestamp":d.timestamp,"score":c.score,"snippet":snippet,"evidence":proof}));
            }
            if (report && strict.len()==limit) || (!report && hits.len()==limit) {break;}
        }
        if report {Ok(json!({"urls":urls,"strict":strict,"missing":missing}))}
        else {Ok(json!({"results":hits,"candidates":ranked.len(),"partial":!missing.is_empty(),
            "missing":missing,"evidence_only":strict_only}))}
    }
}

pub fn run(dir:&Path,command:&Command)->Result<Value> {
    ensure!(!matches!(command,Command::Refresh),"refresh requires the live Atlas runtime");
    if let Command::Build{source,profile}=command {return build(dir,source,*profile);}
    let start=Instant::now();
    let data=read_file(&dir.join("atlas.sft"),MAX_FILE)?;
    let len=data.len();
    let atlas=Atlas::load(&data)?;
    drop(data);
    let load_ms=start.elapsed().as_secs_f64()*1000.;
    match command {
        Command::Check=>Ok(json!({"integrity":"ok","docs_sha256":sha(&atlas.docs),
            "documents":atlas.docs.len(),"columns":atlas.columns.len(),"bytes":len,
            "columns_blake3":hex(fingerprint(&atlas.columns).as_bytes()),
            "profile":format!("{:?}",atlas.profile),"load_ms":load_ms})),
        Command::Search{query,limit,evidence_only}=>atlas.result(query,*limit,false,*evidence_only),
        Command::Audit{questions,limit}=>{
            let input=String::from_utf8(read_file(questions,4<<20)?)?;
            let mut results=Vec::new();
            let mut ms=Vec::new();
            for line in input.lines() {
                ensure!(results.len()<4096 && !line.trim().is_empty(),"invalid audit query list");
                let timer=Instant::now();
                results.push(atlas.result(line,*limit,true,false)?);
                ms.push(timer.elapsed().as_secs_f64()*1000.);
            }
            ensure!(!ms.is_empty(),"no audit queries");
            ms.sort_by(f64::total_cmp);
            Ok(json!({"load_ms":load_ms,"queries":ms.len(),"lookup_ms":ms.iter().sum::<f64>(),
                "median_ms":ms[(ms.len()-1)/2],"p95_ms":ms[(ms.len()*95).div_ceil(100)-1],
                "results":results}))
        }
        Command::Build{..}|Command::Refresh=>unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn predictor_emits_only_requested_rows_in_posting_order()->Result<()> {
        let docs=[
            Doc{lang:"zz".into(),title:"OAK".into(),url:"https://x/oak".into(),
                display:"Oak OAK CAFÉ hidden".into(),quotes:vec![(99,"oak café".into())],
                ..Doc::default()},
            Doc{lang:"aa".into(),display:"oak unseen".into(),..Doc::default()},
        ];
        let order=score_order(&docs);
        assert_eq!(order,[1,0]);
        let mut index=HashMap::from([("oak",Rows::new()),("cafÉ",Rows::new()),
            ("café",Rows::new()),("missing",Rows::new())]);
        predictions(&docs,&order,&mut index)?;
        assert_eq!(index.len(),3);
        assert_eq!(index["oak"],[(0,5),(1,42)]);
        assert_eq!(index["cafÉ"],[(1,5)]);
        assert_eq!(index["café"],[(1,5)]);
        assert!(predictions(&docs,&[0,0],&mut index).is_err());
        assert!(predictions(&docs,&[0,2],&mut index).is_err());
        let columns=Columns::from([("oak".to_owned(),vec![(0,42),(1,5)]),
            ("cafÉ".to_owned(),vec![(0,5)]),(":1oak".to_owned(),vec![(0,25)])]);
        for ranked in [false,true] {
            let (bytes,_)=pack_ordered(&docs,&columns,1,ranked)?;
            let raw=Input(&bytes).frame()?;
            assert_eq!(unpack_columns(&raw,&docs)?,columns);
        }
        let bad=Columns::from([("oak".to_owned(),vec![(2,5)])]);
        assert!(pack_ordered(&docs,&bad,1,true).is_err());
        Ok(())
    }

    #[test]
    fn selective_scan_reads_v2_quote_modes_and_rejects_bad_frames()->Result<()> {
        let docs=[Doc{display:"oak é ê direct extra".into(),..Doc::default()}];
        // Construct the legacy wire records independently of the writer.
        // The last two accented keys share only the first byte of a scalar.
        let mut raw=vec![4];
        let mut record=|prefix:usize,suffix:&[u8],data:&[u8]| {
            put(&mut raw,prefix);
            blob(&mut raw,suffix);
            blob(&mut raw,data);
        };
        let literal=crate::codec16::encode(&[(0,5)],1)?;
        record(0,b"direct",&[&[0u8][..],literal.as_slice()].concat());
        record(0,b"oak",&[3,0]);
        record(0,"é".as_bytes(),&[&[4u8][..],literal.as_slice()].concat());
        record(1,&"ê".as_bytes()[1..],&[7,1,0,0]);
        let keys=prediction_keys(&raw[1..],4)?;
        assert_eq!(keys.len(),3);
        assert!(!keys.contains_key("direct"));
        let decoded=unpack_columns(&raw,&docs)?;
        for key in ["direct","oak","é","ê"] {assert_eq!(decoded[key],[(0,5)]);}
        for end in 0..raw.len() {assert!(unpack_columns(&raw[..end],&docs).is_err());}
        raw.push(0);
        assert!(unpack_columns(&raw,&docs).is_err());
        assert!(prediction_keys(&[1,1,b'a',1,3],1).is_err());
        assert!(prediction_keys(&[0,1,0xff,1,3],1).is_err());
        assert!(prediction_keys(&[0,1,b'a',0],1).is_err());
        let mut oversized=vec![0];
        blob(&mut oversized,&[b'a';512]);
        blob(&mut oversized,&[0,0]);
        put(&mut oversized,512);
        blob(&mut oversized,b"z");
        blob(&mut oversized,&[0,0]);
        assert!(prediction_keys(&oversized,2).is_err());
        Ok(())
    }

    #[test]
    fn fingerprint_covers_keys_ordinals_and_weights() {
        let f=|k:&str,d:u32,w:u32|fingerprint(&BTreeMap::from([(k.to_owned(),vec![(d,w)])]));
        let base=f("oak",0,5);
        assert_ne!(base,f("oaks",0,5));
        assert_ne!(base,f("oak",1,5));
        assert_ne!(base,f("oak",0,10));
    }
    #[test]
    fn refuses_corrupt_frames_and_overlong_integers() {
        let mut tmp=Vec::new();
        for n in [0,1,127,128,255,1_000_000] {put(&mut tmp,n);}
        let mut r=Input(&tmp);
        for n in [0,1,127,128,255,1_000_000] {assert_eq!(r.num(1_000_000).unwrap(),n);}
        assert!(Input(&[128,0]).num(255).is_err());
        assert!(Input(&[0xff;9]).num(MAX_FILE).is_err());
        assert!(Atlas::load(&[0;80]).is_err());
    }
}
