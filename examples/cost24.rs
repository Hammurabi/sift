//! Measure reversible word order on verified WET bodies without publishing
//! any additional bytes into a SIFT store. See benchmarks/cost24.py.
#[allow(dead_code)]
#[path="../src/tokenize.rs"]
mod tokenize;
#[path="order24/model.rs"]
mod model;

use anyhow::{ensure,Result};
use std::io::{BufRead,Read};
use serde_json::json;
use std::collections::HashMap;

const SCALE:u64=1<<20;
const L:u64=1<<24;

struct Tree(Vec<usize>);
impl Tree {
    fn new(n:usize)->Self {Self(vec![0;n+1])}

    fn update(&mut self,code:usize,increase:bool) {
        let mut i=code+1;
        while i<self.0.len() {
            if increase {self.0[i]+=1;} else {self.0[i]-=1;}
            i+=i&i.wrapping_neg();
        }
    }

    fn start(&self,mut code:usize)->usize {
        let mut sum=0;
        while code!=0 {sum+=self.0[code];code&=code-1;}
        sum
    }

    fn select(&self,mut rank:usize)->(usize,usize) {
        let original=rank;
        let mut base=0;
        let mut step=1usize<<self.0.len().ilog2();
        while step>0 {
            let i=base+step;
            if i<self.0.len() && self.0[i]<=rank {
                rank-=self.0[i];
                base=i;
            }
            step>>=1;
        }
        (base,original-rank)
    }
}

fn interval(start:usize,mass:usize,total:usize)->(u64,u64) {
    let edge=|n:usize|(n as u64*SCALE)/(total as u64);
    (edge(start),edge(start+mass)-edge(start))
}

// Pop one occurrence from a known bag without replacement. Encoding runs
// backwards, so we add it instead. The ideal score telescopes to the log
// of the multinomial coefficient. Floor both endpoints consistently.
fn encode(ids:&[usize],distinct:usize)->(Vec<u8>,Vec<usize>) {
    let mut support=Tree::new(distinct);
    let mut counts=vec![0usize;distinct];
    let mut out=Vec::new();
    let mut state=L;
    for (i,&word) in ids.iter().rev().enumerate() {
        let left=support.start(word);
        counts[word]+=1;
        support.update(word,true);
        let (start,freq)=interval(left,counts[word],i+1);
        while state>=(L/SCALE*256)*freq {
            out.push(state as u8);
            state>>=8;
        }
        state=(state/freq)*SCALE+state%freq+start;
    }
    out.extend_from_slice(&(state as u32).to_le_bytes());
    (out,counts)
}

fn decode(data:&[u8],mut counts:Vec<usize>)->Result<Vec<usize>> {
    ensure!(data.len()>=4,"short state");
    let (mut payload,last)=data.split_at(data.len()-4);
    let mut state=u32::from_le_bytes(last.try_into()?) as u64;
    let mut support=Tree::new(counts.len());
    let total=counts.iter().sum::<usize>();
    ensure!(total<=SCALE as usize && (L..256*L).contains(&state),"invalid dimensions");
    for (i,&f) in counts.iter().enumerate() {
        for _ in 0..f {support.update(i,true);}
    }
    let mut out=Vec::with_capacity(total);
    for n in (1..=total).rev() {
        let pos=state%SCALE;
        let rank=((pos+1)*n as u64-1)/SCALE;
        let (word,left)=support.select(rank as usize);
        let (start,freq)=interval(left,counts[word],n);
        state=state/SCALE*freq+pos-start;
        while state<L {
            let Some((&b,rest))=payload.split_last() else {anyhow::bail!("short permutation");};
            state=(state<<8)|u64::from(b);
            payload=rest;
        }
        support.update(word,false);
        counts[word]-=1;
        out.push(word);
    }
    ensure!(state==L && payload.is_empty(),"permutation mismatch");
    Ok(out)
}

fn put(out:&mut Vec<u8>,mut x:usize) {
    while x>=128 {out.push((x as u8)|128);x>>=7;}
    out.push(x as u8);
}

// A reversible alternative using a shared context for nearby repeated
// words. Encode the predecessor of each sorted suffix, with one unique
// end marker. Verify by stable occurrence ranking and LF traversal.
fn bwt(ids:&[usize],alphabet:usize,out:&mut Vec<u8>)->Result<()> {
    let n=ids.len()+1;
    let mut suffix=(0..n).collect::<Vec<_>>();
    let mut rank=ids.iter().map(|k|k+1).chain([0]).collect::<Vec<_>>();
    let mut width=1;
    while width<n {
        let key=|i:usize|(rank[i],rank.get(i+width).copied().unwrap_or_default());
        suffix.sort_unstable_by_key(|&i|key(i));
        let mut next=vec![0;n];
        for (r,ab) in suffix.windows(2).enumerate() {
            next[ab[1]]=if key(ab[0])==key(ab[1]) {next[ab[0]]} else {r+1};
        }
        rank=next;
        if rank[suffix[n-1]]==n-1 && suffix.windows(2).all(|p|rank[p[0]]!=rank[p[1]]) {break;}
        width*=2;
    }
    let mut starts=vec![0usize;alphabet+2];
    let mut last=Vec::with_capacity(n);
    for i in suffix {
        let symbol=if i==0 {0} else {ids[i-1]+1};
        starts[symbol+1]+=1;
        last.push(symbol);
    }
    for i in 1..starts.len() {starts[i]+=starts[i-1];}
    let mut links=Vec::with_capacity(n);
    let mut prev=0;
    for &w in &last {
        links.push(starts[w]);
        starts[w]+=1;
        let delta=w as i64-prev as i64;
        put(out,((delta<<1)^(delta>>63)) as usize);
        prev=w;
    }
    let mut cursor=0;
    for &v in ids.iter().rev() {
        ensure!(last[cursor]==v+1,"BWT mismatch");
        cursor=links[cursor];
    }
    ensure!(last[cursor]==0,"end marker mismatch");
    Ok(())
}

