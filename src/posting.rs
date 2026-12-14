//! Positional posting lists. The caller frames each term with a byte length.
//! All integers are little-endian, including bits within a byte.
//!
//! Every document and field restarts its own zero-based position gaps.
//! Dense consecutive runs can take zero bits per integer. The bit-length
//! model below is fitted independently to document, body and metadata gaps.
use anyhow::{ensure, Result};

const SHIFT: u32 = 30;
const OFFSET: u32 = (1 << SHIFT) - 1;
const MAX_DOCS: usize = 1 << 16;
const MAX_HITS: usize = 1 << 24;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Posting {
    pub doc: u32,
    // Top two bits denote body (0), title (1), or URL (2).
    pub positions: Vec<u32>,
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    word: u64,
    bits: u32,
}

impl Writer {
    #[inline]
    fn put(&mut self, value: u32, width: u32) {
        debug_assert!(width <= 31 && value < 1 << width);
        self.word |= u64::from(value) << self.bits;
        self.bits += width;
        if self.bits >= 32 {
            self.bytes.extend_from_slice(&(self.word as u32).to_le_bytes());
            self.word >>= 32;
            self.bits -= 32;
        }
    }

    // Elias gamma with the suffix in little-endian order.
    #[inline]
    fn gamma(&mut self, value: u32) {
        let top = value.ilog2();
        self.put(1 << top, top + 1);
        self.put(value ^ (1 << top), top);
    }

    fn finish(mut self) -> Vec<u8> {
        self.bytes.extend_from_slice(&self.word.to_le_bytes()[..self.bits.div_ceil(8) as usize]);
        self.bytes
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    word: u64,
    bits: u32,
}

impl Reader<'_> {
    #[inline]
    fn refill(&mut self) {
        debug_assert!(self.bits < 32);
        if let Some((chunk, rest)) = self.bytes.split_first_chunk::<4>() {
            self.word |= u64::from(u32::from_le_bytes(*chunk)) << self.bits;
            self.bits += 32;
            self.bytes = rest;
        } else {
            for &b in self.bytes {
                self.word |= u64::from(b) << self.bits;
                self.bits += 8;
            }
            self.bytes = &[];
        }
    }

    #[inline]
    fn take(&mut self, width: u32) -> Result<u32> {
        debug_assert!(width <= 31);
        if self.bits < width {
            self.refill();
            ensure!(self.bits >= width, "truncated posting data");
        }
        let value = self.word as u32 & ((1 << width) - 1);
        self.word >>= width;
        self.bits -= width;
        Ok(value)
    }

    // A common case on exact-term queries is a single fixed-width offset.
    // Larger runs may span many words. Seek straight to their last byte.
    #[inline]
    fn skip(&mut self, width: u32) -> Result<()> {
        if width <= self.bits {
            self.word >>= width;
            self.bits -= width;
        } else if width < 32 {
            self.take(width)?;
        } else {
            let excess = width - self.bits;
            let bytes = (excess / 8) as usize;
            ensure!(bytes <= self.bytes.len(), "truncated posting run");
            self.bytes = &self.bytes[bytes..];
            self.word = 0;
            self.bits = 0;
            self.take(excess % 8)?;
        }
        Ok(())
    }

    #[inline]
    fn unary(&mut self) -> Result<u32> {
        if self.bits < 32 { self.refill(); }
        let zeros = self.word.trailing_zeros();
        ensure!(zeros <= 30 && zeros < self.bits, "invalid posting prefix");
        self.word >>= zeros + 1;
        self.bits -= zeros + 1;
        Ok(zeros)
    }

    #[inline]
    fn gamma(&mut self) -> Result<u32> {
        let top = self.unary()?;
        Ok((1 << top) | self.take(top)?)
    }
}

#[derive(Default)]
struct Histogram {
    counts: [u32; 31],
    max: u32,
}

#[derive(Clone, Copy)]
enum Code {
    Fixed(u32),
    Split(u32),
}

impl Histogram {
    #[inline]
    fn push(&mut self, value: u32) {
        let bits = 32 - value.leading_zeros();
        self.max = self.max.max(bits);
        self.counts[bits as usize] += 1;
    }

