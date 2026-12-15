//! Exact block-max scoring for flat AND / OR plans on a single read snapshot.
//! Document frequencies are global. Only already admitted, filtered hits
//! can raise the cutoff. Equal scores must still pass through the ID tie break.
use super::*;
use crate::posting::{lanes,streams};

const WIDTH: usize = lanes::WINDOW;
const WORDS: usize = 16;
const BUFFER: usize = 384 * 1024;
type List = Vec<(u32,u32)>;
const SLACK:f64 = 1.0 + 64.0 * f64::EPSILON;

// No vector allocation for long direct lists. Since IDF is positive and
// common, both the incoming score threshold and the envelope are expressed
// as unscaled saturation. The caller adds every segment's full DF.
pub(super) fn single(db:&Connection, seg:i64, slots:usize, data:&[u8],
                     expected:u32, avg:f64, cutoff:f64, mut offer:impl FnMut(Ranked)->Result<f64>)->Result<bool> {
    let Some(prefix)=streams::impacts(data)? else {return Ok(false);};
    let m=Map::immutable(db,seg,true)?;
    ensure!(m.ids.len()==slots,"invalid sealed map");
    walk_single(&m,prefix,expected,avg,cutoff,&mut offer)?;
    Ok(true)
}

fn walk_single(m:&Map, prefix:&[u8], expected:u32, avg:f64, mut cutoff:f64,
               offer:&mut impl FnMut(Ranked)->Result<f64>)->Result<usize> {
    let mut blocks=streams::Blocks::new(prefix,m.ids.len(),expected as usize,avg)?;
    let mut skipped=0;
    while let Some(b)=blocks.next()? {
        if b.upper()*SLACK<cutoff {
            skipped+=1;
            continue;
        }
        b.score(|doc,weight| {
            let d=doc as usize;
            let penalty=1.2*(0.25+0.75*m.lengths[d] as f64/avg);
            let value=saturation(weight,penalty);
            if value>=cutoff {cutoff=offer(Ranked(m.ids[d],value))?;}
            Ok(())
        })?;
    }
    Ok(skipped)
}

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
    deferred:Vec<(usize,usize,Vec<u8>)>,
}

// Once the posting budget is exceeded, read only DFs for the remainder
// of the first pass, then stream one segment at a time in the second.
fn scan(db:&Connection, atoms:&[Atom], routes:&routing::Routes<'_>, union:bool,
        live:&Overlay, collect:bool, mut visit:impl FnMut(Batch)->Result<()>) -> Result<(u64,u64,Vec<u64>,bool)> {
    let mut df=vec![0u64;atoms.len()];
    let mut cost=0usize;
    let budget=BUFFER.min(crate::memory::scoring_bytes()/std::mem::size_of::<(u32,u32)>());
    let (docs,tokens)=routes.scan(db,atoms, |seg,slots,_count,probe| {
        let mut batch=Batch{seg,slots,lists:Vec::with_capacity(atoms.len()),deferred:Vec::new()};
        let reader=sharing::Reader::new(seg,slots);
        let mut nonempty=0;
        for (i,atom) in atoms.iter().enumerate() {
            let term=&atom.terms[0];
            let mut hits=Vec::new();
            if probe.may_contain(i) {
                lexicon::lookup_impacts(db,seg,term,false,|_,expected,data| {
                    probe.hit(i);
                    // Only dirty lists need to resolve deleted slots before
                    // the IDF pass. Publish membership before masking them.
                    if live.dirty(seg) {
                        hits=reader.frequencies(db,data,None)?;
                        ensure!(hits.len()==expected as usize,"invalid frequency in retired segment");
                        live.filter(seg,&mut hits);
                        df[i]+=hits.len() as u64;
                        if !hits.is_empty() { nonempty+=1; }
                        if collect {cost=cost.saturating_add(hits.capacity()+4);}
                        return Ok(false);
                    }
                    df[i]+=u64::from(expected);
                    if collect {cost=cost.saturating_add(expected as usize+4);}
                    if cost<=budget {
                        if let Some(prefix)=streams::impacts(data)? {
                            if collect {
                                cost=cost.saturating_add(prefix.len().div_ceil(8).saturating_sub(expected as usize));
                            }
                            if cost<=budget {
                                batch.deferred.push((i,expected as usize,prefix.to_vec()));
                            }
                        } else {
                            hits=reader.frequencies(db,data,None)?;
                            ensure!(hits.len()==expected as usize,"invalid frequency in block-max pass");
                        }
                        nonempty+=1;
                    }
                    Ok(false)
                })?;
            }
            batch.lists.push(hits);
        }
        if cost<=budget && nonempty>0 && (union || nonempty==atoms.len()) { visit(batch)?; }
        Ok(())
    })?;
    if !live.tail.ids.is_empty() {
        let mut lists=Vec::with_capacity(atoms.len());
        for (i,atom) in atoms.iter().enumerate() {
            let list=live.frequencies(db,atom)?;
            df[i]+=list.len() as u64;
            if collect {cost=cost.saturating_add(list.len()+4);}
            if cost<=budget {lists.push(list.as_ref().clone());}
        }
        if cost<=budget && (union || lists.iter().all(|list| !list.is_empty())) {
            visit(Batch{seg:0,slots:live.tail.ids.len(),lists,deferred:Vec::new()})?;
        }
    }
    let (docs,tokens)=live.totals((docs,tokens))?;
    Ok((docs,tokens,df,cost>budget))
}

