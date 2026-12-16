//! Volatile index for the v6 snapshot. Body, title and URL occupy three
//! consecutive intervals per document. A posting needs just a monotone
//! ordinal on this tape. No term by document matrix is built or stored.
//! A 64-token directory maps back to the original field and position.
use super::{Doc,lexicon::{Lexicon, Word}};
use crate::tokenize;
#[cfg(test)]
use crate::store::Document;
use anyhow::{ensure, Result};
use foldhash::fast::RandomState;
use std::hash::BuildHasher;
use std::mem::size_of;

const FIELD: u32 = 30;
const STRIDE: usize = 64;
const END: u32 = u32::MAX;
const MAX_DOCS: usize = 1 << 16;
const MAX_TOKENS: usize = 1 << 24;
const MAX_WORDS: usize = 2_000_000;
const GROUP: usize = 12;

#[derive(Default,Clone,Copy)]
struct Chain {
    first: u32,
    last: u32,
    count: u32,
    log_sum: u32,
}

/// Each gap g >= 1 has a k-bit residue of g-1 and a positive quotient q.
/// Encode q using a zero prefix, a stop bit and the remaining binary digits.
/// The number of bits is 1 + k + 2*floor(log2(q)). Using log gap statistics
/// rather than an arithmetic mean keeps rare large jumps from dominating k.
/// No estimation error affects any reconstructed ordinal.
fn emit(chain: Chain, links: &[u32], out: &mut Vec<u8>) {
    if chain.count == 1 {
        out.extend_from_slice(&chain.first.to_le_bytes()[..3]);
        return;
    }
    let start = out.len();
    let k = (chain.log_sum / chain.count).saturating_sub(1);
    out.push(k as u8);
    let low = (1u32<<k)-1;
    let mut word = 0u64;
    let mut bits = 0;
    let mut base = 0;
    let mut pos = chain.first;
    while pos != END {
        let gap = pos-base;
        let q = 1 + (gap>>k);
        let b = q.ilog2();
        let rest = (((q ^ (1<<b)) as u64)<<k) | (gap & low) as u64;
        word |= ((rest << 1) | 1) << (bits+b);
        bits += 1+k+2*b;
        // At most 49 coded bits per gap and fewer than 8 pending bits.
        let n = (bits>>3) as usize;
        out.extend_from_slice(&word.to_le_bytes()[..n]);
        bits &= 7;
        word >>= n*8;
        base = pos+1;
        pos = links[pos as usize];
    }
    if bits != 0 { out.push(word as u8); }
    while out.len()-start < 4 { out.push(0); }
}

/// All data is constructed in this module. Padding consists only of zeros,
/// which cannot begin a complete code. Read up to eight bytes at a time.
#[inline]
fn visit(raw: &[u8], mut accept: impl FnMut(u32)) {
    if raw.len() == 3 {
        accept(u32::from_le_bytes([raw[0],raw[1],raw[2],0]));
        return;
    }
    let k = u32::from(raw[0]);
    let bytes = &raw[1..];
    let mut cursor = 0usize;
    let mut base = 0;
    while cursor < bytes.len()*8 {
        let rest = &bytes[cursor>>3..];
        let word = if let Some(chunk) = rest.first_chunk::<8>() {
            u64::from_le_bytes(*chunk)
        } else {
            let mut tail = [0u8;8];
            tail[..rest.len()].copy_from_slice(rest);
            u64::from_le_bytes(tail)
        } >> (cursor&7);
        if word == 0 { break; }
        let b = word.trailing_zeros();
        let high = 1u32 << (k+b);
        let suffix = (word >> (b+1)) as u32 & (high-1);
        let pos = base + (high-(1<<k)) + suffix;
        accept(pos);
        base = pos+1;
        cursor += (1+k+2*b) as usize;
    }
}

// A bijection on the first two bytes for any fixed suffix. A one-byte
// spelling uses a zero second byte. Tokens containing NUL are forbidden.
// With equal suffixes, the high 16 bits uniquely identify that prefix:
// multiplication by an odd number modulo 65536 and XOR are reversible.
// Carry those bits in the bucket number and high slot bits, so a hit
// only needs to store and compare the remaining bytes. This is exact
// even for full 64-bit hash collisions between different suffixes.
#[inline]
fn quotient(key:&RandomState, word:&[u8]) -> u64 {
    let prefix=u16::from_be_bytes([word[0],word.get(1).copied().unwrap_or(0)]);
    let mix=prefix.wrapping_mul(0x9e37);
    key.hash_one(&word[word.len().min(2)..]) ^ ((mix as u64)<<48)
}

