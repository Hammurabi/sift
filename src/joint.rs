//! Exact term-by-document slices for Boolean searches on frozen snapshots.
//! Each slice is complete or a sparse correction to compact TFs. Choose
//! using actual encoded bytes. Never mix approximate and exact operands.
use crate::{matcher::{self, Atom, Expr}, packed, reference::Corpus};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

type Row = (u32, u32); // zero-based global ordinal, fifths of an occurrence
const LINK: usize = 32;

#[derive(Default)]
struct Bits { bytes: Vec<u8>, pos: usize }
impl Bits {
    fn put(&mut self, n: u32, width: u32) {
        for s in (0..width).rev() {
            if self.pos % 8 == 0 { self.bytes.push(0); }
            self.bytes[self.pos / 8] |= (((n >> s) & 1) as u8) << (self.pos % 8);
            self.pos += 1;
        }
    }
    fn get(&mut self, width: u32) -> Result<u32> {
        ensure!(self.pos + width as usize <= self.bytes.len()*8, "truncated ordinal");
        let mut v = 0;
        for _ in 0..width {
            v = (v << 1) | u32::from((self.bytes[self.pos / 8] >> (self.pos % 8)) & 1);
            self.pos += 1;
        }
        Ok(v)
    }
}

// Recursive median inside a shrinking interval. A completely full interval
// costs zero bits. Truncated binary gives unused codes to the short branch.
fn write_ids(bits: &mut Bits, rows: &[Row], lo: u32, hi: u32) {
    if rows.is_empty() || hi-lo == rows.len() as u32 { return; }
    let m = rows.len()/2;
    let x = rows[m].0;
    let range = hi-lo-rows.len() as u32+1;
    let k = range.ilog2();
    let cut = (2u32 << k)-range;
    let d = x-lo-m as u32;
    if d < cut { bits.put(d,k); } else { bits.put(d+cut,k+1); }
    write_ids(bits,&rows[..m],lo,x);
    write_ids(bits,&rows[m+1..],x+1,hi);
}
fn read_ids(bits: &mut Bits, ids: &mut [u32], lo: u32, hi: u32) -> Result<()> {
    ensure!(hi>=lo && hi-lo>=ids.len() as u32, "invalid ordinal interval");
    if ids.is_empty() { return Ok(()); }
    if hi-lo == ids.len() as u32 {
        for (dst,id) in ids.iter_mut().zip(lo..hi) { *dst=id; }
        return Ok(());
    }
    let m = ids.len()/2;
    let range = hi-lo-ids.len() as u32+1;
    let k = range.ilog2();
    let cut = (2u32 << k)-range;
    let mut d=bits.get(k)?;
    if d>=cut { d=2*d+bits.get(1)?-cut; }
    let x=lo+m as u32+d;
    ids[m]=x;
    read_ids(bits,&mut ids[..m],lo,x)?;
    read_ids(bits,&mut ids[m+1..],x+1,hi)
}
pub(crate) fn encode(rows: &[Row], max: u32, patch: bool) -> Result<Vec<u8>> {
    ensure!(rows.windows(2).all(|p|p[0].0<p[1].0) &&
            rows.last().is_none_or(|r|r.0<max),"bad joint ordinals");
    let mut bits=Bits::default();
    write_ids(&mut bits,rows,0,max);
    let mut raw=Vec::new();
    for &(_,mut w) in rows {
        while w>=128 { raw.push((w as u8)|128); w>>=7; }
        raw.push(w as u8);
    }
    let zipped=zstd::bulk::compress(&raw,3)?;
    let mut out=vec![u8::from(patch) | (u8::from(zipped.len()<raw.len())<<1)];
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    out.extend_from_slice(&(bits.bytes.len() as u32).to_le_bytes());
    out.extend(bits.bytes);
    out.extend(if zipped.len()<raw.len() {zipped} else {raw});
    Ok(out)
}

pub(crate) fn decode(data: &[u8], max: u32) -> Result<Vec<Row>> {
    ensure!(data.len()>=9 && data[0]<=3,"invalid joint header");
    let n=u32::from_le_bytes(data[1..5].try_into()?);
    let bytes=u32::from_le_bytes(data[5..9].try_into()?) as usize;
    ensure!(n<=max && max<=1_000_000 && bytes<=data.len()-9,"invalid joint size");
    let mut bits=Bits{bytes:data[9..9+bytes].to_vec(),pos:0};
    let mut ids=vec![0;n as usize];
    read_ids(&mut bits,&mut ids,0,max)?;
    ensure!(bits.pos.div_ceil(8)==bytes,"trailing joint ordinals");
    let mut src=&data[9+bytes..];
    let decoded;
    if data[0]&2!=0 {
        decoded=zstd::bulk::decompress(src,5*n as usize)?;
        src=&decoded;
    }
    let mut out=Vec::with_capacity(ids.len());
    for id in ids {
        let mut v=0u64;
        let mut shift=0;
        loop {
            ensure!(shift<=28 && !src.is_empty(),"bad joint frequency");
            let b=src[0];
            src=&src[1..];
            v|=u64::from(b&127)<<shift;
            if b<128 { break; }
            shift+=7;
        }
        ensure!(v>0 || data[0]&1!=0,"empty full frequency");
        out.push((id,u32::try_from(v)?));
    }
    ensure!(src.is_empty(),"trailing joint frequencies");
    Ok(out)
}