#[derive(Default)]
struct Work {
    skipped:usize,
    scored:usize,
    decoded_blocks:usize,
    or_eliminated:usize,
    vector_windows:usize,
}

// Keep one timing pair per skew, anchor size, arity and cutoff bucket.
// No query text or document data survives. Sample both plans twice, then
// time one in 16 calls and retry the other plan once per 64 calls.
#[derive(Clone, Copy, Default)]
struct Timing { calls:u64, cost:[f64;2] }

impl Timing {
    fn choose(&mut self)->(bool,bool) {
        let i=self.calls;
        self.calls=self.calls.wrapping_add(1);
        if i<4 {return (i%2==0,true);}
        let rare=self.cost[1]<self.cost[0];
        (rare^(i%64==0),i%16==0)
    }
    fn record(&mut self, rare:bool, nanos_per_post:f64) {
        let avg=&mut self.cost[rare as usize];
        *avg=if *avg==0.0 {nanos_per_post} else {0.75 * *avg+0.25*nanos_per_post};
    }
}

thread_local! {
    static AND_TIMINGS: RefCell<[Timing;24]> =
        const { RefCell::new([Timing{calls:0,cost:[0.0;2]};24]) };
}

// Return the first ordinal >= target. Double the probed range until the
// gap is bracketed, then binary search just the last interval.
fn seek(rows:&[(u32,u32)], target:u32)->usize {
    if rows.is_empty() || rows[0].0>=target {return 0;}
    let mut hi=1;
    while hi<rows.len() && rows[hi].0<target {hi=hi*2+1;}
    let lo=hi/2+1;
    lo+rows[lo..hi.min(rows.len())].partition_point(|&(d,_)| d<target)
}

