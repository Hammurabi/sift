//! Ranked Atlas score plane. Each list's cardinality fixes every bound in
//! its interpolative code, so adjacent lists need no offsets or padding.
//! A term's visible matches and their complement are disjoint alphabets.
//! Only changed weights on matches and new rows elsewhere cost any bits.
use super::*;

const DIRECT: u8 = 0;
const PATCH: u8 = 1;
const PHRASE: u8 = 2;
// In 0.21 the spelling of an adjacent pair may refer to two exact ordinary
// keys. The first coordinate is monotone in lexical order, so its deltas
// tend to be zero. The posting mode remains independent of the key mode.
const PAIR_REF: u8 = 4;

fn pair_ref(words:&[&str], key:&str, previous:usize)->Option<(usize,usize)> {
    let (a,b)=key.strip_prefix('^')?.split_once(' ')?;
    if a.is_empty() || b.is_empty() || b.contains(' ') || a.starts_with(':') || b.starts_with(':') {
        return None;
    }
    let first=words.binary_search(&a).ok()?;
    Some((first.checked_sub(previous)?,words.binary_search(&b).ok()?))
}

#[derive(Default)]
struct Bits {
    data: Vec<u8>,
    buf: u32,
    used: u32,
}

impl Bits {
    fn emit(&mut self, value: u32, width: u32) {
        // The largest universe needs 17 bits and carry uses at most 7.
        self.buf = (self.buf << width) | value;
        self.used += width;
        while self.used >= 8 {
            self.used -= 8;
            self.data.push((self.buf >> self.used) as u8);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used != 0 { self.emit(0, 8 - self.used); }
        self.data
    }

    // Center the short codes on the expected median instead of reserving
    // them for a tail. Recurse only into intervals with at least one gap.
    fn list(&mut self, rows: &[(u32,u32)], lo: u32, hi: u32) {
        if rows.is_empty() || hi-lo == rows.len() as u32 {return;}
        let i=rows.len()/2;
        let x=rows[i].0;
        let range=hi-lo-rows.len() as u32+1;
        let k=range.ilog2();
        let short=(2<<k)-range;
        let offset=(range-short)/2;
        let v=x-lo-i as u32;
        let v=if v<offset {v+range-offset} else {v-offset};
        if v<short {self.emit(v,k);} else {self.emit(v+short,k+1);}
        self.list(&rows[..i],lo,x);
        self.list(&rows[i+1..],x+1,hi);
    }
}

struct Reader<'a> {
    input: Input<'a>,
    buf: u32,
    used: u32,
}

impl Reader<'_> {
    fn get(&mut self, width:u32)->Result<u32> {
        while self.used<width {
            self.buf=(self.buf<<8)|u32::from(self.input.byte()?);
            self.used+=8;
        }
        self.used-=width;
        Ok((self.buf >> self.used)&((1<<width)-1))
    }

    fn list(&mut self, rows:&mut [(u32,u32)],lo:u32,hi:u32)->Result<()> {
        if rows.is_empty() {return Ok(());}
        ensure!(hi>=lo && hi-lo>=rows.len() as u32,"invalid residual interval");
        if hi-lo==rows.len() as u32 {
            for (p,id) in rows.iter_mut().zip(lo..hi) {p.0=id;}
            return Ok(());
        }
        let i=rows.len()/2;
        let range=hi-lo-rows.len() as u32+1;
        let k=range.ilog2();
        let short=(2<<k)-range;
        let v=self.get(k)?;
        let v=if v<short {v} else {2*v+self.get(1)?-short};
        let mut v=v+(range-short)/2;
        if v>=range {v-=range;}
        let x=lo+i as u32+v;
        rows[i].0=x;
        self.list(&mut rows[..i],lo,x)?;
        self.list(&mut rows[i+1..],x+1,hi)
    }

    fn done(self)->Result<()> {
        ensure!(self.buf&((1<<self.used)-1)==0,"nonzero residual padding");
        self.input.done()
    }
}

