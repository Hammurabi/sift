//! Bounded online estimate of how much new wording an incoming page adds.
//! Features never leave the writer or enter user-facing relevance scores.
const LANDMARKS: usize = 16;
const CELLS: usize = 16_384;

#[derive(Default)]
pub(crate) struct Model {
    // 64 KiB once initialized. A tag collision can change a small admission
    // weight, never equality, indexing, or eligibility for a recrawl.
    cells: Vec<(u16,u16)>,
    pages: usize,
}

#[derive(Default)]
pub(crate) struct Sample(Vec<u32>);

impl Sample {
    pub(crate) fn new(text:&str) -> Self {
        let bytes=text.as_bytes();
        if bytes.len()<256 { return Self::default(); }
        let n=LANDMARKS.min(bytes.len()/64);
        let mut values=Vec::with_capacity(n);
        for i in 0..n {
            let start=(bytes.len()-64)*i/(n-1);
            let window=&bytes[start..start+64];
            // A local minimum gives the same anchor after small shifts.
            let at=(0..32).min_by_key(|&j|{
                let v=u32::from_le_bytes(window[j..j+4].try_into().unwrap());
                v.wrapping_mul(0x9e37_79b9)
            }).unwrap();
            let hash=window[at..at+32].iter().fold(0x811c_9dc5u32,|h,b|
                (h ^ u32::from(*b)).wrapping_mul(16_777_619));
            values.push(hash);
        }
        values.sort_unstable();
        values.dedup();
        Self(values)
    }
}

impl Model {
    pub(crate) fn value(&self, sample:&Sample)->f64 {
        if self.pages<16 || sample.0.is_empty() { return 1.0; }
        let repeated=sample.0.iter().map(|&key| {
            let (tag,count)=self.cells[key as usize % CELLS];
            if tag==(key>>16) as u16 { f64::from(count)/(f64::from(count)+4.0) }
            else {0.0}
        }).sum::<f64>();
        1.0-0.20*repeated/sample.0.len() as f64
    }

    pub(crate) fn learn(&mut self,sample:Sample) {
        if sample.0.is_empty() {return;}
        if self.cells.is_empty() {self.cells.resize(CELLS,(0,0));}
        self.pages+=1;
        if self.pages%2048==0 {
            for cell in &mut self.cells {cell.1/=2;}
        }
        for key in sample.0 {
            let cell=&mut self.cells[key as usize % CELLS];
            let tag=(key>>16) as u16;
            if cell.0!=tag { *cell=(tag,1); }
            else { cell.1=cell.1.saturating_add(1); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_model_discounts_repeated_wording_only_after_warmup() {
        let mut model=Model::default();
        let a="Coastal science research expedition. ".repeat(120);
        let b="Cellular respiration and energy storage. ".repeat(100);
        assert_eq!(model.value(&Sample::new(&a)),1.0);
        for _ in 0..128 {model.learn(Sample::new(&a));}
        let score=model.value(&Sample::new(&a));
        assert!((0.8..0.85).contains(&score));
        assert!(model.value(&Sample::new(&b))>score);
        assert_eq!(model.value(&Sample::new("short record")),1.0);
        assert_eq!(model.cells.len(),CELLS);
    }
}
