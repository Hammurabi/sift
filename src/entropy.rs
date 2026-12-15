//! Frozen, independent display frames. Admission is opt-in. Reading a frame
//! never depends on runtime settings, model servers, or previous requests.
use crate::tokens;
use anyhow::{ensure, Context, Result};
use std::sync::OnceLock;

pub(crate) const TAG: u8 = 0xeb;
const LIMIT: usize = 1536;
const HEADER: usize = 8;
const HUFFMAN: usize = 0;
const PLAIN: usize = 1;
const CONDITIONAL: usize = 2;
const DECIMAL: usize = 9;
const TYPES: usize = DECIMAL + 1;
const FAST: usize = 12; // direct prefix table for common words
const PREC: u32 = 22;  // one nonzero rANS frequency per token, even in the tail
const TOTAL: u32 = 1 << PREC;
const FLOOR: u32 = 1 << 23;
const _: () = assert!(LIMIT * (LIMIT + 1) / 2 * TYPES <= 1 << 24);

struct Book {
    lengths: &'static [u8],
    codes: Vec<u32>,    // IDs -> canonical code
    symbols: Vec<u32>,  // canonical order -> IDs
    first: [u32; 32],
    rank: [u32; 33],
    fast: Box<[u32]>,
    cdf: Vec<u32>,
    bins: Vec<u32>, // high 14 bits of an rANS slot -> first possible ID
}

impl Book {
    fn new(lengths: &'static [u8]) -> Option<Self> {
        if lengths.is_empty() || lengths.len() >= TOTAL as usize { return None; }
        let mut rank = [0u32; 33];
        for &len in lengths {
            if !(1..=31).contains(&len) { return None; }
            rank[usize::from(len) + 1] += 1;
        }
        let mut first = [0u32; 32];
        for i in 1..32 {
            rank[i+1] += rank[i];
            first[i] = (first[i-1] + rank[i] - rank[i-1]) << 1;
            if first[i] + rank[i+1] - rank[i] > (1u32 << i) { return None; }
        }
        if first[31] + rank[32] - rank[31] != 1 << 31 { return None; }

        let n = lengths.len();
        let mut codes = Vec::with_capacity(n);
        let mut symbols = vec![0; n];
        let mut fast = vec![0u32; 1 << FAST].into_boxed_slice();
        let mut cursor = rank;
        // Smooth the dyadic probabilities with a small rank-dependent prior.
        // Prefix normalization with one reserved slot per token guarantees
        // strict monotonicity without a floating-point or sorting dependency.
        let mut sum = 0u64;
        let mut cdf = Vec::with_capacity(n + 1);
        cdf.push(0);
        for (id,&len) in lengths.iter().enumerate() {
            let k = usize::from(len);
            let code = first[k] + (cursor[k] - rank[k]);
            codes.push(code);
            symbols[cursor[k] as usize] = id as u32;
            cursor[k] += 1;
            if k <= FAST {
                let d = FAST - k;
                let lo = (code as usize) << d;
                fast[lo..lo+(1<<d)].fill(((id as u32) << 5) | u32::from(len));
            }
            sum += (1u64 << (31-k)) + (1u64 << 24) / (id as u64 + 64);
            cdf.push(u32::try_from(sum).ok()?);
        }
        for (i, x) in cdf.iter_mut().enumerate() {
            *x = i as u32 + (u64::from(*x) * (TOTAL as usize-n) as u64 / sum) as u32;
        }
        let mut id=0;
        let mut bins=Vec::with_capacity(16385);
        for slot in (0..=TOTAL).step_by(256) {
            while id<n && cdf[id+1]<=slot { id+=1; }
            bins.push(id as u32);
        }
        Some(Self {lengths,codes,symbols,first,rank,fast,cdf,bins})
    }

    fn lookup(&self, prefix:u32) -> Result<(u32,u32)> {
        let quick = self.fast[(prefix >> (32-FAST)) as usize];
        if quick != 0 { return Ok((quick >> 5, quick & 31)); }
        for k in FAST+1..32 {
            let delta = (prefix >> (32-k)).wrapping_sub(self.first[k]);
            if delta < self.rank[k+1] - self.rank[k] {
                return Ok((self.symbols[(self.rank[k]+delta) as usize],k as u32));
            }
        }
        anyhow::bail!("invalid token prefix")
    }