// Byte rANS, with a separate histogram for each kind of residual. Coding
// across lists amortizes normalization and final-state costs on rare terms.
// A positive frequency for each present byte plus proportional division
// of remaining slots keeps even an outlier u32 exactly representable.
const SCALE:u32=4096;
const START:u32=1<<23;

fn encode_weights(raw:&[u8],out:&mut Vec<u8>) {
    let mut hist=[0u32;256];
    for &b in raw {hist[b as usize]+=1;}
    let used=hist.iter().filter(|&&v|v>0).count() as u32;
    put(out,used as usize);
    if used==0 {return;}
    let mut base=[0u32;256];
    let (mut sum,mut slots)=(0u64,0u32);
    for (i,f) in hist.iter_mut().enumerate() {
        if *f==0 {continue;}
        base[i]=slots;
        sum+=u64::from(*f)*u64::from(SCALE-used);
        *f=1+(sum/raw.len() as u64) as u32;
        sum%=raw.len() as u64;
        slots+=*f;
        out.push(i as u8);
        put(out,*f as usize);
    }
    debug_assert_eq!(slots,SCALE);
    let at=out.len();
    let mut state=START;
    for &byte in raw.iter().rev() {
        let i=byte as usize;
        let f=hist[i];
        while state >= ((START/SCALE)<<8)*f {
            out.push(state as u8);
            state>>=8;
        }
        state=(state/f)*SCALE+base[i]+state%f;
    }
    out.extend_from_slice(&state.to_le_bytes());
    out[at..].reverse();
}

struct Weights<'a> {
    input:Input<'a>,
    state:u32,
    symbols:Vec<u8>,
    table:[(u32,u32);256],
}

impl<'a> Weights<'a> {
    fn open(input:&mut Input<'a>)->Result<Self> {
        let mut src=Input(input.blob(MAX_RAW)?);
        let count=src.num(256)?;
        let mut symbols=Vec::with_capacity(SCALE as usize);
        let mut table=[(0,0);256];
        for _ in 0..count {
            let b=src.byte()?;
            let n=src.num(SCALE as usize-symbols.len())?;
            ensure!(n>0 && symbols.last().is_none_or(|&prev|prev<b),"bad residual histogram");
            table[b as usize]=(symbols.len() as u32,n as u32);
            symbols.resize(symbols.len()+n,b);
        }
        let state=if count==0 {START} else {
            ensure!(symbols.len()==SCALE as usize,"incomplete residual histogram");
            u32::from_be_bytes(src.take(4)?.try_into()?)
        };
        ensure!((START..START*256).contains(&state),"invalid residual state");
        Ok(Self{input:src,state,symbols,table})
    }

    fn value(&mut self)->Result<u32> {
        let mut x=0u32;
        for shift in (0..35).step_by(7) {
            let slot=self.state%SCALE;
            let b=*self.symbols.get(slot as usize).context("empty residual stream")?;
            let (base,f)=self.table[b as usize];
            self.state=f*(self.state/SCALE)+(slot-base);
            while self.state<START {self.state=(self.state<<8)|u32::from(self.input.byte()?);}
            ensure!(shift<28 || b<=15,"oversized residual");
            x|=u32::from(b&127)<<shift;
            if b<128 {
                ensure!(shift==0 || b!=0,"noncanonical residual");
                return Ok(x);
            }
        }
        bail!("long residual")
    }

    fn done(self)->Result<()> {
        ensure!(self.state==START,"invalid residual endpoint");
        self.input.done()
    }
}

// Derive a phrase's ordinal universe from available ordinary operands.
// Missing words only widen the universe. A failed subset check selects
// literal coordinates instead, including after merges with partial coverage.
fn support(key:&str,prior:&Columns,work:&mut usize)->Result<Vec<u32>> {
    let words=key.strip_prefix('^').context("invalid residual phrase")?;
    let mut parts=words.split(' ').take(3)
        .filter(|s|!s.starts_with([':', '^']))
        .filter_map(|s|prior.get(s)).collect::<Vec<_>>();
    parts.sort_unstable_by_key(|r|r.len());
    let Some(first)=parts.first() else {return Ok(vec![]);};
    *work=work.checked_sub(first.len()).context("excessive residual intersections")?;
    let mut ids=first.iter().map(|p|p.0).collect::<Vec<_>>();
    for part in &parts[1..] {
        ids.retain(|d|part.binary_search_by_key(d,|p|p.0).is_ok());
    }
    Ok(ids)
}

