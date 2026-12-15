//! Adaptive lossless offsets for split lists. Scoring never enters this file.
//! The decoder bounds scratch independently of document and frequency limits.
use super::{bits, finished, put, read, Code, Posting, Reader, Writer, OFFSET, SHIFT};
use anyhow::{ensure, Context, Result};

const PART: usize = 128;
const MAX: usize = 1 << 18; // 1 MiB of additional decoded offsets per open list
const LOCAL: u8 = 0;
const ENTROPY: u8 = 1;
const PRECISION: u32 = 12;
const SCALE: u32 = 1 << PRECISION;
const BASE: u32 = 1 << 23;

// Truncated binary for an inclusive [0, max] range. The short codewords
// precede all long ones. Reader and writer both use LSB-first bit fields.
#[inline]
fn bound(w: &mut Writer, x: u32, max: u32) {
    debug_assert!(x <= max && max <= OFFSET);
    let k = (max + 1).ilog2();
    let short = (2 << k) - max - 1;
    if x < short {
        w.put(x, k);
    } else {
        let v = x + short;
        w.put(v >> 1, k);
        w.put(v & 1, 1);
    }
}

#[inline]
fn unbound(r: &mut Reader<'_>, max: u32) -> Result<u32> {
    let k = (max + 1).ilog2();
    let short = (2 << k) - max - 1;
    let x = r.take(k)?;
    Ok(if x < short { x } else { 2*x + r.take(1)? - short })
}

// A list of nonnegative gaps is a weak composition of its sum. Bisect
// its prefix sums at the midpoint, then condition each half on its own
// sum. A zero sum determines a whole subtree without any per-entry bits.
fn bisect(w: &mut Writer, sums: &[u32]) {
    let total = sums[sums.len()-1] - sums[0];
    if sums.len() <= 2 || total == 0 { return; }
    let mid = (sums.len()-1) / 2;
    bound(w, sums[mid]-sums[0], total);
    bisect(w, &sums[..=mid]);
    bisect(w, &sums[mid..]);
}

fn reconstruct(r: &mut Reader<'_>, dst: &mut [u32], total: u32) -> Result<()> {
    if total == 0 {
        dst.fill(0);
    } else if dst.len() == 1 {
        dst[0] = total;
    } else {
        let left = unbound(r, total)?;
        let (a,b) = dst.split_at_mut(dst.len()/2);
        reconstruct(r, a, left)?;
        reconstruct(r, b, total-left)?;
    }
    Ok(())
}

fn cost(w: &Writer) -> usize { 8*w.bytes.len() + w.bits as usize }

fn local(gaps: &[u32], limit: usize) -> Option<Vec<u8>> {
    let mut frame = vec![LOCAL];
    put(&mut frame, gaps.len() as u32);
    let mut w = Writer::default();
    let mut sums = [0u32; PART+1];
    for block in gaps.chunks(PART) {
        let mut min = OFFSET;
        let mut max = 0;
        let mut sum = 0u64;
        for (i,&x) in block.iter().enumerate() {
            min = min.min(x);
            max = max.max(x);
            sum += u64::from(x);
            sums[i+1] = sum as u32;
        }
        // The prefix sums are usable only when the total fits in 30 bits.
        // Choose fixed, shifted range, Rice or interpolation independently.
        let width = 32 - max.leading_zeros();
        let mut best = 5 + block.len() * width as usize;
        let mut mode = 0;
        let span = max-min;
        let k = (span+1).ilog2();
        let short = (2 << k) - span - 1;
        let range = 2 + 2*((min+1).ilog2() + (span+1).ilog2()) as usize
            + block.len() * k as usize + block.iter().filter(|&&x| x-min >= short).count();
        if range < best {
            mode = 1;
            best = range;
        }
        let rice = ((sum / block.len() as u64) as u32 | 1).ilog2();
        if (max >> rice) <= 30 {
            let length = 5 + block.len() * (rice as usize + 1)
                + block.iter().map(|&x| (x >> rice) as usize).sum::<usize>();
            if length < best {
                mode = 2;
                best = length;
            }
        }
        // Sparse zeros and bursts are promising. A uniformly occupied
        // block is generally cheaper in direct bounded form.
        if sum <= u64::from(OFFSET) && sum != 0 &&
            sum*3 < u64::from(max)*block.len() as u64 {
            let start = (w.bytes.len(), w.word, w.bits, cost(&w));
            w.put(3, 2);
            w.gamma(sum as u32 + 1);
            bisect(&mut w, &sums[..=block.len()]);
            if cost(&w) < start.3 + 2 + best {
                if cost(&w) >= limit * 8 { return None; }
                continue;
            }
            w.bytes.truncate(start.0);
            w.word = start.1;
            w.bits = start.2;
        }
        w.put(mode, 2);
        match mode {
            0 => {
                w.put(width, 5);
                for &x in block { w.put(x, width); }
            }
            1 => {
                w.gamma(min+1);
                w.gamma(span+1);
                for &x in block { bound(&mut w, x-min, span); }
            }
            _ => {
                w.put(rice, 5);
                for &x in block { Code::Rice(rice).put(&mut w, x); }
            }
        }
        if cost(&w) >= limit * 8 { return None; }
    }
    frame.extend_from_slice(&w.finish());
    (frame.len() < limit).then_some(frame)
}