    fn huffman(&self, ids:&[u32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(2*ids.len());
        let (mut buf, mut used) = (0u64,0u32);
        for &id in ids {
            let len = u32::from(self.lengths[id as usize]);
            buf = (buf << len) | u64::from(self.codes[id as usize]);
            used += len;
            while used >= 8 {
                used -= 8;
                bytes.push((buf >> used) as u8);
            }
        }
        if used != 0 { bytes.push((buf << (8-used)) as u8); }
        bytes
    }

    fn unhuffman(&self, bytes:&[u8], count:usize) -> Result<Vec<u32>> {
        let mut ids = Vec::with_capacity(count);
        let (mut buf, mut used, mut pos) = (0u64,0u32,0);
        for _ in 0..count {
            while used < 32 && pos < bytes.len() {
                buf = (buf << 8) | u64::from(bytes[pos]);
                used += 8;
                pos += 1;
            }
            let prefix = if used < 32 {buf << (32-used)} else {buf >> (used-32)};
            let (id,len) = self.lookup(prefix as u32)?;
            ensure!(used >= len, "truncated token prefix");
            ids.push(id);
            used -= len;
        }
        ensure!(pos==bytes.len() && used<8 && buf & ((1u64<<used)-1)==0, "invalid token padding");
        Ok(ids)
    }

    fn ans(&self, ids:&[u32], predictions:Option<&[Guess]>) -> Vec<u8> {
        let mut r = Writer::new(ids.len()*2);
        for (i,&id) in ids.iter().enumerate().rev() {
            let p = predictions.map_or(Guess::default(), |h|h[i]);
            if p.weight==0 || p.id!=id {
                let j = id as usize;
                r.put(PREC,self.cdf[j],self.cdf[j+1]-self.cdf[j]);
            }
            if p.weight!=0 {
                // Reverse order on write. The reader first decodes whether
                // the next ID equals the prediction, then an ID on misses.
                let hit = u32::from(p.weight);
                if id==p.id {r.put(8,0,hit);} else {r.put(8,hit,256-hit);}
            }
        }
        r.finish()
    }

    fn unans(&self, data:&[u8], count:usize, conditional:bool) -> Result<Vec<u32>> {
        let mut r = Reader::new(data)?;
        let mut history = History::new();
        let mut ids = Vec::with_capacity(count);
        for _ in 0..count {
            let p = if conditional {history.predict()} else {Guess::default()};
            let hit = u32::from(p.weight);
            let predicted = (r.state & 255) < hit;
            if hit!=0 {
                if predicted {r.pop(8,0,hit)?;} else {r.pop(8,hit,256-hit)?;}
            }
            let id = if predicted {p.id} else {
                let slot = r.state & (TOTAL-1);
                let bin = (slot >> 8) as usize;
                let lo = self.bins[bin] as usize;
                let hi = self.bins[bin+1] as usize;
                let j = if self.cdf[lo+1]>slot { lo } else {
                    lo + self.cdf[lo+1..=hi].partition_point(|&x|x<=slot)
                };
                r.pop(PREC,self.cdf[j],self.cdf[j+1]-self.cdf[j])?;
                j as u32
            };
            if conditional { history.observe(id); }
            ids.push(id);
        }
        r.end()?;
        Ok(ids)
    }
}

fn book(lang:usize) -> Option<&'static Book> {
    static BOOKS:[OnceLock<Option<Book>>;3] = [const {OnceLock::new()};3];
    BOOKS.get(lang)?.get_or_init(||Book::new(tokens::lengths(lang))).as_ref()
}

