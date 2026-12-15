//! Independent impact and position streams. Each block restarts IDs at
//! an aligned ordinal, so a frequency-only scan can jump to the next
//! block without reading any position code or the skipped integer stream.
//! The enclosing lexicon page authenticates both streams including skips.
use super::*;
use anyhow::Context;

// Legacy 03 means n=1, and its following six-bit position code 63 is
// reserved. The prefix cannot collide with a singleton or valid old list.
pub(super) const TAG: &[u8] = &[3, 255, 7];
pub(crate) const WIDTH: usize = 512;
const HEADER: usize = 13;
const BLOCKED: u8 = 16;
const FACTORED: u8 = 32;
const CODED: u8 = 64;

#[path = "positions12.rs"]
mod compact;

#[derive(Clone, Copy)]
struct Layout {
    common: u32,
    singles: bool,
    ids: Code,
    dense: bool,
    positions: [Code; 2],
    factor: Option<u32>,
}

fn bits(data: &[u8]) -> Reader<'_> {
    Reader {bytes:data, word:0, bits:0}
}

fn code_byte(c:Code) -> u8 {
    match c {
        Code::Fixed(k) => k as u8,
        Code::Split(k) => 32+k as u8,
        Code::Rice(k) => 64+k as u8,
    }
}

fn from_byte(b:u8, width:u8) -> Result<Code> {
    let k=b&31;
    Ok(match b>>5 {
        0 if k<=width => Code::Fixed(k as u32),
        1 if k+1<width => Code::Split(k as u32),
        2 if k<width => Code::Rice(k as u32),
        _ => anyhow::bail!("invalid stream integer code"),
    })
}

// Reuse the exact cost model and field histograms already computed by the
// legacy encoder. Only called for sufficiently long non-singleton lists.
fn describe(old:&[u8]) -> Result<Layout> {
    let mut r=bits(&old[1..]);
    let common=u32::from((old[0]>>2)&7);
    let singles=old[0]&32!=0;
    r.gamma()?;
    let width=r.take(5)?;
    let mut first=r.take(6)?;
    let dense=first==COMBINATIONS;
    let ids=if dense || first==RICE_IDS {
        first=r.take(6)?;
        if dense {Code::Fixed(0)} else {Code::Rice(width)}
    } else { Code::read(&mut r,16,width)? };
    let mut positions=[Code::Fixed(0);2];
    if common==0 || common&1!=0 {
        positions[0]=Code::read(&mut r,SHIFT,first)?;
        if common!=1 {first=r.take(6)?;}
    }
    if common!=1 {positions[1]=Code::read(&mut r,SHIFT,first)?;}
    Ok(Layout{common,singles,ids,dense,positions,factor:None})
}

// For a term that appears once in one field per matching document, the
// document x position incidence matrix is often a common column plus a
// sparse residual. A majority vote proposes the column in constant space.
// Every exception still carries its original offset. Never infer a match.
fn factor_column(posts: &[Posting], shape: Layout, ordinary: usize) -> Option<Vec<u8>> {
    if !shape.singles || !shape.common.is_power_of_two() || ordinary < 64 { return None; }
    let mut candidate = 0;
    let mut votes = 0;
    for row in posts {
        let value = row.positions[0] & OFFSET;
        if votes == 0 { candidate = value; }
        if value == candidate { votes += 1; } else { votes -= 1; }
    }
    if votes == 0 ||
        posts.iter().filter(|r| r.positions[0]&OFFSET == candidate).count()*2 <= posts.len()
    { return None; }
    let code = shape.positions[usize::from(shape.common != 1)];
    let mut writer = Writer::default();
    code.put(&mut writer, candidate);
    for row in posts {
        let value = row.positions[0] & OFFSET;
        writer.put(u32::from(value != candidate), 1);
        if value != candidate { code.put(&mut writer, value); }
    }
    let encoded = writer.finish();
    (encoded.len() + ordinary/8 < ordinary).then_some(encoded)
}

type Point=(u32,u32);

