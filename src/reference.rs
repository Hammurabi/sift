//! Optional shared corpus statistics for a compiled, sealed supplement.
//! Entry zero is unused. Costs scale with the largest document ID. This is
//! a bounded offline format, not a second always-on cache.
use crate::{matcher::{Atom,Expr},packed,tensor_score};
use anyhow::{ensure,Context,Result};
use rusqlite::{Connection,OptionalExtension};
use std::collections::{BTreeMap,BTreeSet};

const MAX_ID:usize=1_000_000;
pub(crate) struct Corpus {
    pub(crate) lens:Vec<u32>,
    pub(crate) joint:bool,
    quality:Vec<f64>,
    pub(crate) total:u64,
    pub(crate) avg:f64,
    pub(crate) terms:Vec<Term>,
    pub(crate) exclude:Vec<usize>,
}

#[derive(Default)]
pub(crate) struct Term {
    pub(crate) df:Option<u64>,
    pub(crate) weights:BTreeMap<i64,u32>,
    pub(crate) joint:Option<Vec<u8>>,
    pub(crate) direct:Option<Vec<u8>>,
    pub(crate) phrase:Option<Vec<(u32,u32)>>,
    membership:Vec<u8>,
}

// A separate exact bit vector stores document presence independently of
// frequency, score and positions. The prefix gets its own length and digest.
pub(crate) fn membership(max:usize,hits:&[(i64,f64)])->Result<Vec<u8>> {
    let mut bits=vec![0u8;max.div_ceil(8)];
    for &(id,_) in hits {
        ensure!(id>=1 && id as usize<=max,"membership ID out of range");
        let p=id as usize-1;
        bits[p/8]|=1<<(p%8);
    }
    let mut data=b"MEM1".to_vec();
    data.extend(zstd::bulk::compress(&bits,5)?);
    let block=seal(data);
    let mut bytes=b"RCM1".to_vec();
    bytes.extend_from_slice(&(block.len() as u32).to_le_bytes());
    bytes.extend(block);
    Ok(bytes)
}
impl Term {
    pub(crate) fn contains(&self,id:i64)->bool {
        let p=id as usize-1;
        self.membership[p/8] & (1<<(p%8))!=0
    }
}

