//! Context coding conditioned on a known per-page multiset. The encoder
//! and decoder learn separately, advancing only after agreeing on a word.
//! Context collisions can waste bits, never authorize a word by themselves.
use super::{Tree, L, SCALE, interval};
use anyhow::{ensure,Result};

const BITS:usize=20;
const MASK:usize=(1<<BITS)-1;
const DIST:[usize;4]=[1,2,4,8];

pub(super) struct Model {
    next:Vec<u32>,
    local:Vec<u32>,
    rates:[[[[u32;2];21];2];4],
}

fn hash(s:&str)->u32 {
    let v=s.bytes().fold(0x811c9dc5u32,|h,c|(h^u32::from(c)).wrapping_mul(0x01000193));
    v^(v>>16)
}

struct Channel<'a> {
    source:Option<&'a [usize]>,
    ranges:Vec<(u32,u32)>,
    stream:&'a [u8],
    state:u64,
}

impl Channel<'_> {
    fn emit(&mut self,offset:u64,freq:u64)->Result<()> {
        ensure!(freq>0 && offset+freq<=SCALE,"invalid prediction interval");
        if self.source.is_some() {
            if freq<SCALE {self.ranges.push((offset as u32,freq as u32));}
        } else {
            let slot=self.state%SCALE;
            ensure!(slot>=offset && slot<offset+freq,"prediction mismatch");
            self.state=self.state/SCALE*freq+slot-offset;
            while self.state<L {
                let Some((&b,rest))=self.stream.split_last() else {anyhow::bail!("short channel");};
                self.state=(self.state<<8)|u64::from(b);
                self.stream=rest;
            }
        }
        Ok(())
    }

    fn finish(self)->Vec<u8> {
        let mut state=L;
        let mut bytes=Vec::new();
        for (start,freq) in self.ranges.into_iter().rev() {
            let f=u64::from(freq);
            while state>=(L/SCALE*256)*f {
                bytes.push(state as u8);
                state>>=8;
            }
            state=(state/f)*SCALE+state%f+u64::from(start);
        }
        bytes.extend_from_slice(&(state as u32).to_le_bytes());
        bytes
    }
}

fn shift(tree:&mut Tree,word:usize,count:usize,add:bool) {
    let mut i=word+1;
    while i<tree.0.len() {
        if add {tree.0[i]+=count;} else {tree.0[i]-=count;}
        i+=i&i.wrapping_neg();
    }
}

impl Model {
    pub(super) fn new()->Self {
        Self{next:vec![0;MASK+1], local:vec![u32::MAX;MASK+1],rates:[[[[1,1];21];2];4]}
    }

    fn page(&mut self,keys:&[u32],counts:&[usize],io:&mut Channel<'_>)->Result<Vec<usize>> {
        ensure!(keys.len()==counts.len(),"missing alphabet");
        let mut left=counts.to_vec();
        let n=left.iter().sum::<usize>();
        ensure!(n<=SCALE as usize,"oversized alphabet");
        let mut tree=Tree::new(keys.len());
        for (i,&word) in keys.iter().enumerate() {
            self.local[word as usize&MASK]=i as u32;
            shift(&mut tree,i,left[i],true);
        }
        let mut ids=Vec::with_capacity(n);
        let mut recent=[0u32;8];
        for i in 0..n {
            let mut context=[0usize;4];
            let mut active=0;
            let mut h=0x9e3779b9u32;
            for k in 1..=i.min(8) {
                h=(h^recent[(i-k)&7]).rotate_left(11).wrapping_mul(0x85ebca6b);
                if k==DIST[active] {
                    context[active]=(h^(h>>14)) as usize&MASK;
                    active+=1;
                }
            }
            let mut rejected=[usize::MAX;4];
            let mut misses=0;
            let mut picked=None;
            let mut total=n-i;
            for j in (0..active).rev() {
                let guess=self.next[context[j]];
                let w=self.local[guess as usize&MASK] as usize;
                if w>=left.len() || keys[w]!=guess || left[w]==0 || rejected[..misses].contains(&w) {
                    continue;
                }
                if left[w]==total {picked=Some(w);break;}
                let bucket=(total/left[w]).ilog2() as usize;
                let rate=&mut self.rates[j][usize::from(misses!=0)][bucket];
                let hits=u64::from(rate[1]);
                let freq=SCALE*hits/(hits+u64::from(rate[0]));
                let yes=if let Some(source)=io.source {source[i]==w} else {io.state%SCALE<freq};
                if yes {io.emit(0,freq)?;} else {io.emit(freq,SCALE-freq)?;}
                rate[usize::from(yes)]+=1;
                if rate[0]+rate[1]>=1024 {
                    rate[0]=rate[0].div_ceil(2);
                    rate[1]=rate[1].div_ceil(2);
                }
                if yes {picked=Some(w);break;}
                rejected[misses]=w;
                total-=left[w];
                misses+=1;
            }
            let id=if let Some(w)=picked {w} else {
                // Remove only rejected guesses, for this symbol alone. Use
                // the remaining counts to code an exact escape, even when
                // no candidate in this context has been observed before.
                for &w in &rejected[..misses] {shift(&mut tree,w,left[w],false);}
                let (w,start)=if let Some(source)=io.source {
                    (source[i],tree.start(source[i]))
                } else {
                    let rank=((io.state%SCALE+1)*total as u64-1)/SCALE;
                    tree.select(rank as usize)
                };
                let (start,freq)=interval(start,left[w],total);
                io.emit(start,freq)?;
                for &w in &rejected[..misses] {shift(&mut tree,w,left[w],true);}
                w
            };
            for &slot in &context[..active] {self.next[slot]=keys[id];}
            recent[i&7]=keys[id];
            left[id]-=1;
            tree.update(id,false);
            ids.push(id);
        }
        Ok(ids)
    }
}

pub(super) fn round_trip(encoder:&mut Model,decoder:&mut Model,alphabet:&[&str],
                         counts:&[usize],ids:&[usize])->Result<usize> {
    let keys=alphabet.iter().map(|s|hash(s)).collect::<Vec<_>>();
    let mut writer=Channel{source:Some(ids),ranges:Vec::new(),stream:&[],state:L};
    encoder.page(&keys,counts,&mut writer)?;
    let wire=writer.finish();
    let (stream,state)=wire.split_at(wire.len()-4);
    let mut reader=Channel{source:None,ranges:Vec::new(),stream,
        state:u64::from(u32::from_le_bytes(state.try_into()?))};
    ensure!(decoder.page(&keys,counts,&mut reader)?==ids && reader.state==L && reader.stream.is_empty(),
            "context order mismatch");
    Ok(wire.len())
}

#[test]
fn different_bags_keep_the_same_context_model()->Result<()> {
    let (mut encoder,mut decoder)=(Model::new(),Model::new());
    let keys=["first","second","third","fourth","last","ماء"];
    for n in 0..100 {
        let mut counts=[0usize;6];
        let ids=(0..n*3).map(|i|(i+i/7+n/9)%keys.len()).collect::<Vec<_>>();
        for &id in &ids {counts[id]+=1;}
        round_trip(&mut encoder,&mut decoder,&keys,&counts,&ids)?;
    }
    Ok(())
}
