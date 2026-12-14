//! Exact block-max scoring for flat AND / OR plans on a clean snapshot.
//! Document frequencies are global. Only already admitted, filtered hits
//! can raise the cutoff. Equal scores must still pass through the ID tie break.
use super::*;

const WIDTH: usize = 128;
const WORDS: usize = 16;
const BUFFER: usize = 384 * 1024;
type List = Vec<(u32,u32)>;

pub(super) fn eligible(atoms:&[Atom],expr:&Expr)->Option<bool> {
    let (parts,union)=match expr {
        Expr::And(a)=>(a,false), Expr::Or(a)=>(a,true), _=>return None,
    };
    if !(2..=WORDS).contains(&atoms.len()) || parts.len()!=atoms.len() {return None;}
    for (i,a) in atoms.iter().enumerate() {
        if a.terms.len()!=1 || a.prefix || a.field.is_some() ||
           !matches!(&parts[i],Expr::Atom(j) if *j==i) {return None;}
    }
    Some(union)
}

struct Batch {
    seg:i64,
    slots:usize,
    lists:Vec<List>,
}

// Once the posting budget is exceeded, read only DFs for the remainder
// of the first pass, then stream one segment at a time in the second.
fn scan(db:&Connection, atoms:&[Atom], routes:&routing::Routes<'_>, union:bool,
        collect:bool, mut visit:impl FnMut(Batch)->Result<()>) -> Result<(u64,u64,Vec<u64>,bool)> {
    let mut q=db.prepare_cached("SELECT seg,slots,tokens FROM packed_segments ORDER BY hi")?;
    let mut rows=q.query([])?;
    let mut df=vec![0u64;atoms.len()];
    let (mut docs,mut tokens,mut cost)=(0u64,0u64,0usize);
    while let Some(row)=rows.next()? {
        let seg:i64=row.get(0)?;
        let slots=row.get::<_,u32>(1)? as usize;
        let count=row.get::<_,i64>(2)? as u64;
        ensure!((1..=MAX_DOCS).contains(&slots) && count>=slots as u64 && count<=MAX_TOKENS,
                "invalid directory for block-max scoring");
        docs+=slots as u64;
        tokens+=count;
        let mut batch=Batch{seg,slots,lists:Vec::with_capacity(atoms.len())};
        let reader=sharing::Reader::new(seg,slots);
        let mut nonempty=0;
        for (i,atom) in atoms.iter().enumerate() {
            let term=&atom.terms[0];
            let mut hits=Vec::new();
            if routes.may_contain(seg,term) {
                lexicon::lookup(db,seg,term,false,|_,expected,data| {
                    df[i]+=u64::from(expected);
                    if collect {cost=cost.saturating_add(expected as usize+4);}
                    if cost<=BUFFER {
                        hits=reader.frequencies(db,data,None)?;
                        ensure!(hits.len()==expected as usize,"invalid frequency in block-max pass");
                    }
                    Ok(false)
                })?;
            }
            nonempty+=usize::from(!hits.is_empty());
            batch.lists.push(hits);
        }
        if cost<=BUFFER && nonempty>0 && (union || nonempty==atoms.len()) { visit(batch)?; }
    }
    Ok((docs,tokens,df,cost>BUFFER))
}

#[derive(Default)]
struct Work { skipped:usize, scored:usize }