fn unpack_local(data: &[u8], count: usize) -> Result<Vec<u32>> {
    let mut r = bits(data);
    let mut out = vec![0; count];
    for block in out.chunks_mut(PART) {
        match r.take(2)? {
            0 => {
                let width = r.take(5)?;
                ensure!(width <= SHIFT, "invalid fixed offset width");
                for x in block { *x = r.take(width)?; }
            }
            1 => {
                let min = r.gamma()? - 1;
                let span = r.gamma()? - 1;
                ensure!(min <= OFFSET && span <= OFFSET-min, "invalid offset range");
                for x in block { *x = min + unbound(&mut r, span)?; }
            }
            2 => {
                let k = r.take(5)?;
                ensure!(k < SHIFT, "invalid local Rice width");
                for x in block { *x = Code::Rice(k).get(&mut r)?; }
            }
            _ => {
                let sum = r.gamma()? - 1;
                ensure!(sum <= OFFSET, "invalid offset sum");
                reconstruct(&mut r, block, sum)?;
            }
        }
    }
    finished(&r)?;
    Ok(out)
}

// Encode the exponent of (gap+1) by rANS, and the remaining exact bits
// as uniform events on the same state. No side bit stream or float state.
// Each uniform event is at most 16 bits so the normalization bound is exact.
#[inline]
fn literal(dst: &mut Vec<u8>, mut x: u32, n: u32, v: u32) -> u32 {
    while x >= (BASE >> n) << 8 {
        dst.push(x as u8);
        x >>= 8;
    }
    (x << n) | (v & ((1 << n)-1))
}

fn entropy(gaps: &[u32], limit: usize) -> Option<Vec<u8>> {
    let mut counts = [0u32;31];
    for &gap in gaps { counts[(gap+1).ilog2() as usize] += 1; }
    let used = counts.iter().filter(|&&x| x>0).count() as u32;
    let mut table = [(0u32, 0u32);31];
    let mut occupied = 0u32;
    let mut cumulative = 0u64;
    let mut start = 0;
    let mut bits = 8.0 * (9 + 2*used) as f64;
    for (i,&count) in counts.iter().enumerate() {
        if count==0 {continue;}
        occupied |= 1 << i;
        let scale = u64::from(SCALE-used);
        let prev = cumulative * scale / gaps.len() as u64;
        cumulative += u64::from(count);
        let f = 1 + (cumulative * scale / gaps.len() as u64 - prev) as u32;
        bits += f64::from(count) * (i as f64 + PRECISION as f64 - (f as f64).log2());
        table[i]=(start,f);
        start += f;
    }
    if bits >= (8*limit) as f64 { return None; }
    let mut dst = vec![ENTROPY];
    put(&mut dst,gaps.len() as u32);
    dst.extend_from_slice(&occupied.to_le_bytes());
    for (_,f) in table {
        if f>0 { dst.extend_from_slice(&(f as u16).to_le_bytes()); }
    }
    emit_entropy(&mut dst,gaps,&table);
    (dst.len() < limit).then_some(dst)
}

fn emit_entropy(dst: &mut Vec<u8>, gaps: &[u32], table: &[(u32,u32);31]) {
    let mut state = BASE;
    for &gap in gaps.iter().rev() {
        let v = gap + 1;
        let n = v.ilog2();
        if n>16 { state = literal(dst,state,n-16,v >> 16); }
        state = literal(dst,state,n.min(16),v);
        let (start,freq) = table[n as usize];
        while state >= ((BASE >> PRECISION) << 8) * freq {
            dst.push(state as u8);
            state >>= 8;
        }
        state = ((state / freq) << PRECISION) + state % freq + start;
    }
    dst.extend_from_slice(&state.to_le_bytes());
}

#[inline]
fn normalized(mut x: u32, data: &mut &[u8]) -> Result<u32> {
    while x < BASE {
        let (&b, prefix) = data.split_last().context("truncated position rANS digits")?;
        *data = prefix;
        x = (x << 8) | u32::from(b);
    }
    Ok(x)
}