struct Writer { bytes:Vec<u8>, state:u32 }
impl Writer {
    fn new(size:usize)->Self {Self{bytes:Vec::with_capacity(size),state:FLOOR}}
    fn put(&mut self, bits:u32, start:u32, freq:u32) {
        while self.state >= ((FLOOR>>bits)<<8)*freq {
            self.bytes.push(self.state as u8);
            self.state >>= 8;
        }
        self.state = ((self.state/freq)<<bits) + self.state%freq + start;
    }
    fn finish(mut self)->Vec<u8> {
        self.bytes.extend_from_slice(&self.state.to_le_bytes());
        self.bytes
    }
}
struct Reader<'a> { bytes:&'a [u8], state:u32 }
impl<'a> Reader<'a> {
    fn new(stream:&'a [u8])->Result<Self> {
        ensure!(stream.len()>=4,"short token stream");
        let (bytes,last) = stream.split_at(stream.len()-4);
        let state = u32::from_le_bytes(last.try_into()?);
        ensure!((FLOOR..FLOOR*256).contains(&state),"invalid token state");
        Ok(Self{bytes,state})
    }
    fn pop(&mut self,bits:u32,start:u32,freq:u32)->Result<()> {
        let slot = self.state & ((1 << bits)-1);
        ensure!(slot>=start && slot-start<freq, "bad token interval");
        self.state = freq*(self.state>>bits) + (slot-start);
        while self.state<FLOOR {
            let (&byte,rest) = self.bytes.split_last().context("short token stream")?;
            self.bytes=rest;
            self.state=(self.state<<8) | u32::from(byte);
        }
        Ok(())
    }
    fn end(self)->Result<()> {
        ensure!(self.state==FLOOR && self.bytes.is_empty(),"invalid token stream end");
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Guess { id:u32, weight:u8 }
#[derive(Clone, Copy, Default)]
struct Slot { key:u64, guess:Guess }

// Each record starts with an empty prediction table. Index collisions
// discard a prediction but full key checks prevent spurious matches.
struct History { last:u64, table:[Slot;128] }
impl History {
    fn new()->Self {Self{last:0,table:[Slot::default();128]}}
    fn slot(key:u64)->usize { (key.wrapping_mul(0x9e3779b97f4a7c15)>>57) as usize }
    fn keys(&self)->[u64;2] { [self.last,self.last & 0xffff_ffff] }
    fn predict(&self)->Guess {
        for key in self.keys() {
            let s = self.table[Self::slot(key)];
            if key!=0 && key==s.key {return s.guess;}
        }
        Guess::default()
    }
    fn observe(&mut self,id:u32) {
        let keys = self.keys();
        for (i,key) in keys.into_iter().enumerate() {
            if key==0 || (i==0 && key==keys[1]) {continue;}
            let old = &mut self.table[Self::slot(key)];
            let weight = if old.key==key && old.guess.id==id {
                if old.guess.weight>=128 {224} else {128}
            } else if i==0 {32} else {4};
            *old=Slot{key,guess:Guess{id,weight}};
        }
        self.last = (self.last<<32) | (u64::from(id)+1);
    }
}

// Adaptive decimal strings. Preserve every leading zero, separator, sign,
// currency symbol and fraction. Model a digit's probability separately
// after 1, 2, 3, 4 or 5+ digits, and after each common punctuation mark.
const ALPHABET:&[u8;20]=b"0123456789.-/:, +%$;";
const ESC:usize=ALPHABET.len();
const DBITS:u32=12;
struct Decimal { rows:[[u16;ESC+1];17], context:usize }
impl Decimal {
    fn new()->Self {
        let mut row=[1;ESC+1];
        row[..10].fill(2);
        row[ESC]=2;
        Self{rows:[row;17],context:0}
    }
    // Map one byte to a CDF interval, or invert the same mapping on read.
    // Sum <= 32 + 2*1536, so each symbol always has at least one cell.
    fn step(&mut self, symbol:Option<usize>, slot:u32)->(usize,u32,u32) {
        let row = &mut self.rows[self.context];
        let total:u32=row.iter().map(|&v|u32::from(v)).sum();
        let target=((slot+1)*total-1)>>DBITS;
        let (mut sum,mut i)=(0u32,0usize);
        while i<ESC && symbol.map_or(sum+u32::from(row[i])<=target, |k|i<k) {
            sum+=u32::from(row[i]);
            i+=1;
        }
        let start=(sum<<DBITS)/total;
        let end=((sum+u32::from(row[i]))<<DBITS)/total;
        row[i]+=2;
        self.context=if i>=10 {i-4} else if self.context>=5 {if self.context==5 {5} else {1}} else {self.context+1};
        (i,start,end-start)
    }
}
fn numbers(input:&[u8])->Vec<u8> {
    let mut model=Decimal::new();
    let events:Vec<_>=input.iter().map(|&b|{
        let i=ALPHABET.iter().position(|&x|x==b).unwrap_or(ESC);
        model.step(Some(i),0)
    }).collect();
    let mut r=Writer::new(input.len()/2+8);
    for (&b,(i,start,freq)) in input.iter().zip(events).rev() {
        if i==ESC {r.put(8,u32::from(b),1);}
        r.put(DBITS,start,freq);
    }
    r.finish()
}
fn restore_numbers(data:&[u8],len:usize)->Result<String> {
    let mut r=Reader::new(data)?;
    let mut model=Decimal::new();
    let mut bytes=Vec::with_capacity(len);
    for _ in 0..len {
        let (i,start,freq)=model.step(None,r.state & ((1<<DBITS)-1));
        r.pop(DBITS,start,freq)?;
        let b=if i==ESC {
            let v=r.state & 255;
            r.pop(8,v,1)?;
            v as u8
        } else {ALPHABET[i]};
        bytes.push(b);
    }
    r.end()?;
    Ok(String::from_utf8(bytes)?)
}

// Since every token emits at least one byte, 1 <= count <= length.
// Enumerating the triangular set of legal (length,count) pairs leaves
// space for 10 methods within three bytes, including the language ID.
fn frame(text:&str, count:usize, ty:usize, payload:&[u8])->Vec<u8> {
    let n=text.len();
    let control=((n*(n-1)/2 + count-1)*TYPES + ty) as u32;
    let mut bytes=Vec::with_capacity(HEADER+payload.len());
    bytes.push(TAG);
    bytes.extend_from_slice(&control.to_le_bytes()[..3]);
    bytes.extend_from_slice(&[0;4]);
    bytes.extend_from_slice(payload);
    let hash=checksum(&bytes,text);
    bytes[4..8].copy_from_slice(&hash);
    bytes
}

fn checksum(frame:&[u8], text:&str)->[u8;4] {
    let mut h=blake3::Hasher::new();
    h.update(&[tokens::VERSION]);
    h.update(&frame[..4]);
    h.update(&frame[HEADER..]);
    h.update(text.as_bytes());
    h.finalize().as_bytes()[..4].try_into().unwrap()
}

pub(crate) fn encode_trial(text:&str)->Option<Vec<u8>> {
    let len=text.len();
    if !(1..=LIMIT).contains(&len) {return None;}
    let lang=tokens::language(text);
    let table=book(lang)?;
    let ids=tokens::encode(text);
    if ids.is_empty() || ids.len()>len || ids.iter().any(|&x|x as usize>=table.codes.len()) {return None;}
    let mut ty=lang*3+HUFFMAN;
    let mut count=ids.len();
    let mut payload=table.huffman(&ids);
    let plain=table.ans(&ids,None);
    if plain.len()<payload.len() {payload=plain;ty=lang*3+PLAIN;}
    let mut history=History::new();
    let mut hits=0;
    let guesses:Vec<_>=ids.iter().map(|&id|{
        let p=history.predict();
        if p.weight!=0 && p.id==id {hits+=1;}
        history.observe(id);
        p
    }).collect();
    if hits>0 {
        let data=table.ans(&ids,Some(&guesses));
        if data.len()<payload.len() {payload=data;ty=lang*3+CONDITIONAL;}
    }
    if 10*text.bytes().filter(u8::is_ascii_digit).count()>=3*len {
        let data=numbers(text.as_bytes());
        if data.len()<payload.len() {payload=data;ty=DECIMAL;count=len;}
    }
    Some(frame(text,count,ty,&payload))
}

pub(crate) fn decode(bytes:&[u8])->Result<String> {
    ensure!(bytes.len()>HEADER && bytes.len()<=HEADER+LIMIT*4 && bytes[0]==TAG,"invalid token frame");
    let ctrl=u32::from_le_bytes([bytes[1],bytes[2],bytes[3],0]) as usize;
    let pair=ctrl/TYPES;
    let ty=ctrl%TYPES;
    ensure!(pair<LIMIT*(LIMIT+1)/2,"invalid token frame size");
    let len=(1+(1+8*pair).isqrt())/2;
    let count=1+pair-len*(len-1)/2;
    let payload=&bytes[HEADER..];
    let text=if ty==DECIMAL {
        ensure!(count==len,"invalid decimal frame");
        restore_numbers(payload,len)?
    } else {
        let table=book(ty/3).context("invalid token book")?;
        let ids=match ty%3 {
            HUFFMAN=>table.unhuffman(payload,count)?,
            PLAIN=>table.unans(payload,count,false)?,
            _=>table.unans(payload,count,true)?,
        };
        tokens::decode(&ids,len)?
    };
    ensure!(text.len()==len && checksum(bytes,&text)==bytes[4..8],"token frame checksum mismatch");
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn predictions(ids:&[u32]) -> Vec<Guess> {
        let mut h=History::new();
        ids.iter().map(|&id|{
            let p=h.predict();
            h.observe(id);
            p
        }).collect()
    }

    #[test]
    fn frozen_rans_streams() -> Result<()> {
        // Independent fixtures also catch a matching encoder/decoder change
        // that would otherwise silently break records from earlier stores.
        let table = Book::new(&[1, 2, 3, 4, 4]).unwrap();
        let ids = [2, 0, 4, 2, 0, 3, 2, 0, 4, 2, 0, 4, 2, 0, 4, 2, 0];
        let plain = [38, 151, 218, 162, 145, 65, 49, 51, 6];
        let conditional = [0, 0, 140, 0, 203, 161, 248, 54, 2];
        assert_eq!(table.ans(&ids, None), plain);
        assert_eq!(table.ans(&ids, Some(&predictions(&ids))), conditional);
        assert_eq!(table.unans(&plain, ids.len(), false)?, ids);
        assert_eq!(table.unans(&conditional, ids.len(), true)?, ids);

        let text = "003.2300 +31,-7.9% USD";
        let decimal = [
            0, 204, 83, 85, 71, 99, 37, 251, 125, 89, 163, 28, 233, 50, 74, 48, 144, 174, 0,
        ];
        assert_eq!(numbers(text.as_bytes()), decimal);
        assert_eq!(restore_numbers(&decimal, text.len())?, text);
        Ok(())
    }

    #[test]
    fn prefix_edges_rans_and_conditioned_suffixes() -> Result<()> {
        // Complete canonical tree with every length through 31 bits, so
        // both the direct lookup and the long-code fallback are exercised.
        let book=Book::new(&[
            1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,
            18,19,20,21,22,23,24,25,26,27,28,29,30,31,31
        ]).unwrap();
        assert!(Book::new(&[1,1,1]).is_none());
        assert!(Book::new(&[1,2]).is_none());
        assert!(Book::new(&[0,2]).is_none());
        assert!(book.cdf.windows(2).all(|x|x[0]<x[1]));
        assert_eq!(book.cdf.last(),Some(&TOTAL));
        let mut rng=91u32;
        for n in (1..=127).chain([513,LIMIT]) {
            let v:Vec<_>=(0..n).map(|i| {
                rng=rng.wrapping_mul(1664525).wrapping_add(1013904223);
                if i%5<3 { (i%5) as u32 } else { rng>>27 }
            }).collect();
            let data=book.huffman(&v);
            assert_eq!(book.unhuffman(&data,n)?,v);
            assert!(book.unhuffman(&data[..data.len()-1],n).is_err());
            let predictions=predictions(&v);
            for mode in [None,Some(predictions.as_slice())] {
                let data=book.ans(&v,mode);
                assert_eq!(book.unans(&data,n,mode.is_some())?,v);
            }
        }
        // With alternating suffixes after [9,10], one in three predictions
        // misses. Distinct contexts should cost much less even than that.
        for (suffix, divisor) in [(10,2),(11,4)] {
            let repeated=[9,10,12,9,suffix,15].repeat(100);
            let conditional=book.ans(&repeated,Some(&predictions(&repeated)));
            assert!(conditional.len()<book.ans(&repeated,None).len()/divisor);
            assert_eq!(book.unans(&conditional,repeated.len(),true)?,repeated);
        }
        Ok(())
    }

    #[test]
    fn decimal_coder_preserves_presentation_and_every_byte() -> Result<()> {
        let samples=[
            "00000420 -72.3000 USD 2026-12-15T22:00:06Z +0.0045% $2,003.00".into(),
            "سعر 001.27 € ١٢٣٫٤٥ 2026-07-12".into(),
            "0".repeat(LIMIT),
            "9.85/03:10.00;-1200 ".repeat(60),
            (0..=255).map(|x|char::from(x as u8)).collect::<String>(),
        ];
        for text in samples {
            let payload=numbers(text.as_bytes());
            assert_eq!(restore_numbers(&payload,text.len())?,text);
            let record=frame(&text,text.len(),DECIMAL,&payload);
            assert_eq!(decode(&record)?,text);
            for n in 0..record.len() {
                assert!(decode(&record[..n]).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn real_text_roundtrips_without_writer_settings() -> Result<()> {
        assert!(encode_trial("").is_none());
        assert!(encode_trial(&"x".repeat(LIMIT+1)).is_none());
        for lang in 0..3 {
            let table=book(lang).context("bad embedded canonical table")?;
            let mut n=0;
            // Include IDs far beyond a 16-bit code.
            let sample:Vec<_>=(0..table.codes.len()).step_by(359).map(|i|i as u32).collect();
            assert_eq!(table.unhuffman(&table.huffman(&sample),sample.len())?,sample);
            for s in [
                "the cat jumped across the fence.",
                "اللُّغَةُ العَرَبِيَّةُ ٢٠٢٦ • Baghdad 12:45:09",
                "e\u{0301} \u{feff} test\0<a href=\"/T_0\">€3.00</a> 😀",
                "https://docs.example/api/v3/links?q=tok%2Bcase&offset=001",
                "PubMed DOI 10.1234/000123 observations. Observations repeated here.",
            ] {
                let ids=tokens::encode(s);
                let pred=predictions(&ids);
                for (kind,payload) in [
                    (HUFFMAN,table.huffman(&ids)),
                    (PLAIN,table.ans(&ids,None)),
                    (CONDITIONAL,table.ans(&ids,Some(&pred))),
                ] {
                    let record=frame(s,ids.len(),lang*3+kind,&payload);
                    assert_eq!(decode(&record)?,s);
                    assert_eq!(crate::text_codec::unpack(&record,"","")?,s);
                    assert!(decode(&record[..record.len()-1]).is_err());
                    let mut damaged=record.clone();
                    for i in 0..damaged.len() {
                        damaged[i]^=1<<((i+n)%8);
                        assert!(decode(&damaged).is_err());
                        damaged[i]=record[i];
                    }
                    n+=1;
                }
                let selected=encode_trial(s).context("missing token payload")?;
                assert_eq!(decode(&selected)?,s);
            }
        }
        let max="sift".repeat(LIMIT/4);
        assert_eq!(decode(&encode_trial(&max).unwrap())?,max);
        Ok(())
    }

    #[test]
    fn every_triangular_header_decodes_exactly() {
        for len in 1..=LIMIT {
            for count in 1..=len {
                let pair=len*(len-1)/2+count-1;
                let n=(1+(1+8*pair).isqrt())/2;
                assert_eq!(n,len);
                assert_eq!(1+pair-n*(n-1)/2,count);
            }
        }
    }

    #[test]
    #[ignore="diagnostic for token and numerical display compression"]
    fn measure_entropy_codec() -> Result<()> {
        use std::{hint::black_box, time::Instant};
        let docs:Vec<_>=(0..256).map(|n|match n%4 {
            0=>format!("Field notes from station {n}. This month's readings include rainfall, local temperatures and the predicted solar output. Previous readings appear on the next page."),
            1=>format!("في هذا التقرير نشرح كيف تتغير درجات الحرارة في بغداد في الصيف وما تعنيه القياسات اليومية لاستهلاك الكهرباء. المحطة رقم {n}."),
            2=>(0..28).map(|k|format!("{:04}-{:02}-{:02} {}.{:02}\n", 1990+k, k%12+1, k+1,n+k,(n*k)%100)).collect(),
            _=>format!("https://docs.example.com/manual/{n}/request?q=cache&offset={n} filters GET and POST results by URL, category and language."),
        }).collect();
        let mut wins=[0usize;4];
        let mut huff=0;
        let mut plain=0;
        let mut cond=0;
        let mut best=0;
        let mut zstd=0;
        let mut encoded=Vec::new();
        for s in &docs {
            let ids=tokens::encode(s);
            let table=book(tokens::language(s)).unwrap();
            huff+=HEADER+table.huffman(&ids).len();
            plain+=HEADER+table.ans(&ids,None).len();
            cond+=HEADER+table.ans(&ids,Some(&predictions(&ids))).len();
            let frame=encode_trial(s).unwrap();
            let method=u32::from_le_bytes([frame[1],frame[2],frame[3],0]) as usize % TYPES;
            wins[if method==DECIMAL {3} else {method%3}]+=1;
            assert_eq!(decode(&frame)?,*s);
            best+=frame.len();
            zstd+=crate::store::pack(s)?.len();
            encoded.push(frame);
        }
        const ROUNDS:usize=16;
        let start=Instant::now();
        for _ in 0..ROUNDS {for s in &docs {black_box(encode_trial(s).unwrap());}}
        let write=(docs.len()*ROUNDS) as f64/start.elapsed().as_secs_f64();
        let start=Instant::now();
        for _ in 0..ROUNDS {for b in &encoded {black_box(decode(b)?);}}
        let read=(docs.len()*ROUNDS) as f64/start.elapsed().as_secs_f64();
        println!("TOKEN docs={} zstd={zstd} huffman={huff} rans={plain} conditional={cond} best={best} wins={wins:?} encode/s={write:.0} decode/s={read:.0}",docs.len());
        Ok(())
    }
}