// A correction is nonzero modulo 2^32 because unchanged rows are omitted.
// Thus even a deletion (new weight zero) cannot collide with an update.
fn split(base:&[(u32,u32)],rows:&[(u32,u32)],changes:&mut Rows,adds:&mut Rows) {
    let mut j=0;
    for (i,&(d,w)) in base.iter().enumerate() {
        while j<rows.len() && rows[j].0<d {
            adds.push((rows[j].0-i as u32,rows[j].1));
            j+=1;
        }
        let value=if j<rows.len() && rows[j].0==d {j+=1;rows[j-1].1} else {0};
        if value!=w {changes.push((i as u32,value.wrapping_sub(w)));}
    }
    adds.extend(rows[j..].iter().map(|&(d,w)|(d-base.len() as u32,w)));
}

fn restore(mut base:Rows,changes:&[(u32,u32)],adds:Rows)->Rows {
    for &(i,delta) in changes {
        let row=&mut base[i as usize];
        row.1=row.1.wrapping_add(delta);
    }
    let mut out=Vec::with_capacity(base.len()+adds.len());
    let mut it=adds.into_iter().peekable();
    let n=base.len() as u32;
    for (i,(d,w)) in base.into_iter().enumerate() {
        while let Some((id,v))=it.next_if(|p|p.0<d-i as u32) {
            out.push((id+i as u32,v));
        }
        if w!=0 {out.push((d,w));}
    }
    out.extend(it.map(|(d,w)|(d+n,w)));
    out
}