// A term with weighted frequency w/5 and length L has score proportional
// to w / (A + 3L + A*w/1.5), where A is live average length. Comparing
// two scores cancels their cross-product. Their ordering changes at
// A/3 = (w1*L2 - w2*L1)/(w2-w1). Keep only winners for some A>0.
// All construction tests are exact, including nearly collinear points.
fn crossing(a:Point,b:Point)->(i128,i128) {
    (i128::from(a.0)*i128::from(b.1)-i128::from(b.0)*i128::from(a.1),
     i128::from(b.0)-i128::from(a.0))
}

fn envelope(points:&mut Vec<Point>) {
    points.sort_unstable();
    let mut n=0;
    for i in 0..points.len() {
        let p=points[i];
        if n>0 && points[n-1].0==p.0 { continue; }
        while n>0 {
            let (top,den)=crossing(points[n-1],p);
            if top>0 {
                if n==1 {break;}
                let (prev,d)=crossing(points[n-2],points[n-1]);
                if top*d>prev*den {break;}
            }
            n-=1;
        }
        points[n]=p;
        n+=1;
    }
    points.truncate(n);
}

fn put(out:&mut Vec<u8>,mut n:u32) {
    while n>=128 { out.push(n as u8 | 128); n>>=7; }
    out.push(n as u8);
}

fn read(data:&mut &[u8])->Result<u32> {
    let mut n=0;
    for shift in (0..=28).step_by(7) {
        let (&b,rest)=data.split_first().context("missing block integer")?;
        *data=rest;
        ensure!(shift<28 || b<=15,"block integer overflow");
        n|=u32::from(b&127)<<shift;
        if b<128 { return Ok(n); }
    }
    anyhow::bail!("bad block integer")
}

fn encode_split(posts:&[Posting], lengths:&[u32], layout:Layout, blocked:bool) -> Vec<u8> {
    let mut out=TAG.to_vec();
    out.push(layout.common as u8 | (u8::from(layout.singles)<<3) |
        if blocked { BLOCKED } else { 0 });
    out.extend_from_slice(&((posts.len()-1) as u16).to_le_bytes());
    out.push(if layout.dense {255} else {code_byte(layout.ids)});
    for c in layout.positions { out.push(code_byte(c)); }
    out.extend_from_slice(&[0;4]);
    let mut pos=Writer::default();
    let mut points=Vec::new();
    let mut tail=posts;
    while !tail.is_empty() {
        let mut ids=Writer::default();
        let start=if blocked {tail[0].doc as usize / WIDTH * WIDTH} else {0};
        let count=if blocked {tail.partition_point(|p|(p.doc as usize)<start+WIDTH)} else {tail.len()};
        let part=&tail[..count];
        tail=&tail[count..];
        let mut base=start as u32;
        let mut covered=base;
        let mut cursor=0;
        points.clear();
        for p in part {
            if layout.dense {
                while covered<=p.doc {
                    let mut holes=u32::MAX;
                    covered+=32;
                    while cursor<part.len() && part[cursor].doc<covered {
                        holes^=1<<(part[cursor].doc&31);
                        cursor+=1;
                    }
                    if cursor==part.len() { holes &= !trailing_slots(part[count-1].doc+1); }
                    write_holes(&mut ids,holes);
                }
            } else {
                layout.ids.put(&mut ids,p.doc-base);
            }
            base=p.doc+1;
            let mut freq=[0u32;3];
            let mut next=[0u32;3];
            for &v in &p.positions {
                let i=(v>>SHIFT) as usize;
                let x=v&OFFSET;
                layout.positions[usize::from(i!=0)].put(&mut pos,x-next[i]);
                next[i]=x+1;
                freq[i]+=1;
            }
            if layout.common==0 {
                let mask=u32::from(freq[0]>0) | (u32::from(freq[1]>0)<<1) | (u32::from(freq[2]>0)<<2);
                if mask==1 {ids.put(0,1);} else {ids.put(1|(mask<<1),4);}
            }
            if !layout.singles {
                for f in freq { if f!=0 {ids.gamma(f);} }
            }
            if blocked {
                let w=5*freq[0]+25*freq[1]+2*freq[2];
                points.push((w,lengths[p.doc as usize]));
            }
        }
        let payload=ids.finish();
        if blocked {
            envelope(&mut points);
            out.push((start/WIDTH) as u8);
            put(&mut out,count as u32);
            put(&mut out,payload.len() as u32);
            put(&mut out,points.len() as u32);
            for &(w,len) in &points { put(&mut out,w); put(&mut out,len); }
        }
        out.extend_from_slice(&payload);
    }
    let n=out.len() as u32;
    out[9..HEADER].copy_from_slice(&n.to_le_bytes());
    let plain = pos.finish();
    if let Some(factored) = factor_column(posts, layout, plain.len()) {
        out[3] |= FACTORED;
        out.extend_from_slice(&factored);
    } else if let Some(encoded) = compact::encode(posts, plain.len()) {
        out[3] |= CODED;
        out.extend_from_slice(&encoded);
    } else {
        out.extend_from_slice(&plain);
    }
    out
}