#[inline]
fn tag(hash:u64, bits:u32) -> u32 {
    ((hash<<bits)>>32) as u32
}

pub(super) struct Index {
    hash: RandomState,
    buckets: Box<[u32]>,
    slots: Box<[u32]>,
    address: u32,
    bucket_bits: u32,
    quotient: bool,
    data: Box<[u8]>,
    starts: Box<[[u32;3]]>,
    hints: Box<[u16]>,
}

impl Index {
    #[cfg(test)]
    pub(super) fn restore(docs: &[Doc], tails: &[Vec<u8>]) -> Result<(Self, Vec<u32>)> {
        Self::restore_sized(docs,tails,0,0)
    }

    pub(super) fn restore_sized(docs: &[Doc], tails: &[Vec<u8>], words:usize, tokens:usize) -> Result<(Self, Vec<u32>)> {
        ensure!(docs.len() == tails.len(), "positional prefix/suffix count mismatch");
        Self::assemble(docs.iter().zip(tails).map(|(d,tail)| {
            (d.display.as_str(), d.title.as_str(), d.url.as_str(), tail.as_slice())
        }),words,tokens)
    }

    #[cfg(test)]
    pub(super) fn build(docs: &[Document]) -> Result<(Self, Vec<u32>)> {
        Self::assemble(docs.iter().map(|d| {
            (d.text.as_str(), d.title.as_str(), d.url.as_str(), &[][..])
        }),0,0)
    }

