//! Position-only pages for very long lists. The corresponding term page
//! includes BLAKE3-128 of this entire frame, so a valid but unrelated
//! position page cannot be substituted. The index never stages this file
//! separately from its segment transaction.
use anyhow::{ensure, Context, Result};
use zstd::bulk::Compressor;

pub(super) const MAX: usize = 8 << 20;
const SCALE: usize = 4096;
const BASE: u32 = 1 << 23;
const MIN: usize = 8192;

// Static byte rANS. Keep 12-bit cumulative frequencies and give every
// observed symbol at least one slot. Cumulative rounding makes the total
// exactly SCALE, even on extremely skewed or nearly uniform streams.
fn rans(src: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut counts = [0u32; 256];
    for &byte in src { counts[byte as usize] += 1; }
    let n = counts.iter().filter(|&&v| v != 0).count();
    let prefix = 10 + 3 * n;
    if prefix >= limit || n < 2 { return None; }
    let mut table = [(0u32, 0u32); 256];
    let mut cum = 0;
    let mut start = 0;
    let mut bits = 0.0;
    for (i, &count) in counts.iter().enumerate() {
        if count == 0 { continue; }
        let prev = cum;
        cum += count as u64;
        let slots = (SCALE - n) as u64;
        let freq = 1 + ((cum * slots / src.len() as u64) -
                        (prev * slots / src.len() as u64)) as u32;
        table[i] = (start, freq);
        start += freq;
        bits += f64::from(count) * (12.0 - f64::from(freq).log2());
    }
    // This estimate only screens trials. The actual frame length decides.
    if bits >= ((limit - prefix) * 8) as f64 { return None; }
    let mut dst = Vec::with_capacity(limit);
    dst.extend_from_slice(&(src.len() as u32).to_le_bytes());
    dst.extend_from_slice(&(n as u16).to_le_bytes());
    for (sym, &(_, freq)) in table.iter().enumerate() {
        if freq != 0 {
            dst.push(sym as u8);
            dst.extend_from_slice(&(freq as u16).to_le_bytes());
        }
    }
    let mut state = BASE;
    for &sym in src.iter().rev() {
        let (start, freq) = table[sym as usize];
        while state >= ((BASE >> 12) << 8) * freq {
            dst.push(state as u8);
            state >>= 8;
        }
        state = ((state / freq) << 12) + (state % freq) + start;
    }
    dst.extend_from_slice(&state.to_le_bytes());
    (dst.len() < limit).then_some(dst)
}

fn unrans(src: &[u8]) -> Result<Vec<u8>> {
    ensure!(src.len() >= 10, "truncated offset entropy frame");
    let len = u32::from_le_bytes(src[..4].try_into()?) as usize;
    let n = usize::from(u16::from_le_bytes(src[4..6].try_into()?));
    ensure!((MIN..=MAX).contains(&len) && (2..=256).contains(&n) &&
        10 + 3*n <= src.len(), "invalid offset entropy header");
    let mut symbols = [0u8; SCALE];
    let mut table = [(0u32, 0u32); 256];
    let mut end = 0;
    for row in src[6..6+3*n].chunks_exact(3) {
        let slot = &mut table[row[0] as usize];
        let freq = usize::from(u16::from_le_bytes([row[1], row[2]]));
        ensure!(freq > 0 && slot.1 == 0 && end+freq <= SCALE, "bad offset histogram");
        *slot = (end as u32, freq as u32);
        symbols[end..end+freq].fill(row[0]);
        end += freq;
    }
    ensure!(end == SCALE, "incomplete offset histogram");
    let mut tail = src[6+3*n..src.len()-4].iter().rev();
    let mut state = u32::from_le_bytes(src[src.len()-4..].try_into()?);
    ensure!((BASE..BASE*256).contains(&state), "invalid initial entropy state");
    let mut dst = Vec::with_capacity(len);
    for _ in 0..len {
        let low = state & 4095;
        let sym = symbols[low as usize];
        dst.push(sym);
        let (start, freq) = table[sym as usize];
        state = (state >> 12) * freq + (low - start);
        while state < BASE {
            let &b = tail.next().context("truncated offset digits")?;
            state = (state << 8) | u32::from(b);
        }
    }
    ensure!(state == BASE && tail.next().is_none(), "invalid terminal offset state");
    Ok(dst)
}

pub(super) fn encode(src: &[u8], compressor: &mut Compressor<'_>) -> Result<Option<Vec<u8>>> {
    if !(MIN..=MAX).contains(&src.len()) { return Ok(None); }
    let compressed = compressor.compress(src)?;
    let (mut mode, mut bytes) = if compressed.len() < src.len() {
        (1, compressed)
    } else {
        (0, src.to_vec())
    };
    // Require extra savings for the entropy decoder's slower random reads.
    if let Some(alt) = rans(src, bytes.len() - bytes.len()/32) {
        mode = 2;
        bytes = alt;
    }
    bytes.push(mode);
    Ok(Some(bytes))
}

pub(super) fn decode(frame: &[u8], tag: &[u8]) -> Result<Vec<u8>> {
    ensure!((2..=MAX+1).contains(&frame.len()) &&
        &blake3::hash(frame).as_bytes()[..16] == tag, "position page checksum mismatch");
    let (&mode, input) = frame.split_last().unwrap();
    let result = match mode {
        0 => input.to_vec(),
        1 => {
            let len = zstd::zstd_safe::get_frame_content_size(input).ok().flatten()
                .context("missing offset size")?;
            ensure!((MIN as u64..=MAX as u64).contains(&len), "invalid offset size");
            let bytes = zstd::bulk::decompress(input, len as usize)?;
            ensure!(bytes.len() == len as usize, "invalid expanded offset size");
            bytes
        }
        2 => unrans(input)?,
        _ => anyhow::bail!("unknown offset codec"),
    };
    ensure!((MIN..=MAX).contains(&result.len()), "invalid position page");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn entropy_roundtrip_and_reject_truncation() -> Result<()> {
        let mut x = 7u32;
        let data: Vec<u8> = (0..90001).map(|_| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            if x & 3 == 0 { (x >> 24) as u8 } else { 0 }
        }).collect();
        let frame = rans(&data, data.len()).unwrap();
        assert!(frame.len() < data.len()/2);
        assert_eq!(unrans(&frame)?, data);
        for k in [0, 6, 10, 100, frame.len()/2] {
            assert!(unrans(&frame[..k]).is_err());
        }
        let mut bad = frame;
        bad[7..9].fill(255);
        assert!(unrans(&bad).is_err());
        Ok(())
    }
}
