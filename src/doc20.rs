//! Corpus-level dictionary and lossless document planes for rolling Atlas.
//! Files can be copied, opened and retired independently. Older 0.20a
//! frames carry a compressed dictionary. The 0.21a encoder instead charges
//! a local copy of any useful quote vocabulary against each winning frame.
use super::*;

#[path = "doc21.rs"]
mod doc21;

pub(super) fn best(docs:&[Doc], order:&[usize], dict:&[u8]) -> Result<Vec<u8>> {
    doc21::best(docs,order,dict)
}

pub(super) fn both(docs:&[Doc], order:&[usize], dict:&[u8]) -> Result<(Vec<u8>,Vec<u8>)> {
    doc21::both(docs,order,dict)
}

const TAG: &[u8] = b"S20D";
const DICT: usize = 8192;

// Seed the quotation dictionary from the global posting lists. No private
// literal from one page is sampled into another range. Keep the 0.20a
// ordering and byte ceiling for reproducibility.
pub(super) fn dictionary(keys:&Columns,n:usize)->Vec<u8> {
    if n<1024 {return Vec::new();}
    let mut ranked=keys.iter()
        .filter(|(k,r)| !k.starts_with(':') && k.len()>=4 && r.len()>=n.div_ceil(100))
        .map(|(k,r)|(r.len(),k.trim_start_matches('^')))
        .collect::<Vec<_>>();
    ranked.sort_unstable();
    let mut total=0;
    let mut chosen=Vec::new();
    for (_,word) in ranked.into_iter().rev() {
        if total+word.len()+1>DICT {break;}
        total+=word.len()+1;
        chosen.push(word);
    }
    let mut out=Vec::with_capacity(total);
    for word in chosen.into_iter().rev() {
        out.extend_from_slice(word.as_bytes());
        out.push(b' ');
    }
    out
}

// Weight text bytes, quotation metadata, postings and incompressible row
// identities separately. Bound both row count and skew. Keep adjacent
// ranges above the compactor's coalescing threshold whenever possible.
pub(super) fn boundaries(docs:&[Doc],columns:&Columns)->Vec<usize> {
    let n=docs.len();
    let cap=crate::draft19::ROLLING_LIMIT;
    if n<=cap {return vec![n];}
    let mut costs=docs.iter().map(|d|{
        let text=d.display.len()+d.title.len()+d.url.len()
            +d.quotes.iter().map(|q|q.1.len()+4).sum::<usize>();
        52+text*3/8
    }).collect::<Vec<_>>();
    for rows in columns.values() {
        for &(i,_) in rows {costs[i as usize]+=1;}
    }
    let total=costs.iter().sum::<usize>();
    let min_groups=n.div_ceil(cap-1);
    // A target near 3 MiB keeps the common lexicon amortized across
    // enough rows without forcing uniformly heavy files to the row cap.
    let groups=total.div_ceil(3_145_728).max(min_groups).min((n/(cap/2+1)).max(min_groups));
    let mean=total/groups;
    let mut bounds=Vec::with_capacity(groups);
    let mut start=0;
    let mut remaining=total;
    for left in (2..=groups).rev() {
        let even=(n-start)/left;
        let low=(n-start).saturating_sub((left-1)*(cap-1)).max((cap/2+1).min(even));
        let high=(cap-1).min(n-start-(left-1)*(cap/2+1).min(even));
        let goal=remaining/left;
        let mut size=even;
        let mut mass=costs[start..start+even].iter().sum::<usize>();
        // Keep boundaries stable for near-uniform input (especially when
        // recrawls differ by a few bytes). Move toward equal work otherwise.
        if mass.abs_diff(goal)>mean/64 {
            while mass<goal && size<high {mass+=costs[start+size];size+=1;}
            while size>low && mass-costs[start+size-1]>=goal {
                size-=1;mass-=costs[start+size];
            }
        }
        remaining-=mass;
        start+=size;
        bounds.push(start);
    }
    bounds.push(n);
    bounds
}