fn intersect(m:&Map, lists:&[List], idf:&[f64], avg:f64,
             offer:&mut impl FnMut(Ranked)->Result<f64>, cutoff:&mut f64,
             work:&mut Work)->Result<()> {
    let mut order=std::array::from_fn::<_,WORDS,_>(|i|i);
    let order=&mut order[..lists.len()];
    order.sort_unstable_by_key(|&i|lists[i].len());
    let first=order[0];
    let mut pos=[0usize;WORDS];
    'next: while let Some(&(doc,_))=lists[first].get(pos[first]) {
        for &i in &order[1..] {
            pos[i]+=seek(&lists[i][pos[i]..],doc);
            let Some(&(found,_))=lists[i].get(pos[i]) else {return Ok(())};
            if found>doc {
                pos[first]+=seek(&lists[first][pos[first]..],found);
                continue 'next;
            }
        }
        let d=doc as usize;
        ensure!(d<m.ids.len(),"posting outside AND intersection");
        let penalty=1.2*(0.25+0.75*m.lengths[d] as f64/avg);
        // Keep the original term order for bit-identical floating point sums.
        let mut value=0.0;
        for (i,list) in lists.iter().enumerate() {
            value+=idf[i]*saturation(list[pos[i]].1,penalty);
        }
        work.scored+=1;
        if value>=*cutoff {*cutoff=offer(Ranked(m.ids[d],value))?;}
        pos[first]+=1;
    }
    Ok(())
}

fn score(m:&Map, lists:&[List], idf:&[f64], avg:f64, union:bool,
         offer:&mut impl FnMut(Ranked)->Result<f64>, cutoff:&mut f64,
         work:&mut Work)->Result<()> {
    if !union && lists.len()>=2 {
        let mut short=usize::MAX;
        let mut long=0;
        for rows in lists {short=short.min(rows.len());long=long.max(rows.len());}
        if short==0 {return Ok(());}
        if long>=WIDTH && long>=4*short {
            let skew=usize::from(long>=16*short)+usize::from(long>=64*short);
            let bucket=8*skew+4*usize::from(short>=32)+2*usize::from(lists.len()>3)
                +usize::from(*cutoff>0.0);
            let (rare,sample)=AND_TIMINGS.with(|t| t.borrow_mut()[bucket].choose());
            let start=sample.then(Instant::now);
            if rare {
                intersect(m,lists,idf,avg,offer,cutoff,work)?;
            } else {
                score_blocks(m,lists,idf,avg,false,offer,cutoff,work)?;
            }
            if let Some(start)=start {
                let nanos=start.elapsed().as_nanos().max(1) as f64;
                let total=lists.iter().map(Vec::len).sum::<usize>();
                AND_TIMINGS.with(|t|t.borrow_mut()[bucket].record(rare,nanos/total as f64));
            }
            return Ok(());
        }
    }
    score_blocks(m,lists,idf,avg,union,offer,cutoff,work)
}