fn seal(mut data:Vec<u8>)->Vec<u8> {
    data.extend_from_slice(&blake3::hash(&data).as_bytes()[..16]);
    data
}
fn checked<'a>(data:&'a [u8],magic:&[u8])->Result<&'a [u8]> {
    ensure!(data.len()>=magic.len()+16 && data.starts_with(magic),"bad reference record");
    let (body,tag)=data.split_at(data.len()-16);
    ensure!(&blake3::hash(body).as_bytes()[..16]==tag,"damaged reference record");
    Ok(&body[magic.len()..])
}
impl Corpus {
    pub(crate) fn new(lens:Vec<u32>,quality:Vec<f64>)->Result<Self> {
        ensure!(lens.len()==quality.len() && lens[0]==0,"invalid reference columns");
        ensure!(quality.iter().all(|v|(0.0..=1.0).contains(v)),"invalid reference quality");
        let total=lens.iter().filter(|&&n|n>0).count() as u64;
        ensure!(total>0,"empty reference lengths");
        let avg=lens.iter().map(|&v|u64::from(v)).sum::<u64>() as f64/total as f64;
        Ok(Self{lens,joint:false,quality,total,avg,terms:Vec::new(),exclude:Vec::new()})
    }
    pub(crate) fn build(db:&Connection,max:usize)->Result<Self> {
        ensure!(max<=MAX_ID,"split reference-score builds at one million document IDs");
        let lens=packed::original_lengths(db,max)?;
        let mut quality=vec![0.0;max+1];
        let mut query=db.prepare("SELECT id,quality FROM docs")?;
        let mut rows=query.query([])?;
        while let Some(row)=rows.next()? {
            let id=row.get::<_,u32>(0)? as usize;
            ensure!(lens.get(id).is_some_and(|&n|n>0),"missing original document");
            quality[id]=row.get(1)?;
        }
        Self::new(lens,quality)
    }
    pub(crate) fn len(&self,id:i64)->Result<u32> {
        self.lens.get(id as usize).copied().filter(|&v|v>0).context("invalid reference ordinal")
    }
    pub(crate) fn quality(&self,id:i64)->Result<f64> {
        self.len(id)?;
        Ok(self.quality[id as usize])
    }
    pub(crate) fn encode(&self)->Result<Vec<u8>> {
        let mut bytes=Vec::new();
        for v in &self.lens {bytes.extend_from_slice(&v.to_le_bytes());}
        for v in &self.quality {bytes.extend_from_slice(&v.to_le_bytes());}
        let mut out=b"RCL1".to_vec();
        out.extend(zstd::bulk::compress(&bytes,6)?);
        Ok(seal(out))
    }
    pub(crate) fn decode(max:usize,data:&[u8])->Result<Self> {
        ensure!((1..=MAX_ID).contains(&max),"invalid reference universe");
        let size=12*(max+1);
        let raw=zstd::bulk::decompress(checked(data,b"RCL1")?,size)?;
        ensure!(raw.len()==size,"truncated reference metadata");
        let (a,b)=raw.split_at(4*(max+1));
        let lens=a.chunks_exact(4).map(|p|u32::from_le_bytes(p.try_into().unwrap())).collect();
        let quality=b.chunks_exact(8).map(|p|f64::from_le_bytes(p.try_into().unwrap())).collect();
        Self::new(lens,quality)
    }
    pub(crate) fn encode_term(&self,df:u64,hits:&[(u32,f64)])->Result<Vec<u8>> {
        ensure!(df<=self.total && hits.len()<=256 && hits.len() as u64<=df,"invalid full DF");
        let mut data=b"RTF1".to_vec();
        data.extend_from_slice(&(df as u32).to_le_bytes());
        data.extend_from_slice(&(hits.len() as u16).to_le_bytes());
        tensor_score::pack_ids(self.lens.len()-1,hits,&mut data);
        let idf=packed::inverse_frequency(self.total,df);
        for &(doc,score) in hits {
            // Recover fifths of a weighted occurrence. The result is only
            // admitted if it reproduces the teacher's floating score exactly.
            let norm=1.2*(0.25+0.75*self.len(i64::from(doc)+1)? as f64/self.avg);
            let mut tf=(5.0*score*norm/(2.2*idf-score)).round() as u32;
            ensure!(tf>0 && packed::saturation(tf,norm)*idf==score,"inexact teacher frequency");
            while tf>=128 {data.push((tf as u8)|128); tf>>=7;}
            data.push(tf as u8);
        }
        Ok(seal(data))
    }
    fn term(&self,data:&[u8])->Result<Term> {
        let mut membership=Vec::new();
        let data=if data.len()>=8 && data.starts_with(b"RCM1") {
            let size=u32::from_le_bytes(data[4..8].try_into()?) as usize;
            ensure!(size<=data.len()-8,"bad membership size");
            let input=checked(&data[8..8+size],b"MEM1")?;
            let n=(self.lens.len()-1).div_ceil(8);
            membership=zstd::bulk::decompress(input,n)?;
            ensure!(membership.len()==n,"truncated membership");
            &data[8+size..]
        } else {data};
        let src=checked(data,b"RTF1")?;
        ensure!(src.len()>=6,"short reference list");
        let df=u32::from_le_bytes(src[..4].try_into()?) as u64;
        let count=u16::from_le_bytes(src[4..6].try_into()?) as usize;
        ensure!(df<=self.total && count<=256 && count as u64<=df,"bad reference counts");
        let mut input=&src[6..];
        let ids=tensor_score::unpack_ids(self.lens.len()-1,count,&mut input)?;
        let mut weights=BTreeMap::new();
        for doc in ids {
            let id=i64::from(doc)+1;
            self.len(id)?;
            let (mut value,mut shift)=(0u64,0);
            loop {
                ensure!(shift<=28 && !input.is_empty(),"bad reference integer");
                let x=input[0];
                input=&input[1..];
                value|=u64::from(x&127)<<shift;
                if x<128 {break}
                shift+=7;
            }
            ensure!(value>0 && weights.insert(id,u32::try_from(value)?).is_none(),"bad reference entry");
        }
        ensure!(input.is_empty(),"trailing reference data");
        let t=Term{df:Some(df),weights,membership,joint:None,phrase:None,direct:None};
        if !t.membership.is_empty() {
            ensure!(t.membership.iter().map(|b|u64::from(b.count_ones())).sum::<u64>()==df &&
                t.weights.keys().all(|&id|t.contains(id)),"inconsistent membership");
        }
        Ok(t)
    }
}

