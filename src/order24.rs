//! Directional, unit-distance positions in the local alphabet of each row.
//! Full columns carry both positive and negative information. Additional
//! measured edges are positive facts only. Keep the two streams distinct.
use super::*;
use crate::draft_words::{eligible, Edge};

const MAGIC24:&[u8]=b"AD24";
type Plane=Vec<Vec<Edge>>;

#[derive(Default)]
pub(super) struct Order {
    pub rows:Plane,
    pub gaps:gaps24::Gaps,
    pub gap_bytes:usize,
    pub total_bytes:usize,
    pub moved:usize,
    pub extra_bytes:usize,
}

// Posting membership in a surviving document is unchanged by a merge.
// Consequently the local coordinates survive interleaving and renumbering.
fn alphabet(n:usize, columns:&Columns)->(Vec<&str>,Vec<Vec<u32>>,Vec<usize>) {
    let mut keys=Vec::new();
    let mut ids=vec![vec![];n];
    for (name,rows) in columns {
        if !eligible(name) {continue;}
        let code=keys.len() as u32;
        keys.push(name.as_str());
        for &(i,_) in rows {ids[i as usize].push(code);}
    }
    let widths=ids.iter().map(|r|if r.len()>65535 {0} else {r.len()}).collect();
    (keys,ids,widths)
}

pub(super) fn read(input:&mut Input<'_>,docs:&[Doc],columns:&mut Columns)->Result<Order> {
    let size=input.0.len();
    let n=docs.len();
    let tag=input.take(4)?;
    ensure!(tag==MAGIC24 || tag==b"AG24","unknown adjacency version");
    let (keys,ids,widths)=alphabet(n,columns);
    let measured=links::unpack(input.blob(MAX_RAW)?,&widths)?;
    let extra=input.blob(MAX_RAW)?;
    let rows=links::unpack(extra,&widths)?;
    let left=input.0.len();
    let gaps=if tag==b"AG24" {gaps24::read(input,docs)?} else {Vec::new()};
    let gap_bytes=left-input.0.len();
    let mut total=columns.values().map(Vec::len).sum::<usize>();
    let original=total;
    let mut recovered=Columns::new();
    let mut key_bytes=0;
    for (i,pairs) in measured.into_iter().enumerate() {
        for (a,b,w) in pairs {
            let at=|j:u16|keys[ids[i][j as usize] as usize];
            let key=format!("^{} {}",at(a),at(b));
            total+=1;
            ensure!(total<=MAX_ROWS && w<=25*(4<<20),"invalid relocated posting");
            let list=recovered.entry(key).or_default();
            if list.is_empty() {
                key_bytes+=at(a).len()+at(b).len()+2;
                ensure!(key_bytes<=MAX_RAW,"oversized pair dictionary");
            }
            list.push((i as u32,w));
        }
        ensure!(columns.len()+recovered.len()<=MAX_KEYS,"oversized restored dictionary");
    }
    drop(keys);
    for (key,list) in recovered {
        ensure!(columns.insert(key,list).is_none(),"repeated pair column");
    }
    ensure!(rows.iter().flatten().all(|e|e.2<=25*(4<<20)),"invalid adjacency frequency");
    Ok(Order{rows,gaps,gap_bytes,total_bytes:size-input.0.len(),moved:total-original,extra_bytes:extra.len()})
}

// Re-encode sparse pair columns as local positions. Preserve every row
// including out-of-prefix, title and URL contributions. Retain the old
// frame when the dictionary representation was already more economical.
fn relocate(docs:&[Doc],columns:&Columns,keys:&[&str],ids:&[Vec<u32>],widths:&[usize],
            score:&mut Vec<u8>)->Result<Vec<u8>> {
    let mut moved=vec![Vec::<Edge>::new();docs.len()];
    let mut alternative=Columns::new();
    let mut count=0usize;
    for (key,rows) in columns {
        let local=||->Option<(u32,u32)>{
            if rows.len()>10 {return None;}
            let (a,b)=key.strip_prefix('^')?.split_once(' ')?;
            Some((keys.binary_search(&a).ok()? as u32,keys.binary_search(&b).ok()? as u32))
        };
        if let Some((a,b))=local() {
            let start=count;
            for &(i,w) in rows {
                let j=i as usize;
                if widths[j]==0 {break;}
                let (Ok(x),Ok(y))=(ids[j].binary_search(&a),ids[j].binary_search(&b)) else {break;};
                moved[j].push((x as u16,y as u16,w));
                count+=1;
            }
            if count-start==rows.len() {continue;}
            for &(i,_) in rows.iter().take(count-start) {moved[i as usize].pop();}
            count=start;
        }
        alternative.insert(key.clone(),rows.clone());
    }
    if count==0 || count>MAX_RAW/8 {return Ok(vec![0]);}
    for v in &mut moved {v.sort_unstable();}
    let packed=links::pack(&moved,widths)?;
    let candidate=pack_ordered(docs,&alternative,15,true)?.0;
    if packed.len()+candidate.len()+16>=score.len() {return Ok(vec![0]);}
    *score=candidate;
    Ok(packed)
}