    fn assemble<'a>(docs: impl ExactSizeIterator<Item=(&'a str,&'a str,&'a str,&'a [u8])>,
                    words:usize,tokens:usize) -> Result<(Self, Vec<u32>)> {
        let n=docs.len();
        ensure!(n>0 && n<=MAX_DOCS && words<=MAX_WORDS && tokens<=MAX_TOKENS,"invalid positional extent");
        let mut chains=Lexicon::<Chain>::new(words);
        let mut links=Vec::<u32>::with_capacity(tokens);
        let mut starts=Vec::with_capacity(n+1);
        let mut lens=Vec::with_capacity(n);
        let mut hints=Vec::<u16>::with_capacity(tokens.div_ceil(STRIDE));
        for (doc,(display,title,url,tail)) in docs.enumerate() {
            let mut fields=[0u32;3];
            for (f,text) in [display,title,url].into_iter().enumerate() {
                fields[f]=links.len() as u32;
                let mut add=|s:&[u8]| {
                    let at=links.len() as u32;
                    links.push(END);
                    let chain=chains.intern(s);
                    if chain.count==0 {
                        chain.first=at;
                        chain.log_sum=(at+1).ilog2();
                    } else {
                        links[chain.last as usize]=at;
                        chain.log_sum+=(at-chain.last).ilog2();
                    }
                    chain.last=at;
                    chain.count+=1;
                };
                tokenize::visit_words(text,|s| add(s.as_bytes()))?;
                if f==0 && !tail.is_empty() {
                    std::str::from_utf8(tail)?;
                    for word in memchr::memchr_iter(b' ',tail).chain(std::iter::once(tail.len())).scan(0,|start,end| {
                        let w=&tail[*start..end];
                        *start=end+1;
                        Some(w)
                    }) {
                        ensure!(!word.is_empty() && word.len()<=32771 && !word.contains(&0),"invalid compact positional word");
                        add(word);
                    }
                }
                ensure!(links.len()<=MAX_TOKENS && chains.len()<=MAX_WORDS,"split large positional tape");
            }
            let length=links.len() as u32-fields[0];
            ensure!(length>0,"empty positional document");
            lens.push(length);
            starts.push(fields);
            hints.resize(links.len().div_ceil(STRIDE),doc as u16);
        }
        starts.push([links.len() as u32;3]);
        // Count into hash buckets, then permute directly in linear time.
        // The spelling check includes both the prefix and literal suffix.
        let Lexicon {hash,arena,mut table}=chains;
        let count=table.len().div_ceil(GROUP).next_power_of_two();
        let bucket_bits=count.ilog2();
        // At most 49 bits per gap, plus a header and a word separator.
        // Decide before writing. The final address mask can only use
        // fewer bits. Small dictionaries can keep the whole spelling.
        let bound=arena.len()+7*links.len()+2*table.len();
        let compact=count>=256 && bucket_bits+u32::try_from(bound)?.leading_zeros()>=16;
        let mut buckets=vec![0u32;count+1];
        // This is the final pass before consuming the hash table. No
        // probes or resizes of the construction dictionary follow it.
        for row in table.iter_mut() {
            if compact {row.hash=quotient(&hash,row.spelling(&arena));}
            buckets[Self::bucket(row.hash,count)+1]+=1;
        }
        for i in 1..=count {let prev=buckets[i-1];buckets[i]+=prev;}
        let mut names=vec![Word::<Chain>::default();table.len()];
        for row in table {
            let end=&mut buckets[Self::bucket(row.hash,count)+1];
            *end-=1;
            names[*end as usize]=row;
        }
        buckets.copy_within(1..,0);
        buckets[count]=names.len() as u32;
        let mut slots=Vec::with_capacity(names.len()+1);
        let mut data=Vec::with_capacity(arena.len()+links.len()*2+names.len()*2);
        for row in &names {
            slots.push(data.len() as u32);
            let name=row.spelling(&arena);
            data.extend_from_slice(if compact {&name[name.len().min(2)..]} else {name});
            data.push(0);
            emit(row.value,&links,&mut data);
        }
        ensure!(data.len()<u32::MAX as usize,"oversized positional payload");
        slots.push(data.len() as u32);
        let address=u32::MAX>>(data.len() as u32).leading_zeros();
        ensure!(!compact || bucket_bits+address.leading_zeros()>=16,"short prefix tag");
        for (slot,row) in slots.iter_mut().zip(names) {
            *slot|=tag(row.hash,bucket_bits) & !address;
        }
        Ok((Self{hash,buckets:buckets.into_boxed_slice(),slots:slots.into_boxed_slice(),address,
            bucket_bits,quotient:compact,
            data:data.into_boxed_slice(),starts:starts.into_boxed_slice(),hints:hints.into_boxed_slice()},lens))
    }

    #[inline]
    fn bucket(key: u64, count: usize) -> usize {
        ((key as u128 * count as u128) >> 64) as usize
    }

    #[inline]
    fn get(&self, term:&str) -> Option<&[u8]> {
        let spelling=term.as_bytes();
        if spelling.is_empty() || spelling.contains(&0) { return None; }
        let (hash,spelling)=if self.quotient {
            (quotient(&self.hash,spelling), &spelling[spelling.len().min(2)..])
        } else {(self.hash.hash_one(spelling),spelling)};
        let proof=tag(hash,self.bucket_bits);
        let b=Self::bucket(hash,self.buckets.len()-1);
        for i in self.buckets[b] as usize..self.buckets[b+1] as usize {
            let slot=self.slots[i];
            if (slot^proof) & !self.address != 0 { continue; }
            let lo=(slot&self.address) as usize;
            let hi=(self.slots[i+1]&self.address) as usize;
            let row=&self.data[lo..hi];
            if row.get(spelling.len())==Some(&0) && row.starts_with(spelling) {
                return Some(&row[spelling.len()+1..]);
            }
        }
        None
    }

    pub(super) fn length(&self, term:&str)->usize {self.get(term).map_or(0,|s|s.len())}

    #[inline]
    fn positions(&self,raw:&[u8],mut hit:impl FnMut(u32,u32,u32)) {
        visit(raw,|pos| {
            let mut d=self.hints[pos as usize/STRIDE] as usize;
            while self.starts[d+1][0]<=pos {d+=1;}
            let start=self.starts[d];
            let f=usize::from(pos>=start[1])+usize::from(pos>=start[2]);
            hit(d as u32,f as u32,pos-start[f]);
        });
    }

    pub(super) fn lookup(&self,term:&str,lens:&[u32])->Result<Vec<(u32,Vec<u32>)>> {
        ensure!(lens.len()+1==self.starts.len(),"positional shard length mismatch");
        let mut rows=Vec::<(u32,Vec<u32>)>::new();
        if let Some(raw)=self.get(term) {
            self.positions(raw,|doc,f,p| {
                let v=(f<<FIELD)|p;
                if let Some(row)=rows.last_mut().filter(|r|r.0==doc) {row.1.push(v);}
                else {rows.push((doc,vec![v]));}
            });
        }
        Ok(rows)
    }

    pub(super) fn frequencies(&self,term:&str,lens:&[u32],field:Option<u32>)->Result<Vec<(u32,u32)>> {
        ensure!(lens.len()+1==self.starts.len() && field.is_none_or(|f|f<3),"invalid positional frequency request");
        let mut rows=Vec::<(u32,u32)>::new();
        if let Some(raw)=self.get(term) {
            self.positions(raw,|doc,f,_| {
                if field.is_some_and(|keep|keep!=f) {return;}
                let weight=[5,25,2][f as usize];
                if let Some(row)=rows.last_mut().filter(|r|r.0==doc) {row.1+=weight;}
                else {rows.push((doc,weight));}
            });
        }
        Ok(rows)
    }

    pub(super) fn bytes(&self)->usize {
        size_of::<Self>()+4*(self.buckets.len()+self.slots.len())+self.data.len()
            +self.starts.len()*12+self.hints.len()*2
    }
}
#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn absolute_gaps_resist_bursts_and_power_boundaries() {
        let mut links=vec![END;1<<20];
        let mut seed=42u32;
        for n in 1..=600 {
            let mut offsets=Vec::<u32>::new();
            let mut chain=Chain::default();
            let mut at=0u32;
            for j in 0..n {
                seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let gap=match j%7 {
                    0=>seed%3,1=>seed%10000,2=>1<<(seed%14),3=>0,_=>seed%51
                };
                at+=gap;
                if at>=links.len() as u32 {break;}
                if j==0 {chain.first=at;} else {links[chain.last as usize]=at;}
                chain.log_sum+=(gap+1).ilog2();
                chain.count+=1;
                chain.last=at;
                links[at as usize]=END;
                offsets.push(at);
                at+=1;
            }
            let mut bytes=Vec::new();
            emit(chain,&links,&mut bytes);
            let mut recovered=Vec::new();
            visit(&bytes,|p|recovered.push(p));
            assert_eq!(recovered,offsets);
        }
    }

    #[test]
    fn recovered_suffix_matches_full_input_in_each_field() -> Result<()> {
        let source = [
            Document { text: "Café école école الشرق and café".into(),
                title: "École plus".into(), url: "https://host/cafe".into(), ..Document::default() },
            Document { text: "alpha alpha".into(), url: "alpha".into(), ..Document::default() },
            Document { text: "untouched text".into(), title: "text".into(), ..Document::default() },
        ];
        let mut docs = Vec::new();
        let mut tails = Vec::new();
        for (d, display) in source.iter().zip(["Café école", "", "untouched text"]) {
            let words = tokenize::stream_words(&d.text)?;
            let lead = tokenize::stream_words(display)?;
            assert!(words.starts_with(&lead));
            tails.push(words[lead.len()..].join(" ").into_bytes());
            docs.push(Doc {display:display.into(),title:d.title.clone(),url:d.url.clone(),
                ..Doc::default()});
        }
        let (original, lengths) = Index::build(&source)?;
        let (restored, recovered) = Index::restore(&docs, &tails)?;
        assert_eq!(lengths, recovered);
        for word in ["cafe","ecole","الشرق","and","plus","https","host","alpha","untouched","text"] {
            assert_eq!(original.lookup(word, &lengths)?, restored.lookup(word, &recovered)?);
            for field in [None,Some(0),Some(1),Some(2)] {
                assert_eq!(original.frequencies(word, &lengths,field)?,
                           restored.frequencies(word, &recovered,field)?);
            }
        }
        assert_eq!(restored.lookup("ecole", &recovered)?, vec![(0, vec![1,2,1 << FIELD])]);
        assert_eq!(restored.lookup("alpha", &recovered)?, vec![(1, vec![0,1,2 << FIELD])]);
        Ok(())
    }

    #[test]
    fn malformed_suffix_is_rejected() {
        let docs = [Doc {display:"alpha".into(), ..Doc::default()}];
        assert!(Index::restore(&docs, &[]).is_err());
        for invalid in [b" a".to_vec(), b"a ".to_vec(), b"a  b".to_vec(),
                        b"a\0b".to_vec(), vec![0xff], vec![b'x';32772]] {
            assert!(Index::restore(&docs, &[invalid]).is_err());
        }
    }

    #[test]
    fn exact_field_positions_and_weighted_frequencies() -> Result<()> {
        let docs = [
            Document { text: "alpha alpha alpha beta".into(), title: "alpha alpha beta".into(),
                       url: "alpha/beta".into(), ..Document::default() },
            Document { url: "alpha/beta".into(), ..Document::default() },
            Document { text: "alpha".into(), title: "beta".into(), ..Document::default() },
        ];
        let (index, lens) = Index::build(&docs)?;
        assert_eq!(lens, [9, 2, 2]);
        assert_eq!(index.lookup("alpha", &lens)?, vec![
            (0, vec![0,1,2,1<<30,(1<<30)+1,2<<30]), (1, vec![2<<30]), (2, vec![0]),
        ]);
        assert_eq!(index.frequencies("alpha", &lens, None)?, [(0,67),(1,2),(2,5)]);
        assert_eq!(index.frequencies("alpha", &lens, Some(1))?, [(0,50)]);
        assert_eq!(index.frequencies("alpha", &lens, Some(2))?, [(0,2),(1,2)]);
        assert_eq!(index.frequencies("alpha", &lens, Some(0))?, [(0,15),(2,5)]);
        assert!(index.lookup("alpha", &lens[..2]).is_err());
        assert!(index.frequencies("alpha", &lens, Some(3)).is_err());
        Ok(())
    }

    #[test]
    fn reject_tag_collisions_by_exact_spelling() -> Result<()> {
        let docs = [Document { text: "café cafes cat café ca catfish".into(), ..Document::default() }];
        let (mut index, lens) = Index::build(&docs)?;
        assert_eq!(index.buckets.len(), 2);
        // Keep only addresses so all present and absent words have the
        // same tag, even on a new process with a different hash seed.
        for slot in &mut index.slots { *slot &= index.address; }
        index.address = u32::MAX;
        for miss in ["", "c", "caf", "cafez", "fish", "cat\0", "catf"] {
            assert_eq!(index.length(miss), 0);
            assert!(index.lookup(miss, &lens)?.is_empty());
        }
        assert_eq!(index.lookup("cafe", &lens)?, [(0,vec![0,3])]);
        assert_eq!(index.lookup("cafes", &lens)?, [(0,vec![1])]);
        assert_eq!(index.lookup("ca", &lens)?, [(0,vec![4])]);
        assert_eq!(index.lookup("catfish", &lens)?, [(0,vec![5])]);
        Ok(())
    }

    #[test]
    fn reversible_prefix_in_bucket_and_slot() -> Result<()> {
        let hash=RandomState::default();
        let mut seen=vec![false;1<<16];
        // Test the threshold exactly. Eight bits in each of the bucket and tag.
        for a in 1..=255u8 {
            for b in 0..=255u8 {
                let word=[a,b];
                let h=quotient(&hash,if b==0 {&word[..1]} else {&word});
                let id=(Index::bucket(h,256)<<8) | (tag(h,8)>>24) as usize;
                assert!(!std::mem::replace(&mut seen[id],true));
            }
        }
        let mut text=(0..4096).map(|i|format!("ab{i}")).collect::<Vec<_>>();
        text.extend(["b","aa","áé","東京","بغداد"].map(String::from));
        let src=[Document {text:text.join(" "),..Document::default()}];
        let (index,lens)=Index::build(&src)?;
        assert!(index.quotient);
        for i in 0..4096u32 {
            assert_eq!(index.lookup(&format!("ab{i}"),&lens)?,[(0,vec![i])]);
            assert!(index.lookup(&format!("cd{i}"),&lens)?.is_empty());
        }
        for word in ["b","aa","ae","東京","بغداد"] {
            assert_eq!(index.lookup(word,&lens)?.len(),1);
        }
        for word in ["a","bb","ba","東","東京語","تغداد","a\0"] {
            assert!(index.lookup(word,&lens)?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn dense_and_sparse_lists_across_full_range() -> Result<()> {
        let rare = "x".repeat(1500);
        let mut docs = (0..4096).map(|i| Document {
            title: "جامعة بغداد".into(), url: format!("host/{i}"),
            text: "word ".repeat(i%93), ..Document::default()
        }).collect::<Vec<_>>();
        docs[777].text.push_str(&rare);
        let (index,lens) = Index::build(&docs)?;
        assert!(index.bytes() > index.length("word"));
        assert_eq!(index.lookup(&rare, &lens)?, [(777,vec![777%93])]);
        assert_eq!(index.frequencies("جامعة", &lens, None)?.len(), docs.len());
        let positions = index.lookup("word", &lens)?;
        let weights = index.frequencies("word", &lens, None)?;
        assert_eq!(positions.len(), docs.len()-docs.len().div_ceil(93));
        assert_eq!(positions.len(), weights.len());
        for ((doc, offsets), weight) in positions.into_iter().zip(weights) {
            assert_eq!(offsets, (0..doc%93).collect::<Vec<_>>());
            assert_eq!(weight, (doc, (doc%93)*5));
        }
        for i in 0..docs.len() {
            assert_eq!(index.lookup(&i.to_string(), &lens)?, [(i as u32,vec![(2<<30)+1])]);
        }
        Ok(())
    }
}