fn score(m:&Map, lists:&[List], idf:&[f64], avg:f64, union:bool,
         offer:&mut impl FnMut(Ranked)->Result<f64>, cutoff:&mut f64,
         work:&mut Work)->Result<()> {
    let mut cursors=[0usize;WORDS];
    let mut weights=[[0u32;WIDTH];WORDS];
    let mut masks=[0u128;WORDS];
    let mut max_tf=[0u32;WORDS];
    let n=lists.len();
    let mut block=0;
    while block<m.ids.len() {
        // Leap over completely empty windows, including long sparse tails.
        let mut next=usize::MAX;
        for (i,list) in lists.iter().enumerate() {
            if let Some(&(d,_))=list.get(cursors[i]) { next=next.min(d as usize); }
            else if !union {return Ok(());}
        }
        if next==usize::MAX {break;}
        block=next/WIDTH*WIDTH;
        let end=(block+WIDTH).min(m.ids.len());
        ensure!(block<end,"posting outside score block");
        let mut eligible=if union {0u128} else {u128::MAX};
        for (i,list) in lists.iter().enumerate() {
            let mut mask=0u128;
            let mut high=0u32;
            while let Some(&(doc,tf))=list.get(cursors[i]) {
                if doc as usize>=end {break;}
                let j=doc as usize-block;
                weights[i][j]=tf;
                mask|=1u128<<j;
                high=high.max(tf);
                cursors[i]+=1;
            }
            masks[i]=mask;
            max_tf[i]=high;
            if union {eligible|=mask;} else {eligible&=mask;}
        }
        if eligible!=0 && *cutoff>0.0 {
            let shortest=*m.lengths[block..end].iter().min().unwrap();
            let low=1.2*(0.25+0.75*shortest as f64/avg);
            let mut upper=0.0;
            for i in 0..n { upper+=idf[i]*saturation(max_tf[i],low); }
            // Inflate the bound to cover rounding in the weighted sum.
            let slack=1.0+64.0*f64::EPSILON;
            if upper*slack<*cutoff {
                work.skipped+=1;
                block=end;
                continue;
            }
            if union {
                // A result lacking word i is bounded by the remaining
                // maxima. This also prunes common-only hits in a rare OR.
                for i in 0..n {
                    let contribution=idf[i]*saturation(max_tf[i],low);
                    if upper-contribution+upper*64.0*f64::EPSILON<*cutoff {eligible&=masks[i];}
                }
            }
        }
        while eligible!=0 {
            let j=eligible.trailing_zeros() as usize;
            let bit=1u128<<j;
            eligible&=eligible-1;
            let d=block+j;
            let penalty=1.2*(0.25+0.75*m.lengths[d] as f64/avg);
            let mut value=0.0;
            for i in 0..n {
                if masks[i]&bit!=0 {value+=idf[i]*saturation(weights[i][j],penalty);}
            }
            work.scored+=1;
            if value>=*cutoff {*cutoff=offer(Ranked(m.ids[d],value))?;}
        }
        block=end;
    }
    Ok(())
}

pub(super) fn run(db:&Connection, atoms:&[Atom], routes:&routing::Routes<'_>, union:bool,
                  mut offer:impl FnMut(Ranked)->Result<f64>)->Result<()> {
    let mut batches=Vec::new();
    let (total,tokens,df,replay)=scan(db,atoms,routes,union,true,|b|{batches.push(b);Ok(())})?;
    if total==0 {return Ok(());}
    let idf:Vec<_>=df.into_iter().map(|n|inverse_frequency(total,n)).collect();
    let avg=tokens as f64/total as f64;
    let mut work=Work::default();
    let mut cutoff=0.0;
    let mut process=|b:Batch|->Result<()> {
        let map=Map::immutable(db,b.seg,true)?;
        ensure!(map.ids.len()==b.slots,"directory size mismatch");
        score(&map,&b.lists,&idf,avg,union,&mut offer,&mut cutoff,&mut work)
    };
    if replay {
        drop(batches);
        scan(db,atoms,routes,union,false,&mut process)?;
    } else {
        for b in batches {process(b)?;}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn safe_bounds_skip_blocks_and_agree_with_exhaustive_scores()->Result<()> {
        let m=Map{ids:(1..=4096).collect(),lengths:(0..4096).map(|i|100+i%23).collect()};
        let list:List=(0..4096).map(|i|(i,if i<128 {250} else {5})).collect();
        let lists=[list,(0..4096).filter(|d|d%3!=0).map(|i|(i,5)).collect()];
        for union in [false,true] {
            let ranked=|prune:bool|->Result<(Vec<(i64,f64)>,Work)> {
                let mut work=Work::default();
                let mut top=BinaryHeap::new();
                let mut cutoff=0.0;
                score(&m,&lists,&[1.0,0.3],111.,union,&mut |item| {
                    top.push(item);
                    if top.len()>16 {top.pop();}
                    Ok(if prune && top.len()==16 {top.peek().unwrap().1} else {0.0})
                },&mut cutoff,&mut work)?;
                Ok((top.into_sorted_vec().into_iter().map(|r|(r.0,r.1)).collect(),work))
            };
            let full=ranked(false)?;
            let fast=ranked(true)?;
            assert_eq!(full.0,fast.0);
            assert_eq!(fast.1.skipped,31);
            assert!(fast.1.scored<full.1.scored);
        }
        Ok(())
    }
}