pub(super) fn inflate(bytes:&[u8],n:usize)->Result<Vec<u8>> {
    let Some(body)=bytes.strip_prefix(TAG) else {return Ok(zstd::bulk::decompress(bytes,n)?);};
    let mut input=Input(body);
    let dict=zstd::bulk::decompress(input.blob(DICT+256)?,DICT)?;
    ensure!(!dict.is_empty() && !input.0.is_empty(),"empty shared dictionary frame");
    Ok(zstd::bulk::Decompressor::with_dictionary(&dict)?.decompress(input.0,n)?)
}

// Fixture writer for reading the dictionary frames emitted by 0.20a.
#[cfg(test)]
fn pack(docs:&[Doc],order:&[usize],dict:&[u8])->Result<Vec<u8>> {
    let mut raw=Vec::new();
    put(&mut raw,docs.len()+2);
    for &i in order {put(&mut raw,i);}
    for &i in order {put(&mut raw,docs[i].len as usize);}
    for &i in order {raw.extend(docs[i].timestamp.to_le_bytes());}
    for col in 0..3 {
        for &i in order {
            let d=&docs[i];
            raw.extend([d.quality,d.seo,d.pagerank][col].to_le_bytes());
        }
    }
    for &i in order {
        let d=&docs[i];
        blob(&mut raw,d.lang.as_bytes());
        raw.push(match d.tier.as_str() {
            "compact"=>0,"passage"=>1,"full"=>2,_=>bail!("invalid document tier"),
        });
    }
    for &i in order {blob(&mut raw,docs[i].url.as_bytes());}
    // Separate interval gaps and widths from the literal alphabet. A
    // display, title and its out-of-line proofs share one text stream.
    // Overlapping title bytes reference the display directly.
    let mut text=Vec::new();
    for &i in order {
        let d=&docs[i];
        put(&mut raw,d.display.len());
        text.extend_from_slice(d.display.as_bytes());
        put(&mut raw,d.title.len());
        if let Some(at)=d.display.find(&d.title) {
            put(&mut raw,at+1);
        } else {
            put(&mut raw,0);
            text.extend_from_slice(d.title.as_bytes());
        }
        put(&mut raw,d.quotes.len());
        let mut end=0;
        for (off,s) in &d.quotes {
            ensure!(*off>=end && *off<=2<<20 && (1..=16384).contains(&s.len()),"invalid quote");
            put(&mut raw,*off-end);
            put(&mut raw,s.len());
            end=*off+s.len();
            // The structural plane already describes every boundary.
            // Avoid adding filler bytes to the literal alphabet.
            text.extend_from_slice(s.as_bytes());
        }
        ensure!(raw.len()+text.len()<=MAX_RAW,"split joint document frame");
    }
    blob(&mut raw,&text);
    drop(text);
    for d in docs {raw.extend(d.digest);}
    ensure!(raw.len()<=MAX_RAW && dict.len()<=DICT,"large joint document frame");
    if dict.is_empty() {return frame(&raw,18);}
    let mut block=TAG.to_vec();
    blob(&mut block,&zstd::bulk::compress(dict,3)?);
    let mut codec=zstd::bulk::Compressor::with_dictionary(18,dict)?;
    block.extend(codec.compress(&raw)?);
    let mut file=Vec::new();
    put(&mut file,raw.len());
    blob(&mut file,&block);
    Ok(file)
}