fn difference(base: &[Row], full: &[Row]) -> Vec<Row> {
    let mut delta: BTreeMap<_,_> = base.iter().map(|r|(r.0,0)).collect();
    for &(d,w) in full {
        if base.binary_search(&(d,w)).is_ok() { delta.remove(&d); }
        else { delta.insert(d,w); }
    }
    delta.into_iter().collect()
}
fn apply(base: Vec<Row>, delta: Vec<Row>) -> Vec<Row> {
    let mut m:BTreeMap<_,_>=base.into_iter().collect();
    for (d,w) in delta {
        if w==0 { m.remove(&d); } else { m.insert(d,w); }
    }
    m.into_iter().collect()
}
fn tag(gen:i64, max:u32, term:&str, header:&[u8], data:&[u8], rows:&[Row])->[u8;16] {
    let mut h=blake3::Hasher::new();
    h.update(&gen.to_le_bytes()).update(&max.to_le_bytes()).update(term.as_bytes());
    h.update(header).update(data);
    for &(d,w) in rows { h.update(&d.to_le_bytes()).update(&w.to_le_bytes()); }
    let mut digest=[0;16];
    digest.copy_from_slice(&h.finalize().as_bytes()[..16]);
    digest
}

fn key(id:u32)->String { format!("{}{}", '$', id) }

pub(crate) fn build(teacher:&Connection, db:&Connection, terms:&[(String,u64)],
                    gen:i64, universe:usize, budget:usize) -> Result<Value> {
    let max=u32::try_from(universe)?;
    let mut write=db.prepare("INSERT INTO packed_champions VALUES(?1,?2,?3,?4)")?;
    let mut link=db.prepare("UPDATE packed_champions SET payload=CAST(?1 || payload AS BLOB) WHERE term=?2")?;
    let mut group=Vec::<u8>::new();
    let (mut block,mut spent,mut selected,mut patches,mut postings)=(0u32,0usize,0,0usize,0usize);
    let mut saved=0usize;
    let mut order=terms.iter().collect::<Vec<_>>();
    // Defer extremely common terms until ordinary terms have had a chance
    // to fit. This ordering never depends on queries.
    order.sort_by_key(|(_,df)| *df > (universe as u64/25).max(64));
    for (word,df) in order {
        if spent+LINK+9>budget { break; }
        let full=packed::exact_weights(teacher,word)?;
        ensure!(full.len() as u64==*df,"joint reference DF mismatch");
        let base=packed::exact_weights(db,word)?;
        let direct=encode(&full,max,false)?;
        let delta=encode(&difference(&base,&full),max,true)?;
        let patch=delta.len()<direct.len();
        let data=if patch {&delta} else {&direct};
        if spent+LINK+data.len()>budget { continue; }
        let restored=decode(data,max)?;
        ensure!(full==if patch {apply(base,restored)} else {restored},"joint round trip");
        if !group.is_empty() && group.len()+data.len()>65536 {
            write.execute(params![key(block),max,gen,&group])?;
            group.clear();
            block+=1;
        }
        let mut header=b"RJT1".to_vec();
        for x in [block,group.len() as u32,data.len() as u32] {
            header.extend_from_slice(&x.to_le_bytes());
        }
        let digest=tag(gen,max,word,&header,data,&full);
        header.extend_from_slice(&digest);
        ensure!(link.execute(params![header,word])?==1,"missing champion");
        group.extend_from_slice(data);
        spent+=LINK+data.len();
        selected+=1;
        postings+=full.len();
        patches+=usize::from(patch);
        saved+=direct.len()-data.len();
    }
    if !group.is_empty() {
        write.execute(params![key(block),max,gen,group])?;
        block+=1;
    }
    Ok(json!({"terms":selected,"patches":patches,"postings":postings,"groups":block,
        "saved_vs_direct":saved,"payload_bytes":spent,"budget_bytes":budget}))
}

pub(crate) fn split(bytes:&[u8])->Result<(Option<Vec<u8>>,&[u8])> {
    if !bytes.starts_with(b"RJT1") { return Ok((None,bytes)); }
    ensure!(bytes.len()>=LINK,"short joint link");
    Ok((Some(bytes[..LINK].to_vec()),&bytes[LINK..]))
}