pub(super) fn pack(
    columns:&Columns, inverse:&[usize], mut predictor:HashMap<&str,Rows>, level:i32,
)->Result<(Vec<u8>,Value)> {
    let n=inverse.len();
    let mut ids=Bits::default();
    let mut weights:[Vec<u8>;3]=Default::default();
    let mut streams:[Vec<u8>;6]=Default::default();
    let mut modes=BTreeMap::<u8,usize>::new();
    let mut rows=Rows::new();
    let mut last="";
    let mut total=0usize;
    let mut work=MAX_ROWS;
    let mut adds=Rows::new();
    let mut changes=Rows::new();
    let words=columns.keys().filter(|k|!k.starts_with('^')).map(String::as_str).collect::<Vec<_>>();
    let mut previous=0;
    let mut references=0usize;
    // Two stable passes over the dictionary avoid an extra key sort.
    for (name,original) in columns.iter().filter(|(k,_)|!k.starts_with('^'))
        .chain(columns.iter().filter(|(k,_)|k.starts_with('^'))) {
        let key=name.as_str();
        ensure!(!key.is_empty() && key.len()<=512,"invalid residual key");
        ensure!(!original.is_empty() && original.len()<=MAX_ROWS-total && original.len()<=n
            && original.iter().all(|&(i,w)|(i as usize)<n && w!=0)
            && original.windows(2).all(|p|p[0].0<p[1].0),"invalid residual posting");
        total+=original.len();
        rows.clone_from(original);
        transport(&mut rows,inverse);
        let same=key.bytes().zip(last.bytes()).take_while(|(a,b)|a==b).count();
        let mut key_mode=0;
        if let Some((step,second))=pair_ref(&words,key,previous).filter(|_|key.len()-same>=4) {
            key_mode=PAIR_REF;
            references+=1;
            put(&mut streams[0],step);
            put(&mut streams[1],second);
            previous+=step;
        } else {
            put(&mut streams[0],same);
            put(&mut streams[1],key.len()-same);
            streams[2].extend_from_slice(&key.as_bytes()[same..]);
        }
        last=key;
        let mut mode=DIRECT;
        let mut universe=n;
        changes.clear();
        adds.clear();
        if let Some(base)=predictor.remove(key) {
            split(&base,&rows,&mut changes,&mut adds);
            if changes.len()+adds.len()<=rows.len()+rows.len()/4 {
                mode=PATCH;
                universe-=base.len();
                put(&mut streams[5],changes.len());
                ids.list(&changes,0,base.len() as u32);
                for &(_,v) in &changes {put(&mut weights[1],v as usize);}
            }
        } else if key.starts_with('^') && work>=n {
            // Intersections commute with the permutation. Reuse the
            // source index instead of retaining a second mapped index.
            let mut common=support(key,columns,&mut work)?;
            if common.len()>=rows.len() && common.len()<n {
                for id in &mut common {*id=inverse[*id as usize] as u32;}
                common.sort_unstable();
                for &(d,w) in &rows {
                    let Ok(i)=common.binary_search(&d) else {break;};
                    adds.push((i as u32,w));
                }
                if adds.len()==rows.len() {
                    mode=PHRASE;
                    universe=common.len();
                }
            }
        }
        let stored=if mode==DIRECT {&rows} else {&adds};
        *modes.entry(mode).or_default()+=1;
        streams[3].push(mode | key_mode);
        put(&mut streams[4],stored.len());
        ids.list(stored,0,universe as u32);
        let lane=if mode==PHRASE {2} else {0};
        for &(_,v) in stored {put(&mut weights[lane],v as usize);}
        ensure!(ids.data.len()+streams.iter().map(Vec::len).sum::<usize>()
            +weights.iter().map(Vec::len).sum::<usize>()<=MAX_RAW,"split large residual plane");
    }
    drop(predictor);
    let mut raw=vec![0,0,0];
    put(&mut raw,columns.len());
    for bytes in streams {blob(&mut raw,&bytes);}
    let ids=ids.finish();
    let id_bytes=ids.len();
    blob(&mut raw,&ids);
    drop(ids);
    let at=raw.len();
    for stream in weights {
        let mut data=Vec::new();
        encode_weights(&stream,&mut data);
        blob(&mut raw,&data);
    }
    // Preserve the 0.21a stream as an upper bound. Large postings have
    // long-distance structure that a deeper search can sometimes recover.
    // The winning frame retains the exact same decoded payload.
    let mut bytes=frame(&raw,level.min(8))?;
    if level>8 && raw.len()>=65536 {
        let alternative=frame(&raw,level.min(15))?;
        if alternative.len()<bytes.len() {bytes=alternative;}
    }
    Ok((bytes,json!({"codec":"residual20","modes":modes,"postings":total,"pair_refs":references,
        "id_bytes":id_bytes,"weight_bytes":raw.len()-at,"raw_bytes":raw.len()})))
}

fn read_rows(ids:&mut Reader<'_>,weights:&mut Weights<'_>,count:usize,n:usize)->Result<Rows> {
    ensure!(count<=n,"residual count exceeds universe");
    let mut rows=vec![(0,0);count];
    ids.list(&mut rows,0,n as u32)?;
    for p in &mut rows {
        p.1=weights.value()?;
        ensure!(p.1!=0,"empty residual");
    }
    Ok(rows)
}