pub(super) fn unpack(mut r:Input<'_>,n:usize,separated:bool)->Result<Vec<Doc>> {
    if !separated && Input(r.0).num(n)? == n {
        r.num(n)?;
        return doc21::decode(r,n);
    }
    let mut docs=(0..n).map(|_|Doc::default()).collect::<Vec<_>>();
    let mut order=Vec::with_capacity(n);
    let mut seen=vec![false;n];
    for _ in 0..n {
        let i=r.num(n-1)?;
        ensure!(!seen[i],"duplicate joint document");
        seen[i]=true;
        order.push(i);
    }
    for &i in &order {
        docs[i].len=r.num(4<<20)? as u32;
        ensure!(docs[i].len>0,"empty document norm");
    }
    for &i in &order {docs[i].timestamp=i64::from_le_bytes(r.take(8)?.try_into()?);}
    for &i in &order {docs[i].quality=r.score()?;}
    for &i in &order {docs[i].seo=r.score()?;}
    for &i in &order {docs[i].pagerank=r.score()?;}
    for &i in &order {
        docs[i].lang=r.string(4096)?;
        docs[i].tier=match r.byte()? {
            0=>"compact",1=>"passage",2=>"full",_=>bail!("unknown joint document tier"),
        }.to_owned();
    }
    for &i in &order {docs[i].url=r.string(65536)?;}
    // Scan the layout first to locate the text reservoir. Parsing it twice
    // avoids a second potentially attacker-sized allocation for all spans.
    let mut layout=Input(r.0);
    for _ in 0..n {
        r.num(2<<20)?;r.num(2<<20)?;r.num((2<<20)+1)?;
        let count=r.num(1024)?;
        for _ in 0..count {r.num(2<<20)?;r.num(16384)?;}
    }
    let mut text=Input(r.blob(MAX_RAW)?);
    for i in order {
        let d=&mut docs[i];
        d.display=std::str::from_utf8(text.take(layout.num(2<<20)?)?)?.to_owned();
        let width=layout.num(2<<20)?;
        let at=layout.num(d.display.len()+1)?;
        d.title=if at==0 {
            std::str::from_utf8(text.take(width)?)?
        } else {
            d.display.get(at-1..at-1+width).context("invalid title reference")?
        }.to_owned();
        let count=layout.num(1024)?;
        d.quotes.reserve_exact(count);
        let mut end=0;
        for _ in 0..count {
            let offset=end+layout.num(2<<20)?;
            let len=layout.num(16384)?;
            ensure!(offset<=2<<20 && len>0 && (!separated || text.byte()?==b' '),"invalid joint quotation");
            d.quotes.push((offset,std::str::from_utf8(text.take(len)?)?.to_owned()));
            end=offset+len;
        }
    }
    text.done()?;
    for d in &mut docs {d.digest=r.take(32)?.try_into()?;}
    r.done()?;
    Ok(docs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_frame_preserves_intervals_and_title_references()->Result<()> {
        let docs=vec![
            Doc{len:14,title:"été".into(),display:"en été".into(),tier:"passage".into(),
                timestamp:111,digest:[42;32],seo:0.21,quality:0.47,
                quotes:vec![(204,"a bridge".into()),(400,"جسر".into())],..Doc::default()},
            Doc{len:21,title:"Elsewhere".into(),display:"An excerpt.".into(),
                tier:"full".into(),..Doc::default()},
        ];
        let dict=b" en ete bridge weather high groundwater ";
        let file=pack(&docs,&[1,0],dict)?;
        let raw=Input(&file).frame()?;
        assert_eq!(unpack_docs(&raw,docs.len())?,docs);
        assert!(Input(&file[..file.len()-2]).frame().is_err());
        assert!(inflate(b"S20D\x00",1).is_err());
        for len in 0..raw.len() {assert!(unpack_docs(&raw[..len],2).is_err());}
        let mut bad=raw.clone();
        bad[2]=bad[1];
        assert!(unpack_docs(&bad,2).is_err());
        Ok(())
    }

    #[test]
    fn ranges_adapt_to_skew_and_leave_room_at_the_tail() {
        let mut docs=(0..9000).map(|_|Doc::default()).collect::<Vec<_>>();
        let uniform=boundaries(&docs,&Columns::new());
        assert_eq!(uniform,vec![3000,6000,9000]);
        for d in &mut docs[..3000] {d.display="az".repeat(512);}
        let cuts=boundaries(&docs,&Columns::new());
        assert!(cuts[0]<uniform[0]);
        assert_eq!(cuts.last(),Some(&9000));
        for n in [4353,4354,8702,8703,8704,8998,9000] {
            let mut start=0;
            for end in boundaries(&docs[..n],&Columns::new()) {
                assert!(start<end && end-start<crate::draft19::ROLLING_LIMIT);
                start=end;
            }
            assert_eq!(start,n);
        }
    }
}