fn read(db:&Connection, model:&Corpus, i:usize, word:&str)->Result<Vec<Row>> {
    let t=&model.terms[i];
    let header=t.joint.as_ref().context("missing joint link")?;
    let block=u32::from_le_bytes(header[4..8].try_into()?);
    let at=u32::from_le_bytes(header[8..12].try_into()?) as usize;
    let len=u32::from_le_bytes(header[12..16].try_into()?) as usize;
    let (max,gen,blob):(u32,i64,Vec<u8>)=db.prepare_cached(
        "SELECT c.universe,c.generation,c.payload FROM packed_champions c JOIN sift_mutation m
         ON m.visible=c.generation AND m.id=1 WHERE c.term=?")?
        .query_row([key(block)],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    ensure!(max as usize+1==model.lens.len() && at<=blob.len() && len<=blob.len()-at,
            "inconsistent joint page");
    let data=&blob[at..at+len];
    let mut rows=decode(data,max)?;
    if data[0]&1!=0 { rows=apply(packed::exact_weights(db,word)?,rows); }
    ensure!(Some(rows.len() as u64)==t.df && rows.iter().all(|&(d,_)|
            model.lens.get(d as usize+1).is_some_and(|&n|n>0)) &&
            tag(gen,max,word,&header[..16],data,&rows)==header[16..],"joint verification failed");
    Ok(rows)
}

pub(crate) fn evaluate(db:&Connection, atoms:&[Atom], expr:&Expr, model:&Corpus)
    -> Result<matcher::Evaluation> {
    matcher::evaluate_with(atoms,expr,&model.lens[1..],
        |_,_| bail!("unexpected joint phrase"), |atom| {
            let idx=atoms.iter().position(|a|a==atom).context("unbound joint term")?;
            if let Some(data)=&model.terms[idx].direct {
                return Ok(Some(crate::blocks15::decode(data,model)?));
            }
            if let Some(rows)=&model.terms[idx].phrase { return Ok(Some(rows.clone())); }
            Ok(Some(read(db,model,idx,&atom.terms[0])?))
        })
}

// A pair is a different coordinate from an AND. Only adjacent ordinals
// in the same indexed field contribute. Keep a direct, self-contained
// list for each selected pair so there is no query-time positional join.
fn phrase_key(a:&str,b:&str)->String { format!("^{a} {b}") }

pub(crate) fn phrases(teacher:&Connection, db:&Connection, terms:&[(String,u64)],
                      gen:i64, universe:usize, budget:usize)->Result<Value> {
    let max=u32::try_from(universe)?;
    let limit=(budget/29).min(32768);
    let mut write=db.prepare("INSERT INTO packed_champions VALUES(?1,?2,?3,?4)")?;
    let (mut spent,mut pairs,mut postings)=(0usize,0usize,0usize);
    if limit>0 {
        for ((a,b),rows) in packed::frequent_pairs(teacher,terms,limit)? {
            if spent+29>budget { break; }
            let name=phrase_key(&terms[a].0,&terms[b].0);
            let data=encode(&rows,max,false)?;
            let cost=20+data.len()+name.len();
            if spent+cost>budget { continue; }
            ensure!(decode(&data,max)?==rows,"phrase round trip");
            let mut blob=b"RPH1".to_vec();
            let digest=tag(gen,max,&name,&blob,&data,&rows);
            blob.extend_from_slice(&digest);
            blob.extend(data);
            write.execute(params![name,max,gen,blob])?;
            spent+=cost;
            pairs+=1;
            postings+=rows.len();
        }
    }
    Ok(json!({"pairs":pairs,"postings":postings,"payload_bytes":spent,"budget_bytes":budget}))
}

pub(crate) fn phrase(db:&Connection, model:&Corpus, words:&[String])->Result<Option<Vec<Row>>> {
    let name=phrase_key(&words[0],&words[1]);
    let row:Option<(u32,i64,Vec<u8>)>=db.prepare_cached(
        "SELECT c.universe,c.generation,c.payload FROM packed_champions c JOIN sift_mutation m
            ON m.visible=c.generation AND m.id=1 WHERE c.term=?")?
        .query_row([&name],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    let Some((max,gen,blob))=row else { return Ok(None); };
    ensure!(max as usize+1==model.lens.len() && blob.len()>=29 && blob.starts_with(b"RPH1") &&
            blob[20]&1==0,"invalid phrase record");
    let rows=decode(&blob[20..],max)?;
    ensure!(!rows.is_empty() && rows.iter().all(|&(d,_)|model.lens[d as usize+1]>0) &&
            tag(gen,max,&name,&blob[..4],&blob[20..],&rows)==blob[4..20],"phrase verification failed");
    Ok(Some(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_intervals_sparse_corrections_and_truncation()->Result<()> {
        for n in [1u32,3,7,31,100,257,1000,65537] {
            for step in [1,2,7,89,1024] {
                let rows=(0..n).step_by(step).map(|d|(d,if d%7==0 {u32::MAX} else {5})).collect::<Vec<_>>();
                let data=encode(&rows,n,false)?;
                assert_eq!(decode(&data,n)?,rows);
                assert!(decode(&data[..data.len()-1],n).is_err());
                let base=(0..n).step_by(13).map(|d|(d,5)).collect::<Vec<_>>();
                let patch=encode(&difference(&base,&rows),n,true)?;
                assert_eq!(apply(base,decode(&patch,n)?),rows);
            }
        }
        Ok(())
    }
}