// A minus clause may admit new positives only after every excluded
// term has a complete, verified membership record. Never score exclusions.
fn disjunction(expr:&Expr,out:&mut Vec<usize>)->bool {
    match expr {
        Expr::Atom(i)=>{out.push(*i);true}
        Expr::Or(nodes)=>nodes.iter().all(|e|disjunction(e,out)),
        _=>false,
    }
}
pub(crate) fn load(db:&Connection,atoms:&[Atom],expr:&Expr,unquoted:bool)->Result<Option<Corpus>> {
    if std::env::var("SIFT_CHAMPIONS").as_deref()!=Ok("1") ||
       !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='packed_champions'")?.exists([])? {
        return Ok(None)
    }
    let mut stmt=db.prepare_cached(
        "SELECT c.universe,c.payload FROM packed_champions c JOIN sift_mutation m
            ON m.id=1 AND m.visible=c.generation WHERE c.term=?")?;
    let mut fetch=|key:&str|->Result<Option<(u32,Vec<u8>)>> {
        Ok(stmt.query_row([key],|r|Ok((r.get(0)?,r.get(1)?))).optional()?)
    };
    let Some((max,blob))=fetch("")? else {return Ok(None)};
    if let Some(raw)=blob.strip_prefix(b"SD15") {
        let mut model=Corpus::decode(max as usize,raw)?;
        let generation=db.query_row("SELECT visible FROM sift_mutation WHERE id=1",[],|r|r.get(0))?;
        for atom in atoms {
            let mut t=Term::default();
            if !atom.prefix {
                if let Some(key)=crate::compile15::key(&atom.terms,atom.field) {
                    if let Some(data)=crate::compile15::column(db,max,generation,&key)? {
                        t.df=Some(crate::blocks15::df(&data)?);
                        t.direct=Some(data);
                    }
                }
            }
            model.terms.push(t);
        }
        model.joint=!model.terms.is_empty() && model.terms.iter().all(|t|t.direct.is_some());
        return Ok(Some(model));
    }
    let mut model=Corpus::decode(max as usize,&blob)?;
    if atoms.len()==1 && matches!(expr,Expr::Atom(0)) && atoms[0].terms.len()==2 &&
       !atoms[0].prefix && atoms[0].field.is_none() {
        if let Some(rows)=crate::joint::phrase(db,&model,&atoms[0].terms)? {
            model.joint=true;
            model.terms.push(Term{df:Some(rows.len() as u64),phrase:Some(rows),..Term::default()});
            return Ok(Some(model));
        }
    }
    let mut pos=Vec::new();
    let mut neg=Vec::new();
    let expandable=unquoted && match expr {
        Expr::Not(left,right)=>disjunction(left,&mut pos) && disjunction(right,&mut neg),
        _=>disjunction(expr,&mut pos),
    } && !pos.is_empty() && pos.len()+neg.len()==atoms.len();
    let mut unique=BTreeSet::new();
    let mut complete=expandable && atoms.len()<=16;
    for atom in atoms {
        let mut t=Term::default();
        if atom.terms.len()==1 && atom.field.is_none() && !atom.prefix {
            let word=&atom.terms[0];
            complete &= unique.insert(word);
            if let Some((n,bytes))=fetch(word)? {
                ensure!(n==max,"inconsistent reference corpus");
                let (joint,bytes)=crate::joint::split(&bytes)?;
                if bytes.starts_with(b"RCP1") {
                    ensure!(bytes.len()>=32,"truncated membership reference");
                    if neg.contains(&model.terms.len()) {
                        let block=u32::from_le_bytes(bytes[4..8].try_into()?);
                        let at=u32::from_le_bytes(bytes[8..12].try_into()?) as usize;
                        let size=u32::from_le_bytes(bytes[12..16].try_into()?) as usize;
                        let (u,data)=fetch(&format!("@{block}"))?.context("missing membership page")?;
                        ensure!(u==max && at<=data.len() && size<=data.len()-at,"bad membership page");
                        let part=&data[at..at+size];
                        let mut h=blake3::Hasher::new();
                        h.update(&bytes[..16]).update(word.as_bytes()).update(part);
                        ensure!(&h.finalize().as_bytes()[..16]==&bytes[16..32],"wrong membership binding");
                        t=model.term(&[part,&bytes[32..]].concat())?;
                    } else {
                        t=model.term(&bytes[32..])?;
                    }
                } else {
                    t=model.term(bytes)?;
                }
                t.joint=joint;
            }
        }
        complete &= t.df.is_some();
        model.terms.push(t);
    }
    model.joint=unquoted && !atoms.is_empty() && atoms.len()<=16 &&
        model.terms.iter().all(|t|t.joint.is_some());
    if !model.joint && complete && neg.iter().all(|&i|!model.terms[i].membership.is_empty()) {
        for &i in &neg {model.terms[i].weights.clear();}
        model.exclude=neg;
    } else {
        for t in &mut model.terms { t.weights.clear(); }
    }
    Ok(Some(model))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn original_weights_and_sparse_ordinals()->Result<()> {
        let m=Corpus::new(vec![0,15,0,600,20000],vec![0.0,0.3,0.0,0.7,1.0])?;
        let blob=m.encode()?;
        let copy=Corpus::decode(4,&blob)?;
        assert_eq!(copy.quality(3)?,0.7);
        let hits=[(0,5),(2,232),(3,4500)].map(|(d,tf)|{
            let norm=1.2*(0.25+0.75*m.lens[d as usize+1] as f64/m.avg);
            (d,packed::saturation(tf,norm)*packed::inverse_frequency(3,3))
        });
        let mut bytes=m.encode_term(3,&hits)?;
        let term=copy.term(&bytes)?;
        assert_eq!(term.weights[&4],4500);
        assert!(copy.len(2).is_err());
        let mut extra=membership(4,&[(1,1.0),(3,2.0),(4,1.0)])?;
        extra.extend(bytes);
        bytes=extra;
        let t=copy.term(&bytes)?;
        assert!(t.contains(1) && t.contains(3) && t.contains(4) && !t.contains(2));
        let mut bad=bytes.clone();
        let k=14;
        bad[k]^=1;
        assert!(copy.term(&bad).is_err());
        bytes[7]^=1;
        assert!(copy.term(&bytes).is_err());
        Ok(())
    }
}
