//! Measure directed unit offsets on the unprojected tape. A missing word
//! breaks a link. Equal words preserve overlaps. A field break always resets
//! the predecessor. No surface text or pair of independent hits is a proof.
use super::*;

pub(super) fn measure(tape:&Tape, head:&[Word], extra:&Columns, pool:&Pool,
                      shown:&[usize])->Result<Vec<Vec<Edge>>> {
    let mut keys=head.iter().filter(|w|eligible(w.text))
        .map(|w|(w.text,w.code)).collect::<Vec<_>>();
    for word in extra.keys().filter(|w|eligible(w)) {
        if let Some(code)=pool.get(word) {keys.push((word.as_str(),code));}
    }
    keys.sort_unstable();
    keys.dedup();
    let mut rank=vec![0u32;pool.offsets.len()];
    let mut long=vec![false;keys.len()+1];
    for (i,(s,k)) in keys.iter().enumerate() {
        rank[*k as usize]=i as u32+1;
        long[i+1]=s.chars().nth(4).is_some();
    }
    let mut local=vec![0u16;keys.len()+1];
    let mut seen=Vec::<u32>::new();
    let mut events=Vec::<(u32,u32,u32,bool)>::new();
    let mut result=Vec::with_capacity(tape.lengths.len());
    for (i,fields) in tape.fields.chunks_exact(3).enumerate() {
        seen.clear();
        events.clear();
        for (f,data) in fields.iter().enumerate() {
            let mut last=0;
            for (p,id) in codes(data).enumerate() {
                let b=rank[id as usize];
                if b!=0 {
                    if local[b as usize]==0 {
                        local[b as usize]=1;
                        seen.push(b);
                    }
                    if last!=0 {
                        events.push((last,b,WEIGHTS[f],f==0 && p>=shown[i]));
                    }
                }
                last=b;
            }
        }
        let mut row=Vec::new();
        if seen.len()<=u16::MAX as usize {
            seen.sort_unstable();
            for (j,&k) in seen.iter().enumerate() {local[k as usize]=j as u16;}
            events.sort_unstable_by_key(|e|(e.0,e.1));
            // A frequent edge or an edge between two content terms is
            // useful even on a page where a visible instance also exists.
            for group in events.chunk_by(|x,y|x.0==y.0 && x.1==y.1) {
                if !group.iter().any(|e|e.3) {continue;}
                let (a,b,_,_)=group[0];
                if group.len()==1 && !(long[a as usize] && long[b as usize]) {continue;}
                let weight=group.iter().map(|e|e.2).sum();
                row.push((local[a as usize],local[b as usize],weight));
            }
        }
        for &k in &seen {local[k as usize]=0;}
        result.push(row);
    }
    Ok(result)
}