pub(crate) fn adapt(posts:&[Posting],old:&[u8],lengths:&[u32])->Result<Option<Vec<u8>>> {
    if posts.len()<4 || old.len()<240 {return Ok(None);}
    let layout=describe(old)?;
    if layout.positions.iter().all(|c|matches!(c,Code::Fixed(0))) {return Ok(None);}
    if posts.len()<64 {
        let split=encode_split(posts,lengths,layout,false);
        return Ok((split.len()+4<old.len()).then_some(split));
    }
    let last=posts.last().unwrap().doc as usize;
    // Virtual placements contribute to real documents in different blocks.
    // They can use the split stream but never a direct-document bound.
    if posts.len()>=WIDTH && last<lengths.len() && last>=WIDTH &&
        (last/WIDTH+1)*9<=old.len()/24 {
        let split=encode_split(posts,lengths,layout,true);
        if split.len()<=old.len()+old.len()/24 {return Ok(Some(split));}
    }
    let split=encode_split(posts,lengths,layout,false);
    Ok((split.len()<=old.len()+old.len()/32).then_some(split))
}

fn header(data:&[u8],docs:usize)->Result<(Layout,usize,usize)> {
    ensure!(data.len()>=HEADER && data[3]<128 &&
        (data[3] & (FACTORED|CODED)) != (FACTORED|CODED),"invalid stream header");
    ensure!(data[3]&FACTORED == 0 ||
        (data[3]&8 != 0 && (data[3]&7).is_power_of_two()), "invalid position factor");
    let n=1+usize::from(u16::from_le_bytes([data[4],data[5]]));
    let end=u32::from_le_bytes(data[9..HEADER].try_into()?) as usize;
    ensure!(n<=docs && (HEADER..=data.len()).contains(&end),"invalid stream size");
    let dense=data[6]==255;
    let ids=if dense {Code::Fixed(0)} else {from_byte(data[6],16)?};
    Ok((Layout{common:u32::from(data[3]&7),singles:data[3]&8!=0,dense,ids,
        positions:[from_byte(data[7],30)?,from_byte(data[8],30)?],factor:None},n,end))
}

struct Block<'a> {
    start:usize,
    n:usize,
    upper:f64,
    max_weight:u32,
    data:&'a [u8],
}

fn next_block<'a>(src:&mut &'a [u8], docs:usize, avg:f64)->Result<Block<'a>> {
    let (&id,tail)=src.split_first().context("missing block header")?;
    *src=tail;
    let start=usize::from(id)*WIDTH;
    let n=read(src)? as usize;
    let size=read(src)? as usize;
    let points=read(src)? as usize;
    ensure!(start<docs && (1..=WIDTH.min(docs-start)).contains(&n) &&
        (1..=n).contains(&points),"invalid posting block");
    let mut upper=0.0f64;
    // The rightmost point always survives envelope construction. Its
    // weight bounds every row even at a different document length.
    let mut max_weight=0;
    for _ in 0..points {
        let w=read(src)?;
        let len=read(src)?;
        ensure!(w>0 && w<=25*MAX_HITS as u32 && len>0,"invalid convex hull");
        max_weight=max_weight.max(w);
        let tf=f64::from(w)/5.0;
        let penalty=1.2*(0.25+0.75*f64::from(len)/avg);
        upper=upper.max((tf*2.2)/(tf+penalty));
    }
    ensure!(size<=src.len(),"invalid block payload");
    let (data,rest)=src.split_at(size);
    *src=rest;
    Ok(Block{start,n,upper,max_weight,data})
}

