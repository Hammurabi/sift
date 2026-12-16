//! Resident adjacency. Positive entries own full weights. A small negative
//! filter for retained text is rebuilt at open and never authorizes a match.
use super::*;

#[derive(Default)]
pub(super) struct Pairs {
    ranges:Vec<(u64,u32)>,
    postings:Rows,
    masks:Vec<[u64;8]>,
    on_disk:usize,
    moved:usize,
    extra:usize,
    gap_bytes:usize,
}

impl Pairs {
    pub(super) fn build(columns:&Columns,n:usize,order:super::super::order24::Order)->Result<Self> {
        ensure!(order.rows.is_empty() || order.rows.len()==n,"invalid adjacency extent");
        let mut out=Self{on_disk:order.total_bytes,moved:order.moved,extra:order.extra_bytes,gap_bytes:order.gap_bytes,
            masks:vec![[0;8];n],..Default::default()};
        if order.rows.iter().all(Vec::is_empty) {return Ok(out);}
        let mut local=vec![Vec::<u32>::new();n];
        for (code,(key,list)) in columns.iter().enumerate() {
            if !crate::draft_words::eligible(key) {continue;}
            for &(i,_) in list {
                if !order.rows[i as usize].is_empty() {local[i as usize].push(code as u32);}
            }
        }
        let mut data=Vec::new();
        for (i,pairs) in order.rows.into_iter().enumerate() {
            for (a,b,w) in pairs {
                let key=(u64::from(local[i][a as usize])<<32) | u64::from(local[i][b as usize]);
                data.push((key,i as u32,w));
            }
        }
        data.sort_unstable();
        out.postings.reserve_exact(data.len());
        for (key,i,w) in data {
            if out.ranges.last().is_none_or(|p|p.0!=key) {
                out.ranges.push((key,out.postings.len() as u32));
            }
            out.postings.push((i,w));
        }
        out.ranges.shrink_to_fit();
        Ok(out)
    }

    pub(super) fn bytes(&self)->usize {
        self.ranges.capacity()*size_of::<(u64,u32)>()+self.postings.capacity()*8+self.masks.capacity()*64
    }

    pub(super) fn record(&mut self,doc:usize,h:u64) {
        let m=&mut self.masks[doc];
        for v in [h,h>>24] {m[((v>>6)&7) as usize]|=1<<(v&63);}
    }
}

#[inline]
pub(super) fn token(s:&str)->u64 {
    // False positives here only trigger exact verification.
    s.as_bytes().iter().fold(0xcbf29ce484222325u64,|h,&c|(h^u64::from(c)).wrapping_mul(0x100000001b3))
}

#[inline]
pub(super) fn combine(a:u64,b:u64)->u64 {
    let v=(a.rotate_left(27)^b).wrapping_mul(0x9e3779b97f4a7c15);
    v^(v>>33)
}

impl Segment {
    pub(crate) fn adjacency_stats(&self)->[usize;5] {
        let p=&self.pairs;
        [p.on_disk,p.moved,p.extra,p.postings.len(),p.gap_bytes]
    }

    fn rank_pair(&self,a:&str,b:&str)->Option<u64> {
        let d=&self.index.columns;
        Some((d.find(a)?.0 as u64)<<32 | d.find(b)?.0 as u64)
    }

    pub(super) fn adjacent(&self,a:&str,b:&str)->&[(u32,u32)] {
        let p=&self.pairs;
        if p.ranges.is_empty() {return &[];}
        let Some(k)=self.rank_pair(a,b) else {return &[];};
        let Ok(at)=p.ranges.binary_search_by_key(&k,|v|v.0) else {return &[];};
        let end=p.ranges.get(at+1).map_or(p.postings.len(),|v|v.1 as usize);
        &p.postings[p.ranges[at].1 as usize..end]
    }

    pub(super) fn pair_hash(a:&str,b:&str)->u64 {combine(token(a),token(b))}

    pub(super) fn may_have(&self,ordinal:usize,hash:u64)->bool {
        let Some(m)=self.pairs.masks.get(ordinal) else {return true;};
        [hash,hash>>24].into_iter().all(|v|m[((v>>6)&7) as usize] & (1<<(v&63))!=0)
    }
}
