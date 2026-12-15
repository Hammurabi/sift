//! Exact packed counters for candidate selection. Triples of projected
//! 16-bit codes and one support counter fit in a word. Each vote is a
//! distinct document. No supported draft has more than 32,768 documents.
//! Preserve the Misra–Gries event order and account for every collision.
use super::{Gram, MAX_CANDIDATES};
use std::hash::{BuildHasher, RandomState};

const MASK:u64=(1<<48)-1;

pub(super) fn key([a,b,c]:Gram)->u64 {
    (u64::from(a)<<32) | (u64::from(b)<<16) | u64::from(c)
}
fn gram(v:u64)->Gram {[(v>>32) as u16,(v>>16) as u16,v as u16]}

pub(super) struct Counts {
    salt:u64,
    table:Vec<u64>,
    used:usize,
    limit:usize,
}

impl Counts {
    pub(super) fn new(tokens:usize)->Self {
        // At most two incidences per token. Grow only to 2^21 entries
        // (16 MiB), even for a large mostly unique vocabulary.
        let limit=(2*tokens).clamp(1,MAX_CANDIDATES);
        let size=(limit+limit/5+1).next_power_of_two();
        Self {salt:RandomState::new().hash_one(tokens)|1,table:vec![0;size],used:0,limit}
    }
    #[inline]
    fn slot(&self,k:u64)->usize {
        // Random multiply-shift indexing. A slot match must verify all
        // three source codes, even when two hashes coincide.
        let bits=self.table.len().trailing_zeros();
        let mut i=(k.wrapping_mul(self.salt)>>(64-bits)) as usize;
        while self.table[i]!=0 && self.table[i]&MASK!=k {i=(i+1)&(self.table.len()-1);}
        i
    }
    pub(super) fn vote(&mut self,k:u64) {
        let i=self.slot(k);
        if self.table[i]!=0 {
            self.table[i]+=1u64<<48;
        } else if self.used<self.limit {
            self.table[i]=k|(1u64<<48);
            self.used+=1;
        } else {
            // Cancel one vote from all live keys and discard the incoming
            // vote. Rehash survivors to restore terminating empty slots.
            let reset=vec![0;self.table.len()];
            let old=std::mem::replace(&mut self.table,reset);
            self.used=0;
            for entry in old {
                if entry>>48>1 {
                    let i=self.slot(entry&MASK);
                    self.table[i]=entry-(1u64<<48);
                    self.used+=1;
                }
            }
        }
    }
    pub(super) fn entries(self)->impl Iterator<Item=(Gram,u32)> {
        self.table.into_iter().filter(|&v|v!=0).map(|v|(gram(v),(v>>48) as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn collisions_and_cancellation_preserve_support() {
        for limit in [1,2,7,29,400] {
            let mut reference=BTreeMap::<Gram,u32>::new();
            let mut counts=Counts::new(limit);
            counts.limit=limit;
            counts.salt=1; // Force every key into the same initial slot.
            for i in 0..4000u32 {
                let v=((i*i+77*i)%643) as u16;
                let g=if i%5==1 {[0,1,1]} else {[v,u16::MAX-v,2]};
                counts.vote(key(g));
                if let Some(s)=reference.get_mut(&g) {*s+=1;}
                else if reference.len()<limit {reference.insert(g,1);}
                else {reference.retain(|_,s|{*s-=1;*s>0});}
            }
            assert_eq!(counts.entries().collect::<BTreeMap<_,_>>(),reference);
        }
    }
}