// Check padding separately for the impact stream of each restart, and
// once for the concatenated position stream when decoding phrases.
fn finished(read:&Reader<'_>)->Result<()> {
    ensure!(read.bits<8 && read.word==0 && read.bytes.is_empty(),"invalid stream padding");
    Ok(())
}

fn visit<const POSITIONS:bool>(
    b:&Block<'_>, end:usize, shape:Layout, weights:[u32;3], pos:&mut Reader<'_>,
    coded:&mut Option<std::vec::IntoIter<u32>>,
    left:&mut usize, mut emit:impl FnMut(u32,Vec<u32>,u32)->Result<()>,
)->Result<()> {
    if !POSITIONS && shape.singles && shape.common!=0 && !shape.dense && b.n>=32 {
        if let Code::Fixed(k)=shape.ids {
            // The impact payload contains only gaps. Check the same frame
            // and occurrence invariants as the general reader before use.
            let bits=b.n*k as usize;
            ensure!(b.data.len()==bits.div_ceil(8) &&
                (bits%8==0 || b.data[bits/8]>>(bits%8)==0),"invalid fixed impact frame");
            let occurrences=b.n*shape.common.count_ones() as usize;
            ensure!(occurrences<=*left,"stream frequency limit");
            *left-=occurrences;
            let tf:u32=(0..3).filter(|&i|shape.common&(1<<i)!=0).map(|i|weights[i]).sum();
            let mut docs=[0;WIDTH];
            let mut first=b.start as u32;
            for offset in (0..b.n).step_by(WIDTH) {
                let n=WIDTH.min(b.n-offset);
                let p=offset/8*k as usize;
                let frame=&b.data[p..p+(n*k as usize).div_ceil(8)];
                lanes::gaps(frame,k,first,&mut docs[..n]);
                // Strictly increasing within a chunk. Even adversarial
                // 16-bit gaps cannot overflow u32 in at most WIDTH rows.
                ensure!((docs[n-1] as usize)<end,"ID outside posting block");
                first=docs[n-1]+1;
                if tf!=0 {
                    for &doc in &docs[..n] {emit(doc,Vec::new(),tf)?;}
                }
            }
            return Ok(());
        }
    }
    let mut ids=bits(b.data);
    let mut base=b.start as u32;
    let mut covered=base;
    let mut present=0u32;
    for _ in 0..b.n {
        let doc=if shape.dense {
            while present==0 {
                ensure!((covered as usize)<end,"membership outside block");
                present=!read_holes(&mut ids)?;
                covered+=32;
            }
            let d=covered-32+present.trailing_zeros();
            present &= present-1;
            d
        } else {
            base + shape.ids.get(&mut ids)?
        };
        ensure!((doc as usize)<end,"ID outside posting block");
        base=doc+1;
        let mut fields=if shape.common!=0 { shape.common } else if ids.take(1)?==0 {1} else {
            let f=ids.take(3)?;
            ensure!(f>=2,"invalid stream field mask");
            f
        };
        let mut tf=0;
        let mut positions=Vec::new();
        while fields!=0 {
            let field=fields.trailing_zeros();
            fields &= fields-1;
            let freq=if shape.singles {1} else {ids.gamma()? as usize};
            ensure!(freq<=*left,"stream frequency limit");
            *left-=freq;
            if POSITIONS {
                let code=shape.positions[usize::from(field!=0)];
                if let Some(gaps)=coded.as_ref() {
                    ensure!(freq<=gaps.len(),"truncated adaptive offset run");
                } else if !matches!(code,Code::Fixed(0)) {
                    ensure!(freq<=pos.bytes.len().saturating_mul(8).saturating_add(pos.bits as usize),
                        "truncated offsets");
                }
                positions.reserve_exact(freq);
                let mut next=0u32;
                for _ in 0..freq {
                    let v=if let Some(gaps)=coded.as_mut() {
                        next+gaps.next().context("missing adaptive position")?
                    } else if let Some(common)=shape.factor {
                        if pos.take(1)?==0 {common} else {code.get(pos)?}
                    } else {next+code.get(pos)?};
                    ensure!(v<=OFFSET,"offset overflow");
                    positions.push((field<<SHIFT)|v);
                    next=v+1;
                }
            } else {
                tf+=weights[field as usize]*freq as u32;
            }
        }
        if POSITIONS || tf>0 {emit(doc,positions,tf)?;}
    }
    ensure!(!shape.dense || present==trailing_slots(base),"invalid block membership");
    finished(&ids)
}