fn unpack_entropy(mut data: &[u8], count: usize) -> Result<Vec<u32>> {
    ensure!(data.len()>=8, "truncated position rANS header");
    let occupied = u32::from_le_bytes(data[..4].try_into()?);
    data=&data[4..];
    ensure!(occupied>0 && occupied < (1<<31) &&
        data.len()>=2*occupied.count_ones() as usize + 4, "invalid position rANS mask");
    let mut table = [(0u32, 0u32);31];
    let mut symbols = [0u8; SCALE as usize];
    let mut start = 0;
    for (i,cell) in table.iter_mut().enumerate() {
        if occupied & (1 << i) == 0 {continue;}
        let f = u32::from(u16::from_le_bytes(data[..2].try_into()?));
        data=&data[2..];
        ensure!(f>0 && start+f<=SCALE, "invalid position rANS frequency");
        *cell=(start,f);
        symbols[start as usize..(start+f) as usize].fill(i as u8);
        start+=f;
    }
    ensure!(start==SCALE, "incomplete position rANS alphabet");
    let (digits,last) = data.split_at(data.len()-4);
    let mut state = u32::from_le_bytes(last.try_into()?);
    ensure!((BASE..(BASE<<8)).contains(&state),"invalid initial position rANS state");
    let mut data=digits;
    let mut out=Vec::with_capacity(count);
    for _ in 0..count {
        let slot = state & (SCALE-1);
        let n = u32::from(symbols[slot as usize]);
        let (first,freq) = table[n as usize];
        state = normalized((state >> PRECISION)*freq + (slot-first), &mut data)?;
        let width=n.min(16);
        let mut v = state & ((1 << width)-1);
        state = normalized(state >> width, &mut data)?;
        if n>16 {
            v |= (state & ((1 << (n-16))-1)) << 16;
            state = normalized(state >> (n-16), &mut data)?;
        }
        v |= 1 << n;
        ensure!(v-1<=OFFSET, "position rANS literal overflow");
        out.push(v-1);
    }
    ensure!(data.is_empty() && state==BASE, "invalid terminal position rANS state");
    Ok(out)
}

pub(super) fn encode(rows: &[Posting], ordinary: usize) -> Option<Vec<u8>> {
    if ordinary<64 { return None; }
    let count:usize=rows.iter().map(|p|p.positions.len()).sum();
    if !(64..=MAX).contains(&count) { return None; }
    let mut gaps = Vec::with_capacity(count);
    for p in rows {
        let mut next=[0;3];
        for &pos in &p.positions {
            let field=(pos >> SHIFT) as usize;
            let off=pos & OFFSET;
            gaps.push(off-next[field]);
            next[field]=off+1;
        }
    }
    // Require real savings after framing. Prefix and block headers are
    // identical for the ordinary and adaptive lanes.
    let limit=ordinary-(ordinary/64).max(2);
    let partitioned = local(&gaps,limit);
    let ceiling = partitioned.as_ref().map_or(limit,Vec::len);
    entropy(&gaps,ceiling).or(partitioned)
}

pub(super) fn decode(data: &[u8]) -> Result<std::vec::IntoIter<u32>> {
    let (&mode,mut bytes)=data.split_first().context("missing position mode")?;
    let count=read(&mut bytes)? as usize;
    ensure!((64..=MAX).contains(&count),"invalid adaptive offset count");
    let out=match mode {
        LOCAL => unpack_local(bytes,count)?,
        ENTROPY => unpack_entropy(bytes,count)?,
        _ => anyhow::bail!("invalid adaptive offset mode"),
    };
    Ok(out.into_iter())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_modes_preserve_full_width_tails() -> Result<()> {
        let mut seed = 1u32;
        let mut gaps = Vec::new();
        for i in 0..8_197 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            gaps.push(match i / PART % 7 {
                0 => u32::from(i % 53 == 0),
                1 => 786 + seed % 23,
                2 => OFFSET,
                3 => seed % 8,
                4 => 0,
                5 => (seed >> 2) >> (seed % 31),
                _ => seed.trailing_zeros(),
            });
        }
        for frame in [local(&gaps,1<<20),entropy(&gaps,1<<20)] {
            let mut data = frame.unwrap();
            assert_eq!(decode(&data)?.as_slice(), gaps.as_slice());
            assert!(decode(&data[..data.len()-1]).is_err());
            data.push(0);
            assert!(decode(&data).is_err());
        }
        for frame in [&[2,64][..], &[0,63], &[0,64,124], &[1,64,0,0,0,0,0,0,0,0]] {
            assert!(decode(frame).is_err());
        }
        Ok(())
    }

    #[test]
    fn offset_modes_keep_score_prefix_independent() -> Result<()> {
        use super::super::{encode_ordered, frequencies, split_at, CODED, FACTORED};
        let rows: Vec<_> = (0..4096u32).map(|doc| {
            let at = if doc/128%2==0 {doc%4} else {60_000+doc%13};
            Posting { doc, positions: vec![at,at+1+(doc%7),(1<<SHIFT)|(doc%8),2<<SHIFT] }
        }).collect();
        let baseline = super::super::encode(&rows)?;
        let mut packed = encode_ordered(&rows,&vec![80_000;rows.len()])?;
        assert!(packed.len() < baseline.len());
        let end = split_at(&packed)?.unwrap();
        assert_ne!(packed[3] & CODED,0);
        assert_eq!(super::super::decode(&packed,rows.len())?,rows);
        for field in [None, Some(0), Some(1), Some(2)] {
            assert_eq!(frequencies(&baseline,rows.len(),field)?,
                       frequencies(&packed[..end],rows.len(),field)?);
        }
        println!("adaptive mixed offsets {} -> {} bytes",baseline.len(),packed.len());
        assert!(super::super::decode(&packed[..end],rows.len()).is_err());
        packed[3] |= FACTORED;
        assert!(super::super::decode(&packed,rows.len()).is_err());
        Ok(())
    }
}