fn extension(moved:&[u8],extra:&[u8],wire:&[u8])->Vec<u8>{
    let mut buf=if wire.is_empty() {MAGIC24} else {b"AG24"}.to_vec();
    blob(&mut buf,moved);
    blob(&mut buf,extra);
    buf.extend_from_slice(wire);
    buf
}

// The budget is the actual old file on the same input. Reserve some of
// the savings for SQLite side files. No prediction can overrule final size.
pub(super) fn encode(docs:&[Doc],columns:&Columns,score:&mut Vec<u8>,savings:usize,
                     proposed:&[Vec<Edge>],bridges:&[Vec<u8>],merge:bool)
                     ->Result<(Vec<u8>,Plane,gaps24::Gaps)> {
    if proposed.is_empty() {return Ok(Default::default());}
    let n=docs.len();
    ensure!(proposed.len()==n,"adjacency count mismatch");
    let (keys,ids,widths)=alphabet(n,columns);
    let before=score.len();
    let moved=if n>=512 {relocate(docs,columns,&keys,&ids,&widths,score)?} else {vec![0]};
    // Existing facts follow their stable ID through compaction. No
    // dependence on the original source or inference from a co-occurrence.
    if merge {
        let (wire,selected)=gaps24::best(docs,bridges,usize::MAX)?;
        if moved==[0] && proposed.iter().all(Vec::is_empty) && wire.is_empty() {
            return Ok(Default::default());
        }
        let encoded=links::pack(proposed,&widths)?;
        return Ok((extension(&moved,&encoded,&wire),proposed.to_vec(),selected));
    }
    let room=before+savings-score.len();
    let base=extension(&moved,&[0],&[]);
    let available=room.saturating_sub(base.len());
    let budget=room.saturating_sub((available/16).max(n.div_ceil(2)));
    let (wire,selected)=gaps24::best(docs,bridges,budget.saturating_sub(base.len())*2/5)?;
    let mut best=if moved==[0] && wire.is_empty() {Vec::new()} else {extension(&moved,&[0],&wire)};
    let mut accepted=if best.is_empty() {Vec::new()} else {vec![vec![];n]};
    if budget<=best.len()+32 {return Ok((best,accepted,selected));}

    // Favor repeated, top-ranking and independently supported word pairs.
    // The local DF product improves coverage of reusable terms. The two
    // endpoint IDs are only coordinates, never a proof of adjacency.
    let df=keys.iter().map(|k|columns[*k].len() as u64).collect::<Vec<_>>();
    let mut known=std::collections::HashSet::new();
    for key in columns.keys() {
        if let Some((a,b))=key.strip_prefix('^').and_then(|k|k.split_once(' ')) {
            if let (Ok(x),Ok(y))=(keys.binary_search(&a),keys.binary_search(&b)) {
                known.insert((x as u32,y as u32));
            }
        }
    }
    let mut choices=Vec::new();
    let keep=(budget*2).clamp(65536,1_000_000);
    let avg=docs.iter().map(|d|d.len as u64).sum::<u64>()/n as u64;
    for (i,events) in proposed.iter().enumerate() {
        for &(a,b,w) in events {
            ensure!((a as usize)<widths[i] && (b as usize)<widths[i],"bad local word rank");
            let x=ids[i][a as usize];
            let y=ids[i][b as usize];
            if known.contains(&(x,y)) {continue;}
            let support=(df[x as usize]*df[y as usize]).ilog2()+1;
            let gain=(u64::from(w)*65536)/(avg+3*u64::from(docs[i].len));
            let score=(1+support as u64)*(1+gain).isqrt();
            choices.push((std::cmp::Reverse(score),i as u32,(a,b,w)));
            if choices.len()==2*keep {
                choices.select_nth_unstable(keep);
                choices.truncate(keep);
            }
        }
    }
    // Price the encoded winner, shrinking the cut on overshoot. The
    // small integer overhead and entropy tables are part of the charge.
    if !choices.is_empty() {
        let mut cut=((budget-best.len())*4/9).clamp(1,choices.len());
        let mut minimum=0usize;
        let mut maximum=choices.len()+1;
        for _ in 0..7 {
            if cut<choices.len() {choices.select_nth_unstable(cut);}
            let mut rows=vec![Vec::new();n];
            for &(_,i,e) in &choices[..cut] {rows[i as usize].push(e);}
            for row in &mut rows {row.sort_unstable();}
            let extra=links::pack(&rows,&widths)?;
            let trial=extension(&moved,&extra,&wire);
            let len=trial.len();
            if len<=budget {
                best=trial; accepted=rows; minimum=cut;
                if budget-len<128 {break;}
            } else {maximum=cut;}
            if maximum<=minimum+1 {break;}
            let price=extra.len().max(1);
            let ideal=(cut as u64 * budget.saturating_sub(len-price) as u64 /price as u64) as usize;
            let next=if len>budget {ideal*95/100} else {ideal};
            cut=if next<=minimum || next>=maximum {(minimum+maximum)/2} else {next};
        }
    }
    ensure!(best.len()<=room,"adjacency exceeds original frame");
    Ok((best,accepted,selected))
}
