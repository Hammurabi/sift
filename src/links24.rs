//! Directed word pairs use the page's own ordered vocabulary. With m words,
//! rank (a,b) as a*m+b. A sorted k-subset of [0,m²) needs no endpoint
//! dictionary, offsets or per-page byte alignment. The Atlas frame hashes
//! the link stream along with the data used to derive each vocabulary.
use super::*;

type Edge = (u16, u16, u32);
const LIMIT: usize = MAX_RAW / std::mem::size_of::<Edge>();
const ANS_COUNTS: usize = 1;
const ANS_WEIGHTS: usize = 2;
const ONCE: usize = 4; // all scores are 5, one body hit

fn check_widths(widths: &[usize]) -> Result<()> {
    ensure!(widths.len() <= MAX_DOCS && widths.iter().all(|&m| m <= u16::MAX as usize),
        "invalid link vocabulary dimensions");
    Ok(())
}

// The centered truncated-binary code assigns its shorter words to the
// middle of the admissible interval. The largest square is 65,535², so
// widen to u64 before constructing the next power of two or adding a bias.
fn shape(range: u64) -> (u32, u64, u64) {
    let k = range.ilog2();
    let short = (2u64 << k) - range;
    (k, short, (range-short)/2)
}

#[derive(Default)]
struct Writer {
    data: Vec<u8>,
    buf: u64,
    used: u32,
}

impl Writer {
    fn emit(&mut self, value: u64, n: u32) {
        self.buf = (self.buf << n) | value;
        self.used += n;
        while self.used >= 8 {
            self.used -= 8;
            self.data.push((self.buf >> self.used) as u8);
        }
    }

    fn set(&mut self, row: &[Edge], m: u64, lo: u64, hi: u64) {
        // A full interval is forced. Recursion depth is logarithmic in k.
        if row.is_empty() || hi-lo == row.len() as u64 { return; }
        let i = row.len()/2;
        let (a,b,_) = row[i];
        let rank = u64::from(a)*m + u64::from(b);
        let range = hi-lo-row.len() as u64+1;
        let (n,short,bias) = shape(range);
        let x = rank-lo-i as u64;
        let v = if x < bias { x+range-bias } else { x-bias };
        if v < short { self.emit(v,n); } else { self.emit(v+short,n+1); }
        self.set(&row[..i],m,lo,rank);
        self.set(&row[i+1..],m,rank+1,hi);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.used != 0 { self.emit(0,8-self.used); }
        self.data
    }
}

struct Reader<'a> {
    src: Input<'a>,
    buf: u64,
    used: u32,
}

impl Reader<'_> {
    fn take(&mut self, n: u32) -> Result<u64> {
        while self.used < n {
            self.buf = (self.buf << 8) | u64::from(self.src.byte()?);
            self.used += 8;
        }
        self.used -= n;
        Ok((self.buf >> self.used) & ((1u64 << n)-1))
    }

    fn set(&mut self, row: &mut [Edge], m: u32, lo: u64, hi: u64) -> Result<()> {
        if row.is_empty() { return Ok(()); }
        ensure!(hi >= lo && hi-lo >= row.len() as u64 && m != 0, "invalid link interval");
        // Prior checks guarantee hi <= m² and m <= 65535.
        let assign = |e: &mut Edge, rank: u32| {
            e.0 = (rank/m) as u16;
            e.1 = (rank%m) as u16;
        };
        if hi-lo == row.len() as u64 {
            for (j,e) in row.iter_mut().enumerate() { assign(e,lo as u32+j as u32); }
            return Ok(());
        }
        let i = row.len()/2;
        let range = hi-lo-row.len() as u64+1;
        let (n,short,bias) = shape(range);
        let v = self.take(n)?;
        let v = if v < short { v } else { 2*v+self.take(1)?-short };
        let x = v+bias;
        let rank = lo+i as u64 + if x >= range { x-range } else { x };
        assign(&mut row[i],rank as u32);
        self.set(&mut row[..i],m,lo,rank)?;
        self.set(&mut row[i+1..],m,rank+1,hi)
    }

    fn done(self) -> Result<()> {
        ensure!(self.buf & ((1u64 << self.used)-1) == 0, "invalid link padding");
        self.src.done()
    }
}