fn frame(bytes:&[u8])->Result<usize>{
    let packed=zstd::bulk::compress(bytes,9)?;
    ensure!(zstd::bulk::decompress(&packed,bytes.len())?==bytes,"compression mismatch");
    Ok(packed.len())
}

fn read(r:&mut impl Read,limit:usize)->Result<String> {
    let mut length=[0;4];r.read_exact(&mut length)?;
    let len=u32::from_le_bytes(length) as usize;
    ensure!(len<=limit,"oversized field");
    let mut bytes=vec![0;len];r.read_exact(&mut bytes)?;
    Ok(String::from_utf8(bytes)?)
}

fn main()->Result<()> {
    let mut input=std::io::stdin().lock();
    let (mut documents,mut tokens,mut body_tokens)=(0usize,0usize,0usize);
    let mut logfacts=vec![0f64];
    let (mut bag,mut text,mut contexts)=(Vec::new(),Vec::new(),Vec::new());
    let (mut permutations,mut ideal)=(0usize,0f64);
    let mut lengths=Vec::new();
    let (mut enc,mut dec)=(model::Model::new(),model::Model::new());
    let mut predicted=0usize;
    let mut pred_lengths=Vec::new();
    while !input.fill_buf()?.is_empty() {
        let url=read(&mut input,8192)?;
        let body=read(&mut input,512<<10)?;
        let title=body.trim_start().lines().next().unwrap_or("").chars().take(200).collect::<String>();
        let words=tokenize::stream_words(&body)?;
        let n=words.len();
        documents+=1;
        body_tokens+=n;
        tokens+=n+tokenize::stream_words(&url)?.len()+tokenize::stream_words(&title)?.len();
        while logfacts.len()<=n {
            let i=logfacts.len();
            logfacts.push(logfacts[i-1]+(i as f64).log2());
        }
        let mut alphabet=words.iter().map(String::as_str).collect::<Vec<_>>();
        alphabet.sort_unstable();alphabet.dedup();
        let loc=alphabet.iter().enumerate().map(|(i,&s)|(s,i)).collect::<HashMap<_,_>>();
        let mut ids=Vec::with_capacity(n);
        put(&mut text,n);
        for word in &words {
            ids.push(loc[word.as_str()]);
            text.extend_from_slice(word.as_bytes());text.push(0);
        }
        let (encoded,counts)=encode(&ids,alphabet.len());
        ideal+=logfacts[n]-counts.iter().map(|&f|logfacts[f]).sum::<f64>();
        put(&mut bag,alphabet.len());
        for (&s,&f) in alphabet.iter().zip(&counts) {
            bag.extend_from_slice(s.as_bytes());bag.push(0);put(&mut bag,f);
        }
        permutations+=encoded.len();
        put(&mut lengths,encoded.len());
        let nbytes=model::round_trip(&mut enc,&mut dec,&alphabet,&counts,&ids)?;
        predicted+=nbytes;
        put(&mut pred_lengths,nbytes);
        ensure!(decode(&encoded,counts)?==ids,"order round trip");
        bwt(&ids,alphabet.len(),&mut contexts)?;
    }
    let ans=permutations+frame(&lengths)?;
    let dict=frame(&bag)?;
    predicted+=frame(&pred_lengths)?;
    let last=frame(&contexts)?;
    println!("{}",json!({"documents":documents,"tokens":tokens,"body_tokens":body_tokens,
        "ideal_permutation_bits":ideal,"permutation_bytes":ans,"bag_bytes":dict,
        "predicted_order_bytes":predicted,"self_contained_predicted_bytes":predicted+dict,
        "bwt_order_bytes":last,"normalized_body_bytes":frame(&text)?,
        "self_contained_ans_bytes":ans+dict,"self_contained_bwt_bytes":last+dict}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_spelling_order()->Result<()> {
        for n in [0,1,7,256,1025,16384] {
            for m in [1,2,7,163] {
                let ids=(0..n).map(|k|if k%7==0 {k%m} else {(k*k+3)%m}).collect::<Vec<_>>();
                let (payload,counts)=encode(&ids,m);
                assert_eq!(decode(&payload,counts.clone())?,ids);
                assert!(decode(&payload[1..],counts).is_err());
                bwt(&ids,m,&mut Vec::new())?;
            }
        }
        Ok(())
    }
}