pub(super) fn unpack(mut input:Input<'_>,docs:&[Doc])->Result<Columns> {
    let count=input.num(MAX_KEYS)?;
    ensure!(count>0,"empty residual dictionary");
    let mut prefixes=Input(input.blob(MAX_RAW)?);
    let mut lengths=Input(input.blob(MAX_RAW)?);
    let mut suffixes=Input(input.blob(MAX_RAW)?);
    let modes=input.blob(count)?;
    ensure!(modes.len()==count,"wrong residual tag count");
    let mut sizes=Input(input.blob(MAX_RAW)?);
    let mut changes=Input(input.blob(MAX_RAW)?);
    let mut ids=Reader{input:Input(input.blob(MAX_RAW)?),buf:0,used:0};
    let mut literals=Weights::open(&mut input)?;
    let mut deltas=Weights::open(&mut input)?;
    let mut phrases=Weights::open(&mut input)?;
    input.done()?;
    let mut keys=Vec::<String>::with_capacity(count);
    let mut predictor=HashMap::new();
    let mut buf=Vec::new();
    let mut key_bytes=0;
    let mut previous=0usize;
    for &tag in modes {
        let mode=tag & !PAIR_REF;
        if tag & PAIR_REF != 0 {
            ensure!(mode==DIRECT || mode==PHRASE,"invalid adjacency mode");
            previous+=prefixes.num(count)?;
            let a=keys.get(previous).context("invalid first adjacency reference")?;
            let b=keys.get(lengths.num(count)?).context("invalid second adjacency reference")?;
            ensure!(a.len()+b.len()+2<=512 && [a,b].iter().all(|word|
                !word.starts_with([':', '^']) && !word.contains(' ')), "invalid adjacency words");
            buf.clear();
            buf.push(b'^');
            buf.extend_from_slice(a.as_bytes());
            buf.push(b' ');
            buf.extend_from_slice(b.as_bytes());
        } else {
            buf.truncate(prefixes.num(buf.len())?);
            buf.extend_from_slice(suffixes.take(lengths.num(512-buf.len())?)?);
        }
        key_bytes+=buf.len();
        ensure!(!buf.is_empty() && key_bytes<=MAX_RAW,"invalid residual key");
        let key=std::str::from_utf8(&buf)?;
        match mode {
            PATCH=>{
                ensure!(key.len()<=128 && !key.starts_with([':', '^'])
                        && predictor.insert(key.to_owned(),Rows::new()).is_none(),
                        "invalid predicted residual");
            }
            PHRASE=>ensure!(key.starts_with('^'),"invalid residual phrase"),
            DIRECT=>{},
            _=>bail!("unknown residual tag"),
        }
        keys.push(key.to_owned());
    }
    prefixes.done()?; lengths.done()?; suffixes.done()?;
    let order=score_order(docs);
    predictions(docs,&order,&mut predictor)?;
    let mut out=Columns::new();
    let mut total=0usize;
    let mut work=MAX_ROWS;
    let n=docs.len();
    for (key,&mode) in keys.into_iter().zip(modes) {
        let k=sizes.num(n)?;
        let rows=match mode & !PAIR_REF {
            PATCH=>{
                let base=predictor.remove(&key).context("missing residual prediction")?;
                let count=changes.num(base.len())?;
                let edits=read_rows(&mut ids,&mut deltas,count,base.len())?;
                let adds=read_rows(&mut ids,&mut literals,k,n-base.len())?;
                restore(base,&edits,adds)
            }
            PHRASE=>{
                let common=support(&key,&out,&mut work)?;
                let mut rows=read_rows(&mut ids,&mut phrases,k,common.len())?;
                for p in &mut rows {p.0=common[p.0 as usize];}
                rows
            }
            _=>read_rows(&mut ids,&mut literals,k,n)?,
        };
        total+=rows.len();
        ensure!(!rows.is_empty() && total<=MAX_ROWS,"invalid residual postings");
        ensure!(out.insert(key,rows).is_none(),"duplicate residual key");
    }
    sizes.done()?; changes.done()?; ids.done()?;
    literals.done()?; deltas.done()?; phrases.done()?;
    for rows in out.values_mut() {transport(rows,&order);}
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn residuals_preserve_sparse_dense_and_predicted_lists()->Result<()> {
        let docs=(0..257u32).map(|i|Doc{
            lang:(i%4).to_string(),len:i*9+1,
            display:if i%3==0 {"echo green".into()} else {"green".into()},
            ..Doc::default()
        }).collect::<Vec<_>>();
        let mut columns=Columns::new();
        let mut seed=13947u32;
        for i in 0..300u32 {
            let mut rows=Rows::new();
            for id in 0..257u32 {
                seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);
                if seed%257<i || id==i%257 {
                    rows.push((id,match seed%7 {0=>u32::MAX,1=>seed.max(1),2=>2,_=>5}));
                }
            }
            columns.insert(format!("école{i}"),rows);
        }
        let mut echo=(0..257u32).filter(|i|i%3==0 && *i!=9 || *i==11)
            .map(|id|(id,5)).collect::<Rows>();
        echo[0].1=u32::MAX;
        echo[1].1=1;
        columns.insert("echo".into(),echo);
        columns.insert("green".into(),(0..257).map(|id|(id,5)).collect());
        columns.insert("^echo green".into(),vec![(0,1),(3,7),(11,5)]);
        columns.insert("^echo absent".into(),vec![(1,25)]);
        let (encoded,stats)=pack_ordered(&docs,&columns,2,true)?;
        assert_eq!(stats["modes"]["1"],2);
        assert_eq!(stats["modes"]["2"],1);
        let mut raw=Input(&encoded).frame()?;
        assert!(raw.starts_with(&[0,0,0]));
        let decoded=unpack_columns(&raw,&docs)?;
        assert_eq!(fingerprint(&decoded),fingerprint(&columns));
        assert_eq!(decoded,columns);
        assert!(unpack_columns(&raw[..raw.len()-1],&docs).is_err());
        raw.push(0);
        assert!(unpack_columns(&raw,&docs).is_err());
        Ok(())
    }

    #[test]
    fn old_grouped_score_frame_is_still_readable()->Result<()> {
        let docs=[Doc{display:"echo".into(),..Doc::default()}];
        // An independently formed 0.19a grouped QUOTE_PATCH record.
        let mut raw=vec![0,0,1];
        for s in [&[0u8][..],&[4],&[2],b"echo",&[3],&[0]] {blob(&mut raw,s);}
        assert_eq!(unpack_columns(&raw,&docs)?["echo"],[(0,5)]);
        Ok(())
    }

    #[test]
    fn adjacent_names_share_ordinals_without_requiring_shared_postings()->Result<()> {
        let docs=(0..4).map(|_|Doc {len:10,..Doc::default()}).collect::<Vec<_>>();
        let mut columns=Columns::new();
        columns.insert("alpha".to_owned(),vec![(0,5),(1,5)]);
        columns.insert("beta".to_owned(),vec![(0,5),(3,5)]);
        columns.insert("forêt".to_owned(),vec![(3,25)]);
        // A projected merge can leave a true adjacency outside the
        // available unigram lists. Its name is still safe to reference.
        columns.insert("^alpha beta".to_owned(),vec![(0,5),(2,25)]);
        columns.insert("^alpha beta forêt".to_owned(),vec![(0,5)]);
        columns.insert("^alpha forêt".to_owned(),vec![(1,25)]);
        columns.insert("^beta forêt".to_owned(),vec![(3,5)]);
        columns.insert("^forêt forêt".to_owned(),vec![(3,25)]);
        let (encoded,stats)=pack(&columns,&[0,1,2,3],HashMap::new(),1)?;
        assert_eq!(stats["pair_refs"],4);
        let raw=Input(&encoded).frame()?;
        assert_eq!(unpack_columns(&raw,&docs)?,columns);
        // An ordinary entry cannot resolve a forward pair reference.
        let mut input=Input(&raw[3..]);
        let count=input.num(MAX_KEYS)?;
        for _ in 0..3 {input.blob(MAX_RAW)?;}
        let mode=input.blob(count)?;
        let offset=mode.as_ptr() as usize-raw.as_ptr() as usize;
        let mut bad=raw;
        bad[offset]=PAIR_REF;
        assert!(unpack_columns(&bad,&docs).is_err());
        Ok(())
    }

    #[test]
    fn weight_decoder_requires_ordered_histogram_and_normalized_state() {
        for corrupt in [
            vec![0,1], // no symbols, extra payload
            vec![2,5,1,5,1], // repeated symbol
            vec![1,5,1,0,128,0,0], // probabilities do not sum to SCALE
            vec![1,5,128,32,0,0,0,0], // initial state below START
        ] {
            let mut bytes=Vec::new();
            blob(&mut bytes,&corrupt);
            let mut src=Input(&bytes);
            assert!(Weights::open(&mut src).and_then(|w|w.done()).is_err());
        }
    }
}