// Compress the integer streams separately. Tiny updates avoid histogram
// overhead, and the usual unit body score needs no stream at all.
fn lane(raw: Vec<u8>, flags: &mut usize, bit: usize) -> Vec<u8> {
    if raw.len() >= 16 {
        let mut encoded = Vec::new();
        residual20::encode_weights(&raw,&mut encoded);
        if encoded.len() < raw.len() {
            *flags |= bit;
            return encoded;
        }
    }
    raw
}

enum Numbers<'a> {
    Raw(Input<'a>),
    Entropy(Box<residual20::Weights<'a>>),
}

impl<'a> Numbers<'a> {
    fn open(src: &mut Input<'a>, entropy: bool) -> Result<Self> {
        if entropy {
            Ok(Self::Entropy(Box::new(residual20::Weights::open(src)?)))
        } else {
            Ok(Self::Raw(Input(src.blob(MAX_RAW)?)))
        }
    }

    fn next(&mut self) -> Result<u32> {
        match self {
            Self::Raw(r) => Ok(r.num(u32::MAX as usize)? as u32),
            Self::Entropy(r) => r.value(),
        }
    }

    fn done(self) -> Result<()> {
        match self {
            Self::Raw(r) => r.done(),
            Self::Entropy(r) => (*r).done(),
        }
    }
}

pub(super) fn pack(rows: &[Vec<Edge>], widths: &[usize]) -> Result<Vec<u8>> {
    check_widths(widths)?;
    ensure!(rows.len() == widths.len(), "wrong link row count");
    let mut total = 0usize;
    let mut once = true;
    let mut counts = Vec::with_capacity(rows.len());
    let mut weights = Vec::new();
    let mut bits = Writer::default();
    for (row,&m) in rows.iter().zip(widths) {
        ensure!(row.len() <= (LIMIT-total).min(m*m), "too many links");
        if m == 0 { continue; }
        put(&mut counts,row.len());
        let mut last = None;
        for &(a,b,w) in row {
            ensure!((a as usize) < m && (b as usize) < m && w != 0 &&
                last.is_none_or(|p| p < (a,b)), "invalid link");
            last = Some((a,b));
            if once && w != 5 {
                // All earlier scores were one-byte varints with value 5.
                weights.resize(total,5);
                once = false;
            }
            if !once { put(&mut weights,w as usize); }
            total += 1;
        }
        bits.set(row,m as u64,0,(m*m) as u64);
    }
    if total == 0 { return Ok(vec![0]); }
    let mut flags = if once { ONCE } else { 0 };
    let counts = lane(counts,&mut flags,ANS_COUNTS);
    let weights = lane(weights,&mut flags,ANS_WEIGHTS);
    let mut out = Vec::new();
    put(&mut out,(total << 3) | flags);
    blob(&mut out,&counts);
    if !once { blob(&mut out,&weights); }
    out.extend(bits.finish());
    ensure!(out.len() <= MAX_RAW, "split large link frame");
    Ok(out)
}

pub(super) fn unpack(bytes: &[u8], widths: &[usize]) -> Result<Vec<Vec<Edge>>> {
    check_widths(widths)?;
    ensure!(bytes.len() <= MAX_RAW,"oversized link frame");
    let mut src = Input(bytes);
    let header = src.num((LIMIT << 3) | 7)?;
    if header == 0 {
        src.done()?;
        return Ok(vec![Vec::new();widths.len()]);
    }
    let once = header & ONCE != 0;
    let mut remaining = header >> 3;
    ensure!(remaining > 0 && !(once && header & ANS_WEIGHTS != 0), "invalid link flags");
    let mut counts = Numbers::open(&mut src,header & ANS_COUNTS != 0)?;
    let mut weights = if once { None }
        else { Some(Numbers::open(&mut src,header & ANS_WEIGHTS != 0)?) };
    let mut bits = Reader { src, buf:0, used:0 };
    let mut rows = Vec::with_capacity(widths.len());
    for &m in widths {
        let count = if m == 0 { 0 } else { counts.next()? as usize };
        ensure!(count <= remaining.min(m*m), "invalid link count");
        remaining -= count;
        let mut row = vec![(0,0,5);count];
        bits.set(&mut row,m as u32,0,(m*m) as u64)?;
        if let Some(w) = &mut weights {
            for edge in &mut row {
                edge.2 = w.next()?;
                ensure!(edge.2 > 0,"empty link weight");
            }
        }
        rows.push(row);
    }
    ensure!(remaining == 0,"link extent mismatch");
    counts.done()?;
    if let Some(w) = weights { w.done()?; }
    bits.done()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(rows: &[Vec<Edge>], widths: &[usize]) -> Result<Vec<u8>> {
        let wire = pack(rows,widths)?;
        assert_eq!(unpack(&wire,widths)?.as_slice(),rows);
        let mut bad = wire.clone();
        bad.push(0);
        assert!(unpack(&bad,widths).is_err());
        Ok(wire)
    }

    #[test]
    fn small_squares_omit_forced_coordinates() -> Result<()> {
        assert_eq!(roundtrip(&[],&[])?,[0]);
        assert_eq!(roundtrip(&vec![vec![];4352],&vec![64;4352])?,[0]);
        // Every possible subset of a 3x3 square, including self links.
        for mask in 0..512 {
            let row = (0u16..9).filter(|i| mask & (1 << *i) != 0)
                .map(|i| (i/3,i%3,5)).collect();
            roundtrip(&[vec![],row,vec![(0,0,5)]],&[0,3,1])?;
        }
        let dense = (0u16..4096).map(|i| (i/64,i%64,5)).collect();
        assert!(roundtrip(&[dense],&[64])?.len() <= 8);
        Ok(())
    }

    #[test]
    fn maximum_coordinates_and_full_score_range() -> Result<()> {
        let rows = [
            vec![(0,0,5),(0,65534,5),(32767,32767,5),(65534,0,5),(65534,65534,5)],
            vec![],vec![(0,0,u32::MAX)],vec![(0,0,1),(0,1,25),(1,0,2)],
        ];
        let widths = [65535,0,1,2];
        let wire = roundtrip(&rows,&widths)?;
        for end in 0..wire.len() { assert!(unpack(&wire[..end],&widths).is_err()); }
        Ok(())
    }

    #[test]
    fn entropy_lanes_and_interleaved_empty_rows() -> Result<()> {
        let mut rows = Vec::new();
        let mut widths = Vec::new();
        let mut seed = 63u32;
        for i in 0..512 {
            let m = if i%7 == 0 { 0 } else { 41 };
            let mut row = vec![];
            if i%5 != 0 {
                for k in 0..m*m {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    if seed & 31 != 0 { continue; }
                    let w = match seed >> 27 { 0=>u32::MAX, 1=>255, 2=>25, 3=>10, _=>5 };
                    row.push(((k/m) as u16,(k%m) as u16,w));
                }
            }
            rows.push(row);
            widths.push(m);
        }
        let wire = roundtrip(&rows,&widths)?;
        assert_eq!(wire[0] as usize & 7,ANS_COUNTS | ANS_WEIGHTS);
        assert!(wire.len()*8 < rows.iter().map(Vec::len).sum::<usize>()*10);
        Ok(())
    }

    #[test]
    fn malformed_streams_and_invalid_writer_inputs() -> Result<()> {
        assert!(pack(&[vec![]],&[]).is_err());
        assert!(pack(&[vec![]],&[65536]).is_err());
        assert!(pack(&[vec![(0,0,5)]],&[0]).is_err());
        for row in [
            vec![(0,2,5)],vec![(2,0,5)],vec![(0,0,0)],
            vec![(0,1,5),(0,1,10)],vec![(1,0,5),(0,1,5)],
        ] { assert!(pack(&[row],&[2]).is_err()); }
        assert!(unpack(&[1],&[1]).is_err()); // flags without edges
        assert!(unpack(&[14,1,1],&[1]).is_err()); // contradictory score flags
        assert!(unpack(&[12,1,2],&[1]).is_err()); // excess count
        assert!(unpack(&[8,1,1,1,0],&[1]).is_err()); // zero weight
        assert!(unpack(&[12,1,1,1],&[2]).is_err()); // nonzero padding
        assert!(unpack(&[0,0],&[0]).is_err()); // trailing bytes
        assert!(unpack(&[0],&[65536]).is_err());
        assert!(unpack(&[0],&vec![0; MAX_DOCS+1]).is_err());
        Ok(())
    }
}