    // Let l be the bit length of a value. A split code starts with a
    // unary length excess over k. If l <= k we spend k+1 bits. Otherwise
    // the leading one is implicit, so we spend 2*l-k bits. Raising k by
    // one costs +1 for l <= k, 0 for l == k+1, and -1 for larger values.
    // A single histogram sweep therefore minimizes the *actual* bit count.
    fn choose(&self) -> Code {
        if self.max < 2 { return Code::Fixed(self.max); }
        let counts = &self.counts[..=self.max as usize];
        let mut count = 0i64;
        let mut cost = 0i64;
        for (l, &n) in counts.iter().enumerate() {
            count += i64::from(n);
            cost += i64::from(n) * (2 * l as i64).max(1);
        }
        let mut best = Code::Fixed(self.max);
        let mut least = count * i64::from(self.max);
        let mut lower = 0;
        for (k, pair) in counts.windows(2).enumerate() {
            if cost < least {
                least = cost;
                best = Code::Split(k as u32);
            }
            lower += i64::from(pair[0]);
            cost += lower - (count - lower - i64::from(pair[1]));
        }
        best
    }
}

impl Code {
    // Document widths occupy five bits (0..16 fixed, 17..31 split).
    // Position widths occupy six. A split at max-1 cannot beat fixed.
    fn write(self, w: &mut Writer, max: u32, width: u32) {
        match self {
            Self::Fixed(n) => w.put(n, width),
            Self::Split(k) => w.put(max + 1 + k, width),
        }
    }

    fn read(r: &mut Reader<'_>, max: u32, width: u32) -> Result<Self> {
        let n = r.take(width)?;
        ensure!(n < 2 * max, "invalid posting code");
        Ok(if n <= max { Self::Fixed(n) } else { Self::Split(n - max - 1) })
    }

    #[inline]
    fn put(self, w: &mut Writer, value: u32) {
        match self {
            Self::Fixed(width) => w.put(value, width),
            Self::Split(k) => {
                let excess = (32 - value.leading_zeros()).saturating_sub(k);
                w.put(1 << excess, excess + 1);
                if excess == 0 {
                    w.put(value, k);
                } else {
                    let top = k + excess - 1;
                    w.put(value ^ (1 << top), top);
                }
            }
        }
    }

    #[inline]
    fn get(self, r: &mut Reader<'_>) -> Result<u32> {
        match self {
            Self::Fixed(width) => r.take(width),
            Self::Split(k) => {
                let excess = r.unary()?;
                if excess == 0 { return r.take(k); }
                let top = k + excess - 1;
                ensure!(top < SHIFT, "invalid posting gap");
                Ok((1 << top) | r.take(top)?)
            }
        }
    }
}

pub(crate) fn encode(posts: &[Posting]) -> Result<Vec<u8>> {
    ensure!(!posts.is_empty() && posts.len() <= MAX_DOCS, "invalid posting count");
    // Singleton body: 0, 16 doc bits, then the offset. Other fields:
    // 10, one field bit, 16 doc bits, then the offset. Usually three bytes.
    if let [post] = posts {
        if let [pos] = post.positions.as_slice() {
            let field = pos >> SHIFT;
            ensure!(post.doc < MAX_DOCS as u32 && field < 3, "invalid singleton");
            let pair = u64::from(post.doc) | (u64::from(pos & OFFSET) << 16);
            let raw = if field == 0 { pair << 1 } else {
                (pair << 3) | u64::from((field - 1) << 2) | 1
            };
            let len = (64 - raw.leading_zeros()).div_ceil(8).max(1) as usize;
            return Ok(raw.to_le_bytes()[..len].to_vec());
        }
    }

    let mut ids = Histogram::default();
    let mut offsets = [Histogram::default(), Histogram::default()];
    let mut base = 0;
    let mut common = 0;
    let mut singles = true;
    let mut total = 0usize;
    for (i, p) in posts.iter().enumerate() {
        ensure!(p.doc >= base && p.doc < MAX_DOCS as u32, "invalid document order");
        ensure!(!p.positions.is_empty() && p.positions.len() <= MAX_HITS - total,
                "invalid position count");
        total += p.positions.len();
        ids.push(p.doc - base);
        base = p.doc + 1;
        let mut fields = 0u32;
        let mut next = [0u32; 3];
        for &pos in &p.positions {
            let f = (pos >> SHIFT) as usize;
            let off = pos & OFFSET;
            ensure!(f < 3 && fields < (2 << f) && off >= next[f], "invalid position order");
            fields |= 1 << f;
            singles &= next[f] == 0;
            offsets[usize::from(f != 0)].push(off - next[f]);
            next[f] = off + 1;
        }
        if i == 0 { common = fields; } else if common != fields { common = 0; }
    }

    // 11, three-bit common field mask (zero for mixed), all TFs one,
    // two-bit document count minus one with a gamma escape at three.
    let mut w = Writer::default();
    let n = posts.len() as u32;
    w.put(3 | (common << 2) | (u32::from(singles) << 5) | ((n - 1).min(3) << 6), 8);
    if n >= 4 { w.gamma(n - 3); }
    let ids = ids.choose();
    ids.write(&mut w, 16, 5);
    let codes = [offsets[0].choose(), offsets[1].choose()];
    if common == 0 || common & 1 != 0 { codes[0].write(&mut w, 30, 6); }
    if common != 1 { codes[1].write(&mut w, 30, 6); }
    base = 0;
    for p in posts {
        ids.put(&mut w, p.doc - base);
        base = p.doc + 1;
        let mut counts = [0u32; 3];
        if !singles || common == 0 {
            for &pos in &p.positions { counts[(pos >> SHIFT) as usize] += 1; }
        }
        if common == 0 {
            let fields = u32::from(counts[0] > 0) | (u32::from(counts[1] > 0) << 1)
                | (u32::from(counts[2] > 0) << 2);
            if fields == 1 { w.put(0, 1); } else { w.put(1 | (fields << 1), 4); }
        }
        let mut next = [0u32; 3];
        for &pos in &p.positions {
            let f = (pos >> SHIFT) as usize;
            if !singles && next[f] == 0 { w.gamma(counts[f]); }
            let off = pos & OFFSET;
            codes[usize::from(f != 0)].put(&mut w, off - next[f]);
            next[f] = off + 1;
        }
    }
    Ok(w.finish())
}