pub(super) fn unpack<const POSITIONS:bool,T>(
    data:&[u8], docs:usize, weights:[u32;3], mut emit:impl FnMut(u32,Vec<u32>,u32)->T,
)->Result<Vec<T>> {
    let (mut shape,n,end)=header(data,docs)?;
    let mut coded=if POSITIONS && data[3]&CODED!=0 {
        Some(compact::decode(&data[end..])?)
    } else {None};
    let mut pos=bits(if coded.is_some(){&[]}else{&data[end..]});
    if POSITIONS && data[3]&FACTORED!=0 {
        let common = shape.positions[usize::from(shape.common != 1)].get(&mut pos)?;
        ensure!(common<=OFFSET,"bad common position");
        shape.factor = Some(common);
    }
    let mut out=Vec::with_capacity(n);
    let mut push=|doc,p,tf| { out.push(emit(doc,p,tf)); Ok(()) };
    let mut left=MAX_HITS;
    if data[3]&BLOCKED==0 {
        let b=Block{start:0,n,upper:0.,max_weight:0,data:&data[HEADER..end]};
        visit::<POSITIONS>(&b,docs,shape,weights,&mut pos,&mut coded,&mut left,&mut push)?;
    } else {
        let mut cursor=Blocks::new(data,docs,n,1.0)?;
        while let Some(b)=cursor.next()? {
            visit::<POSITIONS>(&b.block,docs.min(b.start()+WIDTH),shape,weights,&mut pos,&mut coded,&mut left,&mut push)?;
        }
    }
    if POSITIONS {
        finished(&pos)?;
        ensure!(coded.is_none_or(|v|v.len()==0),"extra adaptive offsets");
    }
    Ok(out)
}

// The first-pass scoring buffer holds only this prefix, never positions.
// Lists containing virtual IDs cannot carry a BLOCKED header.
pub(crate) fn impacts(data:&[u8])->Result<Option<&[u8]>> {
    if !data.starts_with(TAG) {return Ok(None);}
    let (_,_,end)=header(data,MAX_DOCS)?;
    Ok((data[3]&BLOCKED!=0).then_some(&data[..end]))
}

// All split streams carry standalone frequency information, including
// unblocked lists and virtual placements. Only blocked ones carry bounds.
pub(crate) fn split_at(data:&[u8])->Result<Option<usize>> {
    if !data.starts_with(TAG) {return Ok(None);}
    Ok(Some(header(data,MAX_DOCS)?.2))
}

pub(crate) struct Impact<'a> {
    shape: Layout,
    block: Block<'a>,
    end: usize,
}

impl Impact<'_> {
    pub(crate) fn start(&self)->usize { self.block.start }
    pub(crate) fn upper(&self)->f64 { self.block.upper }
    pub(crate) fn max_weight(&self)->u32 { self.block.max_weight }
    pub(crate) fn count(&self)->usize { self.block.n }
    pub(crate) fn score(&self, mut emit:impl FnMut(u32,u32)->Result<()>)->Result<()> {
        let mut left=MAX_HITS;
        visit::<false>(&self.block,self.end,self.shape,WEIGHT,&mut bits(&[]),&mut None,&mut left,
            |doc,_,weight|emit(doc,weight))
    }
}

