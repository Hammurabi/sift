//! Recover short missing intervals from the publication source. No explicit
//! start, length or ordinal for individual gaps. Both sides infer them from
//! the original quotation offsets, in order. Never guess a separator.
use super::*;

const LIMIT:usize=32;
pub(super) type Gaps=Vec<Vec<u8>>;

fn holes(doc:&Doc,mut visit:impl FnMut(usize,usize)->Result<()>)->Result<()> {
    let mut end=doc.display.len();
    for (at,q) in &doc.quotes {
        if *at>end {visit(end,*at)?;}
        end=end.max(*at+q.len());
    }
    Ok(())
}

pub(super) fn capture(doc:&Doc,body:&str)->Result<Vec<u8>> {
    if doc.quotes.first().is_some_and(|(off,_)|*off<doc.display.len()) {return Ok(Vec::new());}
    let mut text=Vec::new();
    holes(doc,|a,b|{
        if b-a<=LIMIT {
            if text.is_empty(){text.push(LIMIT as u8);}
            text.extend_from_slice(body.get(a..b).context("invalid source interval")?.as_bytes());
        }
        Ok(())
    })?;
    Ok(text)
}

fn select(doc:&Doc,source:&[u8],limit:usize)->Result<Vec<u8>> {
    if source.is_empty() {return Ok(Vec::new());}
    let mut r=Input(source);
    let old=r.byte()? as usize;
    ensure!(old<=LIMIT,"invalid source gap limit");
    let mut out=Vec::new();
    holes(doc,|a,b|{
        if b-a<=old {
            let text=r.take(b-a)?;
            if b-a<=limit {
                if out.is_empty() {out.push(old.min(limit) as u8);}
                out.extend_from_slice(text);
            }
        }
        Ok(())
    })?;
    r.done()?;
    Ok(out)
}

fn write(gaps:&[Vec<u8>])->Result<Vec<u8>> {
    if gaps.iter().all(Vec::is_empty) {return Ok(Vec::new());}
    let mut raw=Vec::new();
    for row in gaps {
        if row.is_empty() {raw.push(0);} else {raw.extend(row);}
    }
    frame(&raw,6)
}

pub(super) fn best(docs:&[Doc],gaps:&[Vec<u8>],limit:usize)->Result<(Vec<u8>,Gaps)> {
    if gaps.is_empty() || limit<64 {return Ok(Default::default());}
    ensure!(docs.len()==gaps.len(),"invalid gap volume");
    if limit==usize::MAX {
        let wire=write(gaps)?;
        return Ok(if wire.is_empty() {Default::default()} else {(wire,gaps.to_vec())});
    }
    let mut lo=0;
    let mut hi=LIMIT+1;
    let mut best=Default::default();
    while hi>lo+1 {
        let mid=(lo+hi)/2;
        let selected=docs.iter().zip(gaps).map(|(d,v)|select(d,v,mid)).collect::<Result<Gaps>>()?;
        let wire=write(&selected)?;
        if wire.len()>limit {hi=mid;}
        else {
            if !wire.is_empty(){best=(wire,selected);}
            lo=mid;
        }
    }
    Ok(best)
}

pub(super) fn read(input:&mut Input<'_>,docs:&[Doc])->Result<Gaps> {
    let raw=input.frame()?;
    let mut r=Input(&raw);
    let mut out=Vec::with_capacity(docs.len());
    for doc in docs {
        let cap=r.byte()? as usize;
        ensure!(cap<=LIMIT,"invalid stored gap limit");
        let mut row=Vec::new();
        if cap!=0 {
            ensure!(doc.quotes.first().is_some_and(|(off,_)|*off>=doc.display.len()),
                    "gap overlaps retained text");
            row.push(cap as u8);
            holes(doc,|a,b|{
                if b-a<=cap {
                    let bytes=r.take(b-a)?;
                    std::str::from_utf8(bytes)?;
                    row.extend(bytes);
                }
                Ok(())
            })?;
            ensure!(row.len()>1,"gap without text");
        }
        out.push(row);
    }
    r.done()?;
    Ok(out)
}

// Only the resident view joins these intervals. The original quotation
// layout stays intact on disk, including on later source-free merges.
pub(super) fn restore(docs:&mut [Doc],rows:&Gaps)->Result<usize> {
    if rows.is_empty(){return Ok(0);}
    ensure!(rows.len()==docs.len(),"gap dimensions");
    let mut bridged=0;
    for (d,row) in docs.iter_mut().zip(rows) {
        if row.is_empty(){continue;}
        let mut input=Input(row);
        let width=input.byte()? as usize;
        let original=std::mem::take(&mut d.quotes);
        for (off,s) in original {
            let (start,target)=match d.quotes.last_mut() {
                Some((start,q))=>(*start,q),
                None=>(0,&mut d.display),
            };
            let end=start+target.len();
            if off>end && off-end<=width {
                let text=std::str::from_utf8(input.take(off-end)?)?;
                ensure!(off+s.len()-start<=16384,"bridge exceeded passage extent");
                target.push_str(text);
                target.push_str(&s);
                bridged+=1;
            } else {
                d.quotes.push((off,s));
            }
        }
        input.done()?;
    }
    Ok(bridged)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row()->Doc {
        Doc{display:"alpha".into(),quotes:vec![(8,"beta".into()),(17,"gamma".into()),
            (120,"delta".into())],..Default::default()}
    }

    #[test]
    fn short_gaps_keep_their_real_tokens_and_break_at_the_first_missing_byte()->Result<()> {
        let source="alpha - beta and gamma";
        let d=row();
        let data=capture(&d,source)?;
        let narrow=select(&d,&data,3)?;
        let mut rows=vec![d];
        assert_eq!(restore(&mut rows,&vec![narrow])?,1);
        assert_eq!(rows[0].display,"alpha - beta");
        assert_eq!(rows[0].quotes[0],(17,"gamma".to_owned()));
        let mut rows=vec![row()];
        let wire=write(&vec![data.clone()])?;
        let decoded=read(&mut Input(&wire),&rows)?;
        assert_eq!(decoded,[data]);
        assert_eq!(restore(&mut rows,&decoded)?,2);
        assert_eq!(rows[0].display,source);
        assert_eq!(rows[0].quotes,[(120,"delta".to_owned())]);
        assert!(read(&mut Input(&wire[..wire.len()-1]),&rows).is_err());
        Ok(())
    }
}