fn score_blocks(m:&Map, lists:&[List], idf:&[f64], avg:f64, union:bool,
         offer:&mut impl FnMut(Ranked)->Result<f64>, cutoff:&mut f64,
         work:&mut Work)->Result<()> {
    let mut cursors=[0usize;WORDS];
    let mut weights=[[0u32;WIDTH];WORDS];
    let mut masks=[0u128;WORDS];
    let mut max_tf=[0u32;WORDS];
    let mut values=[0.0;WIDTH];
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
        if !union {
            // Intersections cannot begin before the latest cursor. Skip
            // whole gaps by binary search for skewed document frequencies.
            let target=(0..n).map(|i|lists[i][cursors[i]].0 as usize).max().unwrap();
            if target>=next+WIDTH {
                for (i,list) in lists.iter().enumerate() {
                    let rows=&list[cursors[i]..];
                    if (rows[0].0 as usize)<target {
                        cursors[i]+=rows.partition_point(|&(d,_)| (d as usize)<target);
                        if cursors[i]==list.len() {return Ok(());}
                    }
                }
                next=target;
            }
        }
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
            if n==2 {
                // Joint two-axis envelope. Off the overlap, a document
                // receives just one contribution. On a sparse overlap the
                // support function is cheaper than scoring the entire OR.
                let mut both=masks[0]&masks[1];
                if both.count_ones()<=4 {
                    let mut joint=if union {
                        (idf[0]*saturation(max_tf[0],low)).max(idf[1]*saturation(max_tf[1],low))
                    } else {0.0};
                    while both!=0 && joint*SLACK<*cutoff {
                        let j=both.trailing_zeros() as usize;
                        both&=both-1;
                        let penalty=1.2*(0.25+0.75*m.lengths[block+j] as f64/avg);
                        joint=joint.max(idf[0]*saturation(weights[0][j],penalty)
                                       +idf[1]*saturation(weights[1][j],penalty));
                    }
                    if joint*SLACK<*cutoff {
                        work.skipped+=1;
                        block=end;
                        continue;
                    }
                }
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
        // Form a small term-by-document matrix only for dense windows.
        // Keep heap updates scalar and ordered, including exact ties.
        if end-block==WIDTH && n<=4 && eligible.count_ones()>=96 &&
            lanes::dense(&m.lengths[block..end],&weights[..n],&masks[..n],idf,avg,&mut values) {
            work.vector_windows+=1;
            work.scored+=eligible.count_ones() as usize;
            while eligible!=0 {
                let j=eligible.trailing_zeros() as usize;
                eligible&=eligible-1;
                if values[j]>=*cutoff {*cutoff=offer(Ranked(m.ids[block+j],values[j]))?;}
            }
            block=end;
            continue;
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

// If a document without i cannot reach the cutoff, every possible winner
// lies in i's support. Prefer an already decoded sparse support. Only pay
// for this extra bound when it can avoid substantial integer decoding.
fn required_or(count:&[usize;WORDS], coded:&[bool;WORDS], max:&[f64;WORDS],
               idf:&[f64], pending:usize, cutoff:f64)->Option<usize> {
    if cutoff<=0.0 || pending==0 {return None;}
    let mut best=None;
    for i in 0..idf.len() {
        if !(1..=32).contains(&count[i]) {continue;}
        let other=pending-if coded[i] {count[i]} else {0};
        if other<count[i]*idf.len() {continue;}
        // Sum the complement directly to avoid cancellation when the
        // candidate's own contribution is large.
        let rest:f64=(0..idf.len()).filter(|&j|j!=i).map(|j|max[j]*idf[j]).sum();
        if rest*SLACK<cutoff && best.is_none_or(|j:usize|(coded[i],count[i])<(coded[j],count[j])) {
            best=Some(i);
        }
    }
    best
}

fn anchor_can_win(m:&Map, rows:&[(u32,u32)], anchor:usize, max:&[f64;WORDS],
                  weights:&[u32;WORDS], idf:&[f64], avg:f64, cutoff:f64)->bool {
    rows.iter().any(|&(doc,weight)| {
        let penalty=1.2*(0.25+0.75*m.lengths[doc as usize] as f64/avg);
        let mut upper=0.0;
        for i in 0..idf.len() {
            // Both the hull at the current average and the maximum TF at
            // this length are upper bounds. Their minimum is tighter.
            let bound=if i==anchor {saturation(weight,penalty)}
                      else {max[i].min(saturation(weights[i],penalty))};
            upper+=idf[i]*bound;
        }
        upper*SLACK>=cutoff
    })
}

// Combine exact term maxima across each restart interval. The legacy and
// shared terms have materialized frequencies. For those lists evaluate the
// maximum on just this interval. A missed threshold jumps over ALL deferred
// integer codes in the interval, including those for a very common term.
fn score_deferred(m:&Map, batch:&Batch, idf:&[f64], avg:f64, union:bool,
         offer:&mut impl FnMut(Ranked)->Result<f64>, cutoff:&mut f64,
         work:&mut Work)->Result<()> {
    let n=idf.len();
    let mut streams=Vec::with_capacity(batch.deferred.len());
    let mut coded=[false;WORDS];
    for (i,count,prefix) in &batch.deferred {
        let mut cursor=streams::Blocks::new(prefix,batch.slots,*count,avg)?;
        let head=cursor.next()?;
        streams.push((*i,cursor,head));
        coded[*i]=true;
    }
    let mut cursors=[0usize;WORDS];
    let mut band=vec![List::new();n];
    for start in (0..batch.slots).step_by(streams::WIDTH) {
        let mut max=[0.0f64;WORDS];
        let mut weights=[0u32;WORDS];
        let mut count=[0usize;WORDS];
        let mut pending=0;
        let mut first=[0usize;WORDS];
        for (i,rows) in batch.lists.iter().enumerate() {
            if coded[i] {continue;}
            first[i]=cursors[i];
            while let Some(&(doc,weight))=rows.get(cursors[i]) {
                let d=doc as usize;
                if d>=start+streams::WIDTH {break;}
                ensure!(d<m.ids.len(),"posting outside deferred band");
                let penalty=1.2*(0.25+0.75*m.lengths[d] as f64/avg);
                max[i]=max[i].max(saturation(weight,penalty));
                weights[i]=weights[i].max(weight);
                cursors[i]+=1;
            }
            count[i]=cursors[i]-first[i];
        }
        for (i,_,head) in &streams {
            if let Some(b)=head {
                if b.start()==start {
                    max[*i]=b.upper();
                    weights[*i]=b.max_weight();
                    count[*i]=b.count();
                    pending+=b.count();
                }
            }
        }
        let upper:f64=(0..n).map(|i|max[i]*idf[i]).sum();
        let mut needed=(union || !max[..n].contains(&0.0)) && upper*SLACK>=*cutoff;
        let mut decoded=None;
        let mut eliminated=false;
        if needed && union {
            if let Some(a)=required_or(&count,&coded,&max,idf,pending,*cutoff) {
                let rows=if coded[a] {
                    let b=streams.iter().find(|(i,_,_)|*i==a)
                        .and_then(|(_,_,head)|head.as_ref()).context("missing OR anchor")?;
                    band[a].clear();
                    b.score(|d,w|{band[a].push((d,w)); Ok(())})?;
                    work.decoded_blocks+=1;
                    decoded=Some(a);
                    &band[a][..]
                } else {&batch.lists[a][first[a]..cursors[a]]};
                needed=anchor_can_win(m,rows,a,&max,&weights,idf,avg,*cutoff);
                eliminated=!needed;
            }
        }
        if needed {
            for i in 0..n {
                if decoded==Some(i) {continue;}
                band[i].clear();
                if !coded[i] {band[i].extend_from_slice(&batch.lists[i][first[i]..cursors[i]]);}
            }
        }
        for (i,cursor,head) in &mut streams {
            if let Some(b)=head {
                if b.start()!=start {continue;}
                if decoded!=Some(*i) {
                    if needed {
                        b.score(|d,w|{band[*i].push((d,w)); Ok(())})?;
                        work.decoded_blocks+=1;
                    } else if eliminated {work.or_eliminated+=1;}
                }
                *head=cursor.next()?;
            }
        }
        if needed {score(m,&band,idf,avg,union,offer,cutoff,work)?;}
        else {work.skipped+=1;}
    }
    Ok(())
}

pub(super) fn run(db:&Connection, atoms:&[Atom], routes:&routing::Routes<'_>, union:bool,
                  live:&Overlay, mut offer:impl FnMut(Ranked)->Result<f64>)->Result<()> {
    let mut batches=Vec::new();
    let (total,tokens,df,replay)=scan(db,atoms,routes,union,live,true,|b|{batches.push(b);Ok(())})?;
    if total==0 {return Ok(());}
    let idf:Vec<_>=df.into_iter().map(|n|inverse_frequency(total,n)).collect();
    let avg=tokens as f64/total as f64;
    let mut work=Work::default();
    let mut cutoff=0.0;
    let mut process=|b:Batch|->Result<()> {
        if b.seg==0 {
            return score(&live.tail,&b.lists,&idf,avg,union,&mut offer,&mut cutoff,&mut work);
        }
        let map=Map::immutable(db,b.seg,true)?;
        ensure!(map.ids.len()==b.slots,"directory size mismatch");
        if b.deferred.is_empty() {
            score(&map,&b.lists,&idf,avg,union,&mut offer,&mut cutoff,&mut work)
        } else {
            score_deferred(&map,&b,&idf,avg,union,&mut offer,&mut cutoff,&mut work)
        }
    };
    if replay {
        drop(batches);
        scan(db,atoms,routes,union,live,false,&mut process)?;
    } else {
        for b in batches {process(b)?;}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // In three bands the two independent maxima beat the threshold, but
    // one occurs only on very long pages. In the last band ties replace
    // existing winners. Reverse IDs and filtering exercise both boundaries.
    #[test]
    fn required_or_skips_payloads_and_keeps_late_ties()->Result<()> {
        let m=Map{ids:(1..=4096).rev().collect(),lengths:(0..4096).map(|d|
            if d<2048 || (d>=3584 && d%64==0) {440}
            else if d%64==0 {2000} else {100}).collect()};
        let docs:Vec<_>=(0..4096).map(|doc|Posting{
            doc,positions:vec![if m.lengths[doc as usize]==100 {doc%97} else {doc%379}]
        }).collect();
        let rare:Vec<_>=docs.iter().filter(|p|p.doc<2048 || p.doc%64==0).cloned().collect();
        let dense=posting::encode_ordered(&docs,&m.lengths)?;
        let sparse=posting::encode_ordered(&rare,&m.lengths)?;
        let dense_prefix=streams::impacts(&dense)?.expect("blocked common term");
        let sparse_prefix=streams::impacts(&sparse)?.expect("blocked rare term");
        let dense_rows=posting::frequencies(&dense,4096,None)?;
        let sparse_rows=posting::frequencies(&sparse,4096,None)?;
        let rank=|plan:usize|->Result<(Vec<(i64,u64)>,Work)> {
            let mut top=BinaryHeap::new();
            let mut cutoff=0.;
            let mut work=Work::default();
            let mut offer=|r:Ranked| {
                if r.0%5!=0 {
                    top.push(r);
                    if top.len()>11 {top.pop();}
                }
                Ok(if plan!=0 && top.len()==11 {top.peek().unwrap().1} else {0.0})
            };
            if plan==0 {
                // Independent scalar reference, without score_blocks or any
                // bounds. No shared SIMD path can hide a mismatch.
                for & (d,w) in &dense_rows {
                    let penalty=1.2*(0.25+0.75*m.lengths[d as usize] as f64/220.);
                    let mut score=saturation(w,penalty);
                    if let Ok(i)=sparse_rows.binary_search_by_key(&d,|p|p.0) {
                        score+=saturation(sparse_rows[i].1,penalty);
                    }
                    offer(Ranked(m.ids[d as usize],score))?;
                }
            } else {
                let mut batch=Batch{seg:1,slots:4096,lists:vec![List::new();2],
                    deferred:vec![(0,4096,dense_prefix.to_vec())]};
                if plan==1 {batch.lists[1]=sparse_rows.clone();}
                else {batch.deferred.push((1,rare.len(),sparse_prefix.to_vec()));}
                score_deferred(&m,&batch,&[1.,1.],220.,true,&mut offer,&mut cutoff,&mut work)?;
            }
            Ok((top.into_sorted_vec().into_iter().map(|r|(r.0,r.1.to_bits())).collect(),work))
        };
        let reference=rank(0)?.0;
        assert!(reference.iter().any(|&(id,_)|id<=512));
        for plan in [1,2] {
            let (found,work)=rank(plan)?;
            assert_eq!(found,reference);
            assert_eq!(work.or_eliminated,3);
            assert_eq!(work.decoded_blocks,if plan==1 {5} else {13});
            assert_eq!(work.vector_windows>0,lanes::accelerated());
            println!("OR_BOUND deferred={plan} decoded={} eliminated={} vector_windows={}",
                work.decoded_blocks,work.or_eliminated,work.vector_windows);
        }
        Ok(())
    }

    #[test]
    fn required_or_never_discards_a_tied_complement() {
        let mut count=[0;WORDS];
        count[..3].copy_from_slice(&[4,256,512]);
        let mut max=[0.;WORDS];
        max[..3].copy_from_slice(&[2.0,1.25,0.75]);
        let coded=[true;WORDS];
        for threshold in [0.0,2.0,2.0+4.0*f64::EPSILON] {
            assert_eq!(required_or(&count,&coded,&max,&[1.;3],772,threshold),None);
        }
        assert_eq!(required_or(&count,&coded,&max,&[1.;3],772,2.01),Some(0));
    }

    #[test]
    fn randomized_required_or_keeps_every_possible_winner() {
        let mut seed=4391u32;
        let mut random=|n:u32| {
            seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);
            ((u64::from(seed)*u64::from(n))>>32) as u32
        };
        let mut probes=0;
        let mut skipped=0;
        for trial in 0..1024 {
            let n=2+random(15) as usize;
            let docs=64;
            let avg=10f64.powf(random(40) as f64/10.);
            let map=Map{ids:(1..=docs as i64).collect(),
                lengths:(0..docs).map(|_|1+random(20000)).collect()};
            let idf:Vec<_>=(0..n).map(|_|10f64.powf((random(81) as f64-60.)/10.)).collect();
            let anchor=random(n as u32) as usize;
            let mut rows=vec![List::new();n];
            let mut real=[0f64;64];
            let mut count=[0;WORDS];
            let mut max=[0f64;WORDS];
            let mut weights=[0u32;WORDS];
            for i in 0..n {
                for d in 0..docs {
                    let take=if i==anchor {d==0 || random(32)==0} else {random(4)!=0};
                    if !take {continue;}
                    let w=1+random(200);
                    rows[i].push((d as u32,w));
                    count[i]+=1;
                    let penalty=1.2*(0.25+0.75*map.lengths[d] as f64/avg);
                    let term=saturation(w,penalty);
                    max[i]=max[i].max(term);
                    weights[i]=weights[i].max(w);
                    real[d]+=idf[i]*term;
                }
            }
            let pending=count.iter().sum();
            let winner=real.into_iter().fold(0f64,f64::max);
            let naive:f64=(0..n).map(|i|max[i]*idf[i]).sum();
            for cutoff in [winner, (winner+naive)*0.5] {
                if let Some(a)=required_or(&count,&[true;WORDS],&max,&idf,pending,cutoff) {
                    probes+=1;
                    if !anchor_can_win(&map,&rows[a],a,&max,&weights,&idf,avg,cutoff) {
                        skipped+=1;
                        assert!(winner<cutoff,"false negative in trial {trial}");
                    }
                }
            }
        }
        assert!(probes>skipped && skipped>0);
    }
    #[test]
    fn adaptive_and_keeps_exploring() {
        for faster in [true,false] {
            let mut timing=Timing::default();
            let mut kept=0;
            let mut sampled=0;
            for _ in 0..128 {
                let (rare,measure)=timing.choose();
                if rare==faster {kept+=1;}
                if measure {
                    timing.record(rare,if rare==faster {1.0} else {10.0});
                    sampled+=1;
                }
            }
            assert_eq!((kept,sampled),(125,11));
        }
    }

    #[test]
    fn randomized_and_matches_block_reference()->Result<()> {
        let mut seed=0x3579_2468u32;
        let mut rand=|| {
            seed=seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed>>8
        };
        for trial in 0..96 {
            let size=257+rand()%1536;
            let count=if trial%8==0 {WORDS} else {2+rand() as usize%4};
            let rare=rand() as usize%count;
            let step=5+rand()%90;
            let ties=trial%3==0;
            let m=Map{ids:(1..=i64::from(size)).rev().collect(),
                lengths:(0..size).map(|_|if ties {100} else {30+rand()%500}).collect()};
            let mut lists=vec![List::new();count];
            for (i,list) in lists.iter_mut().enumerate() {
                for d in 0..size {
                    let take=if i==rare {rand()%step==0} else {rand()%5!=0};
                    if take || (trial%2==0 && d%127==0) {
                        list.push((d,if ties {5} else {1+rand()%80}));
                    }
                }
            }
            let idf:Vec<_>=(0..count).map(|_|(1+rand()%100) as f64/13.0).collect();
            let ranked=|plan:u8|->Result<Vec<(i64,f64)>> {
                let mut top=BinaryHeap::new();
                let mut work=Work::default();
                let mut cutoff=0.0;
                let mut offer=|r:Ranked| {
                    if r.0%5!=0 {
                        top.push(r);
                        if top.len()>4 {top.pop();}
                    }
                    Ok(if plan!=0 && top.len()==4 {top.peek().unwrap().1} else {0.0})
                };
                match plan {
                    0=>score_blocks(&m,&lists,&idf,181.,false,&mut offer,&mut cutoff,&mut work)?,
                    1=>intersect(&m,&lists,&idf,181.,&mut offer,&mut cutoff,&mut work)?,
                    _=>score(&m,&lists,&idf,181.,false,&mut offer,&mut cutoff,&mut work)?,
                }
                Ok(top.into_sorted_vec().into_iter().map(|r|(r.0,r.1)).collect())
            };
            let reference=ranked(0)?;
            assert_eq!(ranked(1)?,reference,"galloping trial {trial}");
            assert_eq!(ranked(2)?,reference,"adaptive trial {trial}");
        }
        Ok(())
    }

    #[test]
    fn hull_skips_before_decoding_and_respects_ties_and_filters()->Result<()> {
        let m=Map{ids:(1..=4096).collect(),lengths:(0..4096).map(|i|2100+i%31).collect()};
        let docs:Vec<Posting>=(0..4096).map(|doc|Posting {
            doc,positions:if doc<512 {(0..50).map(|k|k*40+doc%39).collect()} else {vec![doc%1800]},
        }).collect();
        let data=posting::encode_ordered(&docs,&m.lengths)?;
        let prefix=streams::impacts(&data)?.expect("suitable dense posting");
        let dense=posting::frequencies(&data,4096,None)?;
        let sparse:List=(0..4096).filter(|i|i%3==0).map(|i|(i,5)).collect();
        for terms in 1..=3 {
            for union in [false,true] {
                let rank=|fast:bool|->Result<(Vec<(i64,f64)>,usize)> {
                    let mut top=BinaryHeap::new();
                    let mut cutoff=0.;
                    let mut work=Work::default();
                    let mut offer=|r:Ranked| {
                        if r.0%5!=0 {
                            top.push(r);
                            if top.len()>15 {top.pop();}
                        }
                        Ok(if fast && top.len()==15 {top.peek().unwrap().1} else {0.0})
                    };
                    let mut lists=vec![dense.clone(),sparse.clone(),dense.clone()];
                    lists.truncate(terms);
                    let idf=&[1.,0.1,0.2][..terms];
                    if !fast {
                        score(&m,&lists,idf,2100.,union,&mut offer,&mut cutoff,&mut work)?;
                    } else if terms==1 {
                        work.skipped=walk_single(&m,prefix,4096,2100.,0.,&mut offer)?;
                    } else {
                        let mut deferred=Vec::new();
                        for i in (0..terms).step_by(2) {
                            lists[i].clear();
                            deferred.push((i,4096,prefix.to_vec()));
                        }
                        let batch=Batch{seg:1,slots:4096,lists,deferred};
                        score_deferred(&m,&batch,idf,2100.,union,&mut offer,&mut cutoff,&mut work)?;
                    }
                    Ok((top.into_sorted_vec().into_iter().map(|r|(r.0,r.1)).collect(),work.skipped))
                };
                let reference=rank(false)?;
                let fast=rank(true)?;
                assert_eq!(fast.0,reference.0);
                assert!(fast.1>=7);
            }
        }
        Ok(())
    }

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