pub(crate) struct Blocks<'a> {
    shape:Layout,
    tail:&'a [u8],
    docs:usize,
    first:usize,
    remaining:usize,
    avg:f64,
}

impl<'a> Blocks<'a> {
    pub(crate) fn new(data:&'a [u8],docs:usize,expected:usize,avg:f64)->Result<Self> {
        let (shape,n,end)=header(data,docs)?;
        ensure!(n==expected && data[3]&BLOCKED!=0 && avg>0.0,"invalid restart stream");
        Ok(Self{shape,tail:&data[HEADER..end],docs,first:0,remaining:n,avg})
    }
    pub(crate) fn next(&mut self)->Result<Option<Impact<'a>>> {
        if self.tail.is_empty() {
            ensure!(self.remaining==0,"missing posting block");
            return Ok(None);
        }
        let block=next_block(&mut self.tail,self.docs,self.avg)?;
        ensure!(block.start>=self.first && block.n<=self.remaining,"unordered posting block");
        self.first=block.start+WIDTH;
        self.remaining-=block.n;
        Ok(Some(Impact{shape:self.shape,block,end:self.first.min(self.docs)}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_impact_chunks_keep_field_weights_and_validate_padding()->Result<()> {
        let layout=Layout{common:5,singles:true,ids:Code::Fixed(3),dense:false,
            positions:[Code::Fixed(0);2],factor:None};
        let posts:Vec<_>=(0..1051).map(|i|Posting{doc:i*6,positions:vec![0,2<<SHIFT]}).collect();
        for blocked in [false,true] {
            let data=encode_split(&posts,&vec![13;6400],layout,blocked);
            for (field,tf) in [(None,7),(Some(0),5),(Some(1),0),(Some(2),2)] {
                let got=frequencies(&data,6400,field)?;
                let expected:Vec<_>=posts.iter().filter(|_|tf>0).map(|p|(p.doc,tf)).collect();
                assert_eq!(got,expected);
            }
            assert_eq!(decode(&data,6400)?,posts);
        }
        let mut data=encode_split(&posts,&[],layout,false);
        // Three bits per row, with seven unused bits in the final byte.
        let last=data.len()-1;
        data[last]|=0x80;
        assert!(frequencies(&data,6400,None).is_err());
        data[last]&=0x7f;
        assert!(frequencies(&data,6300,None).is_err());
        data.truncate(last);
        data[9..HEADER].copy_from_slice(&(last as u32).to_le_bytes());
        assert!(frequencies(&data,6400,None).is_err());
        Ok(())
    }

    #[test]
    fn common_position_factor_retains_sparse_exceptions() -> Result<()> {
        for field in 0u32..3 {
            let posts:Vec<_> = (0..4096u32).map(|doc| {
                let offset = if doc%13==0 {doc%983} else {721};
                Posting {doc,positions: vec![(field<<SHIFT)|offset]}
            }).collect();
            let ordinary = encode(&posts)?;
            let compact = encode_ordered(&posts, &vec![1024;4096])?;
            assert_ne!(compact[3]&FACTORED, 0);
            assert!(compact.len()*2 < ordinary.len());
            assert_eq!(decode(&compact,4096)?,posts);
            let end = split_at(&compact)?.unwrap();
            for f in [None, Some(0), Some(1), Some(2)] {
                assert_eq!(frequencies(&ordinary,4096,f)?, frequencies(&compact[..end],4096,f)?);
            }
            assert!(decode(&compact[..end],4096).is_err());
        }
        Ok(())
    }

    #[test]
    fn exact_crossovers_retain_all_possible_winners() {
        let mut p:Vec<Point>=(1..=256).map(|i|(i%29+1,i*i%1009+1)).collect();
        p.extend([(1,1),(3,3),(1000,40000),(1,4),(1,1),(400,200)]);
        let all=p.clone();
        envelope(&mut p);
        assert!(p.len()<all.len());
        for avg in [1.0,1.5,4.0,21.5,80.,124.,4096.,4000000.] {
            let max=|rows:&[Point]| rows.iter().map(|&(w,l)|f64::from(w)/(avg+3.*f64::from(l)))
                .fold(0.0,f64::max);
            assert_eq!(max(&p),max(&all));
        }
    }

    #[test]
    fn split_fields_match_legacy_with_holes_and_skipped_windows()->Result<()> {
        for step in [1u32,3,111,650] {
            let posts:Vec<_>=(0..65000u32).step_by(step as usize)
                .filter(|&d|d%128!=77 && d/512!=4)
                .map(|doc| {
                    let mut positions=vec![doc%523];
                    if doc%3==0 {positions.extend([555,556,910]);}
                    if doc%5==1 {positions.push((1<<SHIFT)+3);}
                    if doc%7==2 {positions.push((2<<SHIFT)+6);}
                    Posting{doc,positions}
                }).collect();
            let lengths:Vec<u32>=(0..MAX_DOCS).map(|i|1000+(i%131) as u32).collect();
            let old=encode(&posts)?;
            let layout=describe(&old)?;
            for blocked in [false,true] {
                let data=encode_split(&posts,&lengths,layout,blocked);
                assert_eq!(decode(&data,MAX_DOCS)?,posts);
                for field in [None,Some(0),Some(1),Some(2)] {
                    assert_eq!(frequencies(&data,MAX_DOCS,field)?,frequencies(&old,MAX_DOCS,field)?);
                }
                let (_,_,end)=header(&data,MAX_DOCS)?;
                // A missing positions lane is irrelevant to a frequency query.
                assert_eq!(frequencies(&data[..end],MAX_DOCS,None)?,frequencies(&old,MAX_DOCS,None)?);
                assert!(decode(&data[..end],MAX_DOCS).is_err());
                assert!(decode(&data[..end-1],MAX_DOCS).is_err());
                let mut bad=data.clone();
                bad.push(0);
                assert!(decode(&bad,MAX_DOCS).is_err());
                if blocked {
                    let mut cursor=Blocks::new(&data,MAX_DOCS,posts.len(),91.23)?;
                    while let Some(b)=cursor.next()? {
                        let mut best=0f64;
                        b.score(|d,w| {
                            let t=w as f64/5.;
                            let p=1.2*(0.25+0.75*lengths[d as usize] as f64/91.23);
                            best=best.max((t*2.2)/(t+p));
                            Ok(())
                        })?;
                        assert_eq!(best,b.upper());
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn direct_dense_stream_with_missing_documents()->Result<()> {
        let posts:Vec<_>=(0..5989u32).filter(|d|*d%128!=17)
            .map(|doc|Posting{doc,positions:vec![doc%8191]}).collect();
        let old=encode(&posts)?;
        assert!(describe(&old)?.dense);
        let split=encode_ordered(&posts,&vec![9000;6000])?;
        assert!(impacts(&split)?.is_some());
        assert_eq!(decode(&split,6000)?,posts);
        assert!(decode(&split,5988).is_err());
        assert!(Blocks::new(&split,6000,posts.len()-1,50.).is_err());
        Ok(())
    }

    // Time integer decoding alone, then the same top-64 task with a heap.
    // Source rows are fixed and shared between both implementations. The
    // clustered case deliberately puts the high-frequency winners first.
    #[test]
    #[ignore="diagnostic of integer streams before lexicon compression"]
    fn measure_posting_codec_streams()->Result<()> {
        use std::{cmp::Reverse,collections::BinaryHeap,hint::black_box,time::{Duration,Instant}};
        type Item=(u64,Reverse<u32>);
        let query=|data:&[u8],lengths:&[u32],n:usize,avg:f64|->Result<(Vec<Reverse<Item>>,usize)> {
            let mut winners=BinaryHeap::<Reverse<Item>>::new();
            let mut skipped=0;
            let mut offer=|d:u32,w:u32,cut:f64|->f64 {
                let tf=f64::from(w)/5.0;
                let penalty=1.2*(0.25+0.75*f64::from(lengths[d as usize])/avg);
                let score=(tf*2.2)/(tf+penalty);
                if score<cut {return cut;}
                winners.push(Reverse((score.to_bits(),Reverse(d))));
                if winners.len()>64 {winners.pop();}
                if winners.len()<64 {return 0.;}
                let &Reverse((s,_))=winners.peek().unwrap();
                f64::from_bits(s)
            };
            let mut threshold=0.;
            if let Some(prefix)=impacts(data)? {
                let mut blocks=Blocks::new(prefix,lengths.len(),n,avg)?;
                while let Some(block)=blocks.next()? {
                    if block.upper()*(1.0+64.0*f64::EPSILON)<threshold {
                        skipped+=1;
                        continue;
                    }
                    block.score(|doc,w|{
                        threshold=offer(doc,w,threshold);
                        Ok(())
                    })?;
                }
            } else {
                for (doc,w) in frequencies(data,lengths.len(),None)? {
                    threshold=offer(doc,w,threshold);
                }
            }
            Ok((winners.into_sorted_vec(),skipped))
        };
        for (case,stride) in [("sparse",8u32),("dense",1),("clustered",1)] {
            let mut seed=421u32;
            let mut random=|| {
                seed^=seed<<13;
                seed^=seed>>17;
                seed^=seed<<5;
                seed
            };
            let lengths:Vec<u32>=(0..MAX_DOCS).map(|_|1200+random()%1000).collect();
            let avg=lengths.iter().map(|&x|f64::from(x)).sum::<f64>()/lengths.len() as f64;
            let mut posts=Vec::new();
            for base in (0..MAX_DOCS as u32).step_by(stride as usize) {
                let doc=base+random()%stride;
                let mut positions=vec![random()%800];
                if random()%5==0 {positions.push(800+random()%64);}
                if random()%11==0 {positions.push(864+random()%64);}
                if case=="clustered" && doc<512 {positions.extend(930..975);}
                posts.push(Posting{doc,positions});
            }
            let old=encode(&posts)?;
            let selected=encode_ordered(&posts,&lengths)?;
            assert_eq!(decode(&selected,MAX_DOCS)?,posts);
            assert_eq!(frequencies(&selected,MAX_DOCS,None)?,frequencies(&old,MAX_DOCS,None)?);
            let (top,skipped)=query(&selected,&lengths,posts.len(),avg)?;
            assert_eq!(query(&old,&lengths,posts.len(),avg)?.0,top);
            let prefix=if selected.starts_with(TAG) {header(&selected,MAX_DOCS)?.2} else {selected.len()};
            let frames=[&old,&selected];
            let rounds=2_097_152/posts.len();
            let mut times=[[Duration::ZERO;2];2];
            for r in 0..rounds {
                for mode in [r%2,1-r%2] {
                    let data=black_box(frames[mode]);
                    let now=Instant::now();
                    black_box(frequencies(data,MAX_DOCS,None)?);
                    times[mode][0]+=now.elapsed();
                    let now=Instant::now();
                    black_box(query(data,&lengths,posts.len(),avg)?);
                    times[mode][1]+=now.elapsed();
                }
            }
            let [[old_tf,old_top],[new_tf,new_top]]=times.map(|row|row.map(|d|rounds as f64/d.as_secs_f64()));
            println!("STREAMS {case} postings={} old_bytes={} new_bytes={} impact_bytes={prefix} blocked={} skipped_blocks={skipped} old_tf_docs_s={:.0} new_tf_docs_s={:.0} old_top64_s={old_top:.0} new_top64_s={new_top:.0}",
                posts.len(),old.len(),selected.len(),impacts(&selected)?.is_some(),
                old_tf*posts.len() as f64,new_tf*posts.len() as f64);
        }
        Ok(())
    }
}