const WEIGHT: [u32; 3] = [5, 25, 2];

pub(crate) fn decode(bytes: &[u8], docs: usize) -> Result<Vec<Posting>> {
    unpack::<true, _>(bytes, docs, WEIGHT, |doc, positions, _| Posting { doc, positions })
}

/// Exact term queries only need the weighted frequencies in fifths. Skip
/// the per-document position allocation and any provably safe fixed runs.
pub(crate) fn frequencies(bytes: &[u8], docs: usize, field: Option<u32>) -> Result<Vec<(u32, u32)>> {
    let mut weights = WEIGHT;
    if let Some(f) = field {
        ensure!(f < 3, "invalid query field");
        weights = [0; 3];
        weights[f as usize] = WEIGHT[f as usize];
    }
    unpack::<false, _>(bytes, docs, weights, |doc, _, tf| (doc, tf))
}

// The const parameter specializes the same checked parser at compile time.
// With POSITIONS=false the empty scratch vector never needs heap storage.
fn unpack<const POSITIONS: bool, T>(
    bytes: &[u8], docs: usize, weights: [u32; 3],
    emit: impl Fn(u32, Vec<u32>, u32) -> T,
) -> Result<Vec<T>> {
    ensure!(docs > 0 && docs <= MAX_DOCS && !bytes.is_empty(), "invalid posting bounds");
    let header = bytes[0];
    if header & 3 != 3 {
        ensure!(bytes.len() <= 7 && (bytes.len() == 1 || bytes.last() != Some(&0)),
                "invalid singleton size");
        let mut raw = [0; 8];
        raw[..bytes.len()].copy_from_slice(bytes);
        let raw = u64::from_le_bytes(raw);
        let (pair, field) = if header & 1 == 0 { (raw >> 1, 0) } else {
            (raw >> 3, 1 + u32::from(header >> 2 & 1))
        };
        let doc = pair as u16 as u32;
        ensure!((doc as usize) < docs && pair >> 16 <= u64::from(OFFSET), "invalid singleton");
        let tf = weights[field as usize];
        if tf == 0 { return Ok(Vec::new()); }
        let mut positions = Vec::new();
        if POSITIONS { positions.push((field << SHIFT) | (pair >> 16) as u32); }
        return Ok(vec![emit(doc, positions, tf)]);
    }
    let mut r = Reader { bytes: &bytes[1..], word: 0, bits: 0 };
    let common = u32::from(header >> 2 & 7);
    let singles = header & 32 != 0;
    let n = if header >= 192 { 3 + r.gamma()? as usize } else { 1 + usize::from(header >> 6) };
    ensure!(n <= docs, "posting list exceeds segment");
    let ids = Code::read(&mut r, 16, 5)?;
    let mut codes = [Code::Fixed(0); 2];
    if common == 0 || common & 1 != 0 { codes[0] = Code::read(&mut r, 30, 6)?; }
    if common != 1 { codes[1] = Code::read(&mut r, 30, 6)?; }
    let mut base = 0;
    let mut left = MAX_HITS;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let doc = base + ids.get(&mut r)?;
        ensure!((doc as usize) < docs, "posting outside segment");
        base = doc + 1;
        let mut fields = if common != 0 { common } else if r.take(1)? == 0 { 1 } else {
            let mask = r.take(3)?;
            ensure!(mask >= 2, "invalid field mask");
            mask
        };
        let mut positions = Vec::new();
        let mut tf = 0;
        while fields != 0 {
            let f = fields.trailing_zeros();
            fields &= fields - 1;
            let count = if singles { 1 } else { r.gamma()? as usize };
            ensure!(count <= left, "posting frequency limit");
            left -= count;
            let code = codes[usize::from(f != 0)];
            if !matches!(code, Code::Fixed(0)) {
                ensure!(count <= r.bytes.len().saturating_mul(8).saturating_add(r.bits as usize),
                        "truncated posting positions");
            }
            if POSITIONS {
                positions.reserve_exact(count);
            } else {
                // MAX_HITS * max(WEIGHT) fits in u32. For a w-bit gap
                // the largest possible offset after m values is m*2^w-1.
                // If it fits, even invalid data cannot overflow the field.
                tf += weights[f as usize] * count as u32;
                if let Code::Fixed(w) = code {
                    if count <= (1usize << (SHIFT - w)) {
                        r.skip(w * count as u32)?;
                        continue;
                    }
                }
            }
            let mut next = 0;
            for _ in 0..count {
                let off = next + code.get(&mut r)?;
                ensure!(off <= OFFSET, "posting exceeds field");
                if POSITIONS { positions.push((f << SHIFT) | off); }
                next = off + 1;
            }
        }
        if POSITIONS || tf != 0 { out.push(emit(doc, positions, tf)); }
    }
    ensure!(r.bits < 8 && r.word == 0 && r.bytes.is_empty(), "invalid posting padding");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(doc: u32, positions: &[u32]) -> Posting {
        Posting { doc, positions: positions.to_vec() }
    }

    fn roundtrip(list: &[Posting]) -> Result<Vec<u8>> {
        let docs = list.last().unwrap().doc as usize + 1;
        let bytes = encode(list)?;
        assert_eq!(decode(&bytes, docs)?, list);
        for field in [None, Some(0), Some(1), Some(2)] {
            let expected: Vec<_> = list.iter().filter_map(|p| {
                let tf: u32 = p.positions.iter().map(|&pos| {
                    let f = pos >> SHIFT;
                    if field.is_none_or(|wanted| wanted == f) { [5u32, 25, 2][f as usize] }
                    else { 0 }
                }).sum();
                (tf > 0).then_some((p.doc, tf))
            }).collect();
            assert_eq!(frequencies(&bytes, docs, field)?, expected);
        }
        assert!(decode(&bytes, docs - 1).is_err());
        let mut extended = bytes.clone();
        extended.push(0);
        assert!(decode(&extended, docs).is_err());
        Ok(bytes)
    }

    #[test]
    fn short_forms_and_dense_runs() -> Result<()> {
        assert_eq!(roundtrip(&[post(0, &[0])])?, [0]);
        assert_eq!(roundtrip(&[post(7, &[6])])?, [14, 0, 12]);
        assert_eq!(roundtrip(&[post(65535, &[(1 << SHIFT) | 31])])?, [249, 255, 255]);
        assert_eq!(roundtrip(&[post(65535, &[(2 << SHIFT) | 31])])?, [253, 255, 255]);
        assert_eq!(roundtrip(&[post(0, &[0]), post(1, &[0])])?, [103, 0, 0]);
        let dense: Vec<_> = (0..65536).map(|d| post(d, &[0])).collect();
        assert_eq!(roundtrip(&dense)?.len(), 7);
        let run = Posting { doc: 14, positions: (0..100_000).collect() };
        assert!(roundtrip(&[run])?.len() <= 8);
        Ok(())
    }

    #[test]
    fn exact_choice_matches_enumeration() {
        for width in 0..=30 {
            let mut data = vec![0, 1, 0, 0, 2, 3, 8, 0, 7, (1 << width) - 1];
            for shift in 0..width { data.push(1 << shift); }
            let mut h = Histogram::default();
            for &x in &data { h.push(x); }
            let cost = |c: Code| {
                let mut w = Writer::default();
                for &x in &data { c.put(&mut w, x); }
                w.bytes.len() * 8 + w.bits as usize
            };
            let best = (0..h.max).map(Code::Split).chain([Code::Fixed(h.max)])
                .map(cost).min().unwrap();
            assert_eq!(cost(h.choose()), best);
        }
    }

    fn sample(mut seed: u32, n: u32, stride: u32) -> Vec<Posting> {
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut list = Vec::new();
        for i in 0..n {
            let doc = i * stride + random() % stride;
            let mut positions = vec![random() % 700];
            if random() % 5 == 0 { positions.push(700 + random() % 500); }
            if random() % 11 == 0 { positions.push((1 << SHIFT) | random() % 12); }
            if random() % 23 == 0 { positions.push((2 << SHIFT) | random() % 9); }
            list.push(Posting { doc, positions });
        }
        list
    }

    #[test]
    fn mixed_fields_sparse_skips_and_maximal_offsets() -> Result<()> {
        let title = 1 << SHIFT;
        let url = 2 << SHIFT;
        for field in [0, title, url] {
            roundtrip(&[post(65535, &[field | OFFSET])])?;
            roundtrip(&[post(0, &[field, field | 1, field | OFFSET])])?;
        }
        let edge = [post(0, &[0, OFFSET, title, title | OFFSET, url, url | OFFSET]),
                    post(1, &[title, title + 2]), post(65535, &[url + 3])];
        let bytes = roundtrip(&edge)?;
        for cut in 0..bytes.len() { assert!(decode(&bytes[..cut], MAX_DOCS).is_err()); }
        for n in 1..=128 { roundtrip(&sample(n, n, 65536 / n))?; }
        for gap in [1, 3, 31, 500] { roundtrip(&sample(27, 65536 / gap, gap))?; }
        Ok(())
    }

    #[test]
    fn invalid_rows_and_corrupted_counts_are_rejected() {
        assert!(encode(&[]).is_err());
        for p in [post(65536, &[1]), post(0, &[]), post(0, &[3 << SHIFT]),
                  post(0, &[2, 2]), post(0, &[5, 2]), post(0, &[1 << SHIFT, 0])] {
            assert!(encode(&[p]).is_err());
        }
        assert!(encode(&[post(4, &[0]), post(4, &[8])]).is_err());
        for bytes in [&[][..], &[0, 0], &[1, 0, 0, 0, 0, 0, 2], &[3], &[103, 0, 128],
                      &[255, 0, 0, 0, 0, 0], &[103, 255, 255, 255]] {
            assert!(decode(bytes, MAX_DOCS).is_err(), "{bytes:?}");
            assert!(frequencies(bytes, MAX_DOCS, None).is_err(), "{bytes:?}");
        }
        assert!(decode(&[0], MAX_DOCS + 1).is_err());
        assert!(frequencies(&[0], MAX_DOCS, Some(3)).is_err());
    }

    #[test]
    fn frequency_skip_matches_checked_positions_for_long_runs() -> Result<()> {
        let rows = [Posting { doc: 22, positions: (0..1024).map(|x| 8 * x + 7).collect() },
                    post(65, &[7, 15, 23, 31, 39, 47, 55, 63, 71, 79, 87, 95])];
        let bytes = roundtrip(&rows)?;
        assert!(frequencies(&bytes[..bytes.len() - 1], 66, None).is_err());

        let mut w = Writer::default();
        w.put(7, 8); // One document with body occurrences.
        w.put(0, 5);
        w.put(30, 6);
        w.gamma(2);
        w.put(OFFSET, 30);
        w.put(0, 30); // A second position cannot follow the maximum offset.
        let bad = w.finish();
        assert!(decode(&bad, 1).is_err());
        assert!(frequencies(&bad, 1, Some(1)).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "diagnostic release benchmark"]
    fn measure_posting_codec() -> Result<()> {
        use std::{hint::black_box, time::Instant};
        for gap in [1, 8, 128, 2048] {
            let list = sample(117, 65536 / gap, gap);
            let bytes = roundtrip(&list)?;
            let n = 1_048_576 / list.len();
            let start = Instant::now();
            for _ in 0..n { black_box(decode(&bytes, MAX_DOCS)?); }
            let rate = (n * list.len()) as f64 / start.elapsed().as_secs_f64();
            let start = Instant::now();
            for _ in 0..n { black_box(frequencies(&bytes, MAX_DOCS, None)?); }
            let tf = (n * list.len()) as f64 / start.elapsed().as_secs_f64();
            println!("POSTING stride={gap} docs={} bytes={} bits/doc={:.2} decode_docs/s={rate:.0} tf_docs/s={tf:.0}",
                     list.len(), bytes.len(), 8.0 * bytes.len() as f64 / list.len() as f64);
        }
        Ok(())
    }
}
