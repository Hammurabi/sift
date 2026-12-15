//! Immutable live Atlas posting runs. A small footer gives a Bloom filter and
//! the first key and digest of each independently compressed block. Neither
//! steady-state operation nor a query requires an open handle per run.
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::cell::RefCell;
use std::fs::File;
use std::rc::Rc;
use std::time::SystemTime;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(crate) type Columns = BTreeMap<String, Vec<(u32, u32)>>;
const LEGACY: &[u8; 8] = b"SIFT-LX\x01";
const MAGIC: &[u8; 8] = b"SIFT-LX\x02";
const COMPACT: &[u8; 8] = b"SIFT-LX\x03";
const FOOTER: usize = MAGIC.len() + 4 + 32;
const MAX_DOCS: usize = 4096;
const MAX_KEY: usize = 65536;
const MAX_KEYS: usize = 2_000_000;
const MAX_ROWS: usize = 50_000_000;
const MAX_FILE: usize = 512 << 20;
const MAX_META: usize = 32 << 20;
const MAX_BLOOM: usize = 1 << 20;
const MAX_BLOCK: usize = 128 << 10;
const GROUP: usize = 12 << 10;
const COMPACT_GROUP: usize = 48 << 10;

fn put(dst: &mut Vec<u8>, mut x: usize) {
    while x >= 128 {
        dst.push((x as u8) | 128);
        x >>= 7;
    }
    dst.push(x as u8);
}

struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(n <= self.0.len(), "short Atlas block");
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn number(&mut self, max: usize) -> Result<usize> {
        let mut x = 0u64;
        for shift in (0..35).step_by(7) {
            let b = self.take(1)?[0];
            x |= u64::from(b & 127) << shift;
            if b < 128 {
                ensure!(x <= max as u64, "Atlas value exceeds limit");
                return Ok(x as usize);
            }
        }
        anyhow::bail!("invalid Atlas varint")
    }
}

// Sparse lists use gap varints. For longer lists remove the strict order
// constraint first: z[i] = doc[i] - i is nondecreasing in [0, D-n].
// Store its low k bits packed, and mark bit i + (z[i] >> k) in a second
// stream. At high density k=0 and the second stream is the membership
// bitmap itself. When n=D the entire sequence is implicit.
fn partition(docs: usize, n: usize) -> (usize, usize, usize) {
    let k = ((docs - n + 1) / n).max(1).ilog2() as usize;
    (k, (n * k).div_ceil(8), (n + ((docs - n) >> k)).div_ceil(8))
}

// The last weight tag (3) used to mean one positive varint per posting.
// Zero at its start now introduces a length-delimited transform. Compare
// complete encodings, including headers, and retain literals on ties.
fn number_len(x: usize) -> usize {
    (usize::BITS - x.leading_zeros()).max(1).div_ceil(7) as usize
}

fn consider(dst: &mut Vec<u8>, start: usize, candidate: &[u8]) {
    if 1 + number_len(candidate.len()) + candidate.len() < dst.len() - start {
        dst.truncate(start);
        dst.push(0);
        put(dst, candidate.len());
        dst.extend_from_slice(candidate);
    }
}

// Matrix unfolding of a posting axis. Fit W[r,c] = a[r]*b[c] + E[r,c]
// over the integers. Divide the first row by its content (GCD) for b,
// then use an exact pivot in the first column for a. Store E as sparse
// replacements rather than signed differences, avoiding cancellation
// and preserving u32::MAX. No floating-point factor is on the read path.
fn rank_one(dst: &mut Vec<u8>, start: usize, rows: &[(u32,u32)], width: usize,
            buf: &mut Vec<u8>) {
    let n = rows.len();
    let height = n.div_ceil(width);
    if width + height + 4 >= dst.len() - start { return; }
    let mut gcd = rows[0].1;
    for &(_, mut b) in &rows[1..width] {
        while b != 0 { (gcd, b) = (b, gcd % b); }
        if gcd == 1 { break; }
    }
    buf.clear();
    buf.push(32 + width.ilog2() as u8);
    let pivot = rows[0].1 / gcd;
    let mut largest = 0;
    for &(_, w) in &rows[..width] {
        largest = largest.max(w / gcd);
        put(buf, (w / gcd) as usize);
    }
    for chunk in rows.chunks(width) {
        let a = (chunk[0].1 / pivot).max(1);
        if a.checked_mul(largest).is_none() { return; }
        put(buf, a as usize);
    }
    // The extent of this transform also delimits the sparse tail.
    let mut next = 0;
    for (r, chunk) in rows.chunks(width).enumerate() {
        let a = (chunk[0].1 / pivot).max(1);
        for (c, &(_, w)) in chunk.iter().enumerate() {
            if w != a * (rows[c].1 / gcd) {
                let i = r * width + c;
                put(buf, i - next);
                put(buf, w as usize);
                next = i + 1;
                if buf.len() >= dst.len() - start { return; }
            }
        }
    }
    consider(dst, start, buf);
}

fn pack_weights(dst: &mut Vec<u8>, rows: &[(u32,u32)]) {
    let start = dst.len();
    for &(_, w) in rows { put(dst, w as usize); }
    let n = rows.len();
    if n < 6 { return; }
    let mut buf = Vec::new();

    // Fit a constant integer plus sparse overrides. A strict majority is
    // necessary to save bytes for one-byte weights. Boyer-Moore needs no
    // frequency table and handles even very large repeated weights.
    let (mut base, mut votes) = (0, 0usize);
    for &(_, w) in rows {
        if votes == 0 { base = w; }
        if w == base { votes += 1; } else { votes -= 1; }
    }
    if votes != 0 {
        buf.push(0);
        put(&mut buf, base as usize);
        let mut next = 0;
        for (i, &(_, w)) in rows.iter().enumerate() {
            if w != base {
                put(&mut buf, i - next);
                put(&mut buf, w as usize);
                next = i + 1;
            }
        }
        consider(dst, start, &buf);
    }
    if n < 12 || dst.len() - start <= 5 { return; }

    // Top four small weights in descending empirical frequency. Try
    // truncated unary prefix codes and fixed bit packing against the
    // *same* exception stream. Each off-dictionary weight stays literal.
    let mut freq = [0usize; 128];
    for &(_, w) in rows {
        if w < 128 { freq[w as usize] += 1; }
    }
    let mut dict = [0u8; 4];
    for w in 1..128 {
        if freq[w] <= freq[dict[3] as usize] { continue; }
        let mut j = 3;
        while j > 0 && freq[w] > freq[dict[j-1] as usize] {
            dict[j] = dict[j-1];
            j -= 1;
        }
        dict[j] = w as u8;
    }
    let k = dict.iter().take_while(|&&v| v != 0).count();
    if k > 0 {
        let mut index = [k; 128];
        let mut covered = 0;
        let mut unary_bits = 0;
        for (j, &w) in dict[..k].iter().enumerate() {
            index[w as usize] = j;
            covered += freq[w as usize];
            unary_bits += (j + 1) * freq[w as usize];
        }
        unary_bits += k * (n - covered);
        let symbols = k + usize::from(n != covered);
        let width = symbols.next_power_of_two().ilog2() as usize;
        let fixed = width * n < unary_bits;
        let bits = if fixed { width * n } else { unary_bits };
        if 1 + k + bits.div_ceil(8) + n - covered < dst.len() - start {
            buf.clear();
            buf.push((if fixed { 4 + 4 * width } else { 0 }) as u8 + k as u8);
            buf.extend_from_slice(&dict[..k]);
            let mut word = 0u16;
            let mut pending = 0;
            for &(_, w) in rows {
                let j = *index.get(w as usize).unwrap_or(&k);
                let (code, size) = if fixed { (j, width) }
                    else { ((1 << j) - 1, (j + 1).min(k)) };
                word |= (code as u16) << pending;
                pending += size;
                if pending >= 8 {
                    buf.push(word as u8);
                    word >>= 8;
                    pending -= 8;
                }
            }
            if pending > 0 { buf.push(word as u8); }
            if covered < n {
                for &(_, w) in rows {
                    if index.get(w as usize).is_none_or(|&j| j == k) { put(&mut buf, w as usize); }
                }
            }
            consider(dst, start, &buf);
        }
    }
    for width in [4, 8, 16, 32] {
        if width * 2 <= n { rank_one(dst, start, rows, width, &mut buf); }
    }
}

fn positive(input: &mut Input<'_>) -> Result<u32> {
    let value = input.number(u32::MAX as usize)?;
    ensure!(value > 0, "zero Atlas weight");
    Ok(value as u32)
}

fn unpack_weights(mut input: Input<'_>, rows: &mut [(u32,u32)]) -> Result<()> {
    let mode = input.take(1)?[0] as usize;
    match mode {
        0 => {
            let base = positive(&mut input)?;
            for row in rows.iter_mut() { row.1 = base; }
        }
        1..=4 | 9..=20 => {
            let k = (mode - 1) % 4 + 1;
            let width = (mode - 1) / 4;
            let dict = input.take(k)?;
            ensure!(dict.iter().all(|w| (1..128).contains(w)), "invalid Atlas palette");
            let mut word = 0u16;
            let mut bits = 0;
            // Decode indices before reading the trailing escaped values.
            for row in rows.iter_mut() {
                let need = if width > 0 { width - 1 } else { k };
                let idx = if width > 0 {
                    if bits < need {
                        word |= u16::from(input.take(1)?[0]) << bits;
                        bits += 8;
                    }
                    let j = (word as usize) & ((1 << need) - 1);
                    word >>= need;
                    bits -= need;
                    ensure!(j <= k, "invalid Atlas frequency index");
                    j
                } else {
                    let mut j = 0;
                    while j < k {
                        if bits == 0 { word = u16::from(input.take(1)?[0]); bits = 8; }
                        let b = word & 1;
                        word >>= 1;
                        bits -= 1;
                        if b == 0 { break; }
                        j += 1;
                    }
                    j
                };
                row.1 = u32::from(*dict.get(idx).unwrap_or(&0));
            }
            ensure!(word == 0, "invalid Atlas frequency padding");
            for row in rows.iter_mut().filter(|r| r.1 == 0) { row.1 = positive(&mut input)?; }
            ensure!(input.0.is_empty(), "trailing Atlas frequency bytes");
            return Ok(());
        }
        34..=37 => {
            let width = 1 << (mode - 32);
            ensure!(width <= rows.len(), "invalid Atlas rank extent");
            let mut basis = [0; 32];
            for v in &mut basis[..width] { *v = positive(&mut input)?; }
            for chunk in rows.chunks_mut(width) {
                let a = positive(&mut input)?;
                for (row, &b) in chunk.iter_mut().zip(&basis) {
                    row.1 = a.checked_mul(b).context("Atlas frequency overflow")?;
                }
            }
        }
        _ => anyhow::bail!("unknown Atlas weight transform"),
    }
    let mut next = 0;
    while !input.0.is_empty() {
        let i = next + input.number(rows.len())?;
        ensure!(i < rows.len(), "invalid Atlas exception ordinal");
        rows[i].1 = positive(&mut input)?;
        next = i + 1;
    }
    Ok(())
}

fn pack_rows(out: &mut Vec<u8>, docs: usize, rows: &[(u32, u32)]) -> Result<()> {
    let n = rows.len();
    ensure!(n <= docs && rows.windows(2).all(|p| p[0].0 < p[1].0)
        && rows.iter().all(|&(d, w)| (d as usize) < docs && w > 0),
        "invalid Atlas posting order, ID or weight");
    let tag = match rows.first().map(|r| r.1) {
        Some(5) if rows.iter().all(|r| r.1 == 5) => 0,
        Some(25) if rows.iter().all(|r| r.1 == 25) => 1,
        Some(2) if rows.iter().all(|r| r.1 == 2) => 2,
        _ => 3,
    };
    put(out, (n << 2) | tag);
    if n < docs && n <= 4 {
        let mut next = 0;
        for &(d, _) in rows {
            put(out, (d - next) as usize);
            next = d + 1;
        }
    } else if n < docs {
        let (k, lo, hi) = partition(docs, n);
        let start = out.len();
        out.resize(start + lo + hi, 0);
        let (low, high) = out[start..].split_at_mut(lo);
        for (i, &(doc, _)) in rows.iter().enumerate() {
            let z = doc as usize - i;
            let p = i + (z >> k);
            high[p >> 3] |= 1 << (p & 7);
            let b = i * k;
            // At least five postings in at most 4096 slots, so k <= 9.
            let bits = (z & ((1 << k) - 1)) << (b & 7);
            if k != 0 { low[b >> 3] |= bits as u8; }
            if (b & 7) + k > 8 { low[(b >> 3) + 1] |= (bits >> 8) as u8; }
        }
    }
    if tag == 3 {
        pack_weights(out, rows);
    }
    Ok(())
}

fn unpack_rows(input: &mut Input<'_>, docs: usize, keep: bool, adaptive: bool) -> Result<Vec<(u32, u32)>> {
    let code = input.number((docs << 2) | 3)?;
    let n = code >> 2;
    let weight = [5u32, 25, 2, 0][code & 3];
    let mut rows = Vec::<(u32, u32)>::with_capacity(if keep {n} else {0});
    if n == docs {
        if keep { rows.extend((0..n as u32).map(|d| (d, weight))); }
    } else if n <= 4 {
        let mut next = 0;
        for _ in 0..n {
            let d = next + input.number(docs)?;
            ensure!(d < docs, "invalid Atlas posting gap");
            if keep { rows.push((d as u32, weight)); }
            next = d + 1;
        }
    } else {
        let (k, lo, hi) = partition(docs, n);
        let low = input.take(lo)?;
        let high = input.take(hi)?;
        if keep {
            for (j, &byte) in high.iter().enumerate() {
                let mut bits = byte;
                while bits != 0 {
                    let i = rows.len();
                    ensure!(i < n, "too many Atlas ordinals");
                    let p = (j << 3) + bits.trailing_zeros() as usize;
                    let b = i * k;
                    let bottom = if k == 0 { 0 } else {
                        let word = usize::from(low[b >> 3])
                            | (usize::from(*low.get((b >> 3) + 1).unwrap_or(&0)) << 8);
                        (word >> (b & 7)) & ((1 << k) - 1)
                    };
                    let d = i + ((p - i) << k) + bottom;
                    ensure!(d < docs && rows.last().is_none_or(|r| r.0 < d as u32),
                            "invalid Atlas ordinal");
                    rows.push((d as u32, weight));
                    bits &= bits - 1;
                }
            }
            ensure!(rows.len() == n, "missing Atlas ordinals");
        }
    }
    if weight == 0 && n > 0 {
        if adaptive && input.0.first() == Some(&0) {
            input.take(1)?;
            let len = input.number(n * 5)?;
            let body = input.take(len)?;
            if keep { unpack_weights(Input(body), &mut rows)?; }
        } else {
            for i in 0..n {
                let value = positive(input)?;
                if keep { rows[i].1 = value; }
            }
        }
    }
    Ok(rows)
}

// V3 separates a front-coded dictionary from the high-entropy row payloads.
// Each list can use ordinary IDs or physical coordinates in a co-occurrence
// layout. Reordering is local to this file. Even lists using the second
// coordinate system return strictly sorted, original document ordinals.
const SINGLES: [u32; 16] = [5, 25, 2, 10, 15, 20, 30, 7, 27, 35, 12, 17, 40, 45, 50, 4];

fn layout(docs: usize, columns: &Columns) -> Result<Vec<u16>> {
    if docs < 256 || columns.len() < 256 { return Ok(Vec::new()); }
    let mut features = vec![Vec::new(); docs];
    for (id, list) in columns.values().enumerate() {
        if !(2..=64).contains(&list.len()) { continue; }
        for &(d, _) in list {
            let row = features.get_mut(d as usize).context("invalid layout ordinal")?;
            if row.len() < 128 { row.push(id as u64); }
        }
    }
    let order = crate::placement16::order(&features);
    if order.iter().copied().eq(0..docs) { return Ok(Vec::new()); }
    Ok(order.into_iter().map(|d| d as u16).collect())
}

fn compact_rows(out: &mut Vec<u8>, docs: usize, rows: &[(u32,u32)], inverse: &[u16])
    -> Result<usize> {
    let start = out.len();
    // Validate before applying any permutation. Preserve all v2 choices,
    // including the integer outer product with sparse residuals.
    pack_rows(out, docs, rows)?;
    if let &[(doc, weight)] = rows {
        if let Some(i) = SINGLES.iter().position(|&w| w == weight) {
            out.truncate(start);
            out.extend_from_slice(&((doc as u16) | (i as u16) << 12).to_le_bytes());
            return Ok(3);
        }
    }
    let mut mode = 0;
    if rows.len() >= 2 && out.len() - start > 2 {
        let mut trial = |kind, candidate: &[(u32,u32)]| -> Result<()> {
            let data = crate::codec16::encode(candidate, docs as u32)?;
            if data.len() < out.len() - start {
                out.truncate(start);
                out.extend_from_slice(&data);
                mode = kind;
            }
            Ok(())
        };
        trial(1, rows)?;
        if !inverse.is_empty() && rows.len() >= 4 {
            let mut placed = rows.iter().map(|&(d,w)| (u32::from(inverse[d as usize]), w))
                .collect::<Vec<_>>();
            placed.sort_unstable_by_key(|r| r.0);
            trial(2, &placed)?;
        }
    }
    Ok(mode)
}

fn expand_compact(data: &[u8], mode: usize, docs: usize, order: &[u16])
    -> Result<Vec<(u32,u32)>> {
    match mode {
        0 => {
            let mut src = Input(data);
            let rows = unpack_rows(&mut src, docs, true, true)?;
            ensure!(src.0.is_empty(), "trailing compact Atlas rows");
            Ok(rows)
        }
        1 => crate::codec16::decode(data, docs as u32),
        2 => {
            ensure!(order.len() == docs, "missing Atlas layout");
            let mut rows = crate::codec16::decode(data, docs as u32)?;
            for entry in &mut rows { entry.0 = u32::from(order[entry.0 as usize]); }
            rows.sort_unstable_by_key(|r| r.0);
            Ok(rows)
        }
        3 => {
            let word = u16::from_le_bytes(data.try_into()?) as usize;
            let id = word & 4095;
            ensure!(id < docs, "invalid compact Atlas ordinal");
            Ok(vec![(id as u32, SINGLES[word >> 12])])
        }
        _ => anyhow::bail!("invalid compact Atlas mode"),
    }
}

fn probes(key: &str, bytes: usize) -> impl Iterator<Item = usize> {
    let digest = blake3::hash(key.as_bytes());
    let a = u32::from_le_bytes(digest.as_bytes()[..4].try_into().unwrap());
    let b = u32::from_le_bytes(digest.as_bytes()[4..8].try_into().unwrap()) | 1;
    (0..5u32).map(move |i| a.wrapping_add(i.wrapping_mul(b)) as usize % (8 * bytes))
}

// Group filters by bitwise OR. Any finer filter can first be folded
// into a coarser one with byte index modulo the smaller power-of-two
// length, since each probe reduces the same integer at every level.
pub(crate) fn probe(filter: &[u8], key: &str) -> bool {
    filter.is_empty() || probes(key, filter.len())
        .all(|p| filter[p >> 3] & (1 << (p & 7)) != 0)
}

#[derive(Debug)]
struct Block {
    first: String,
    offset: u64,
    size: usize,
    tag: [u8; 16],
}

#[derive(Debug)]
pub(crate) struct Directory {
    path: PathBuf,
    lens: Vec<u32>,
    bloom: Vec<u8>,
    blocks: Vec<Block>,
    digest: [u8; 32],
    adaptive: bool,
    compact: bool,
    order: Vec<u16>,
    modified: Option<SystemTime>,
    size: usize,
}

// A single literal table tends to assign nearly eight bits to everything
// when the postings dominate a frame. Group like symbols across columns:
// front-code lengths, list lengths, suffixes, first bytes and last bytes.
// The last lane captures both palette weights and bit-stream padding. Only
// the interior bytes of the lists compete separately against verbatim data.
fn striped(keys: &[u8], payload: &[u8]) -> Result<Vec<u8>> {
    let mut keys = Input(keys);
    let mut payload = Input(payload);
    let mut lanes: [Vec<u8>; 5] = std::array::from_fn(|_| Vec::new());
    let mut middle = Vec::new();
    while !keys.0.is_empty() {
        let shape = keys.number((MAX_KEY<<4) | 15)?;
        put(&mut lanes[0], shape);
        let mut size = (shape & 15) + 1;
        if size == 16 {
            let extra = keys.number(MAX_KEY)?;
            put(&mut lanes[0], extra);
            size += extra;
        }
        lanes[2].extend_from_slice(keys.take(size)?);
        let descriptor = keys.number((MAX_BLOCK<<2) | 3)?;
        put(&mut lanes[1], descriptor);
        let data = payload.take(descriptor >> 2)?;
        ensure!(!data.is_empty(), "missing Atlas list");
        lanes[3].push(data[0]);
        if data.len() > 1 {
            lanes[4].push(data[data.len()-1]);
            middle.extend_from_slice(&data[1..data.len()-1]);
        }
    }
    ensure!(payload.0.is_empty(), "extra Atlas list bytes");
    let mut head = Vec::new();
    for lane in lanes {
        put(&mut head, lane.len());
        head.extend_from_slice(&lane);
    }
    if head.len() > MAX_BLOCK { return Ok(Vec::new()); }
    let head = zstd::bulk::compress(&head, 9)?;
    let compressed = zstd::bulk::compress(&middle, 9)?;
    let packed = compressed.len() < middle.len();
    // Both tags are distinct from the first byte (0x28) of standard Zstd.
    let mut out = vec![u8::from(packed)];
    put(&mut out, head.len());
    out.extend_from_slice(&head);
    out.extend_from_slice(if packed { &compressed } else { &middle });
    Ok(out)
}

fn unstripe(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut src = Input(bytes);
    let packed = src.take(1)?[0];
    ensure!(packed <= 1, "invalid Atlas lane mode");
    let len = src.number(2 * MAX_BLOCK)?;
    let head = decompress(src.take(len)?, MAX_BLOCK)?;
    let mut head = Input(&head);
    let mut lanes = [Input(&[]), Input(&[]), Input(&[]), Input(&[]), Input(&[])];
    for lane in &mut lanes {
        let len = head.number(MAX_BLOCK)?;
        *lane = Input(head.take(len)?);
    }
    ensure!(head.0.is_empty(), "extra Atlas lane data");
    let decoded;
    let mut middle = if packed == 1 {
        decoded = decompress(src.0, MAX_BLOCK)?;
        Input(&decoded)
    } else { src };
    let mut keys = Vec::new();
    let mut payload = Vec::new();
    while !lanes[0].0.is_empty() {
        let shape = lanes[0].number((MAX_KEY<<4) | 15)?;
        put(&mut keys, shape);
        let mut size = (shape & 15) + 1;
        if size == 16 {
            let extra = lanes[0].number(MAX_KEY)?;
            put(&mut keys, extra);
            size += extra;
        }
        keys.extend_from_slice(lanes[2].take(size)?);
        let descriptor = lanes[1].number((MAX_BLOCK<<2) | 3)?;
        put(&mut keys, descriptor);
        let len = descriptor >> 2;
        ensure!(len > 0 && keys.len()+payload.len()+len+4 <= MAX_BLOCK, "bad Atlas lane length");
        payload.push(lanes[3].take(1)?[0]);
        if len > 1 {
            payload.extend_from_slice(middle.take(len-2)?);
            payload.push(lanes[4].take(1)?[0]);
        }
    }
    ensure!(middle.0.is_empty() && lanes.iter().all(|l| l.0.is_empty()), "unused Atlas lanes");
    let len = keys.len() as u32;
    keys.append(&mut payload);
    keys.extend_from_slice(&len.to_le_bytes());
    Ok(keys)
}

// Retain the old frame descriptors only. If the alternative directory
// compresses worse by more than the body savings, rerun the plain writer.
#[derive(Default)]
struct Trial {
    meta: Vec<u8>,
    cursor: usize,
    saved: usize,
}

fn descriptor(meta: &mut Vec<u8>, data: &[u8]) {
    put(meta, data.len());
    meta.extend_from_slice(&blake3::hash(data).as_bytes()[..16]);
}

fn flush(out: &mut BufWriter<File>, meta: &mut Vec<u8>, raw: &mut Vec<u8>,
         written: &mut usize, payload: &mut Vec<u8>, compact: bool, trial: &mut Option<Trial>) -> Result<()> {
    let alternative = if trial.is_some() && raw.len()+payload.len() >= 512 {
        striped(raw, payload)?
    } else { Vec::new() };
    if compact {
        let length = raw.len() as u32;
        raw.append(payload);
        raw.extend_from_slice(&length.to_le_bytes());
    }
    ensure!(raw.len() <= MAX_BLOCK, "oversized Atlas block");
    let mut data = zstd::bulk::compress(raw, if compact {9} else {3})?;
    if let Some(t) = trial {
        t.meta.extend_from_slice(&meta[t.cursor..]);
        descriptor(&mut t.meta, &data);
        if !alternative.is_empty() && alternative.len() < data.len() {
            t.saved += data.len() - alternative.len();
            data = alternative;
        }
    }
    *written += data.len();
    ensure!(*written <= MAX_FILE && data.len() <= 2 * MAX_BLOCK, "Atlas file limit exceeded");
    descriptor(meta, &data);
    if let Some(t) = trial { t.cursor = meta.len(); }
    out.write_all(&data)?;
    raw.clear();
    Ok(())
}

pub(crate) fn write(path: &Path, lens: &[u32], columns: &Columns) -> Result<()> {
    write_run(path, lens, columns, false)
}

pub(crate) fn write_compact(path: &Path, lens: &[u32], columns: &Columns) -> Result<()> {
    write_run(path, lens, columns, true)
}

fn write_run(path: &Path, lens: &[u32], columns: &Columns, compact: bool) -> Result<()> {
    ensure!((1..=MAX_DOCS).contains(&lens.len()) && columns.len() <= MAX_KEYS
        && columns.values().map(Vec::len).sum::<usize>() <= MAX_ROWS, "oversized Atlas run");
    let out = BufWriter::new(File::create_new(path)?);
    encode_run(out, path, lens, columns, compact, compact)
}

fn encode_run(mut out: BufWriter<File>, path: &Path, lens: &[u32], columns: &Columns,
              compact: bool, compete: bool) -> Result<()> {
    let mut trial = compete.then(Trial::default);
    let mut meta = Vec::new();
    put(&mut meta, lens.len());
    for &len in lens { put(&mut meta, len as usize); }
    let mut inverse = Vec::new();
    if compact {
        let order = layout(lens.len(), columns)?;
        inverse.resize(order.len(), 0u16);
        put(&mut meta, order.len());
        for (i, &id) in order.iter().enumerate() {
            inverse[id as usize] = i as u16;
            meta.extend_from_slice(&id.to_le_bytes());
        }
    }
    let demand = if compact { columns.len().div_ceil(2) } else { columns.len() };
    let bytes = demand.clamp(8, MAX_BLOOM).next_power_of_two();
    let mut bloom = vec![0u8; bytes];
    for key in columns.keys() {
        for p in probes(key, bytes) { bloom[p >> 3] |= 1 << (p & 7); }
    }
    put(&mut meta, bytes);
    meta.extend_from_slice(&bloom);
    let mut written = 0;
    let mut raw = Vec::new();
    let mut payload = Vec::new();
    let mut previous: &[u8] = &[];
    for (key, rows) in columns {
        ensure!(!key.is_empty() && key.len() <= MAX_KEY, "invalid Atlas key size");
        let own = !compact && rows.len() >= 512;
        let large = compact && raw.len()+payload.len()+key.len()+rows.len()*7+64 > MAX_BLOCK;
        if !raw.is_empty() && (own || large) {
            flush(&mut out, &mut meta, &mut raw, &mut written, &mut payload, compact, &mut trial)?;
        }
        if raw.is_empty() {
            put(&mut meta, key.len());
            meta.extend_from_slice(key.as_bytes());
            previous = &[];
        }
        let shared = previous.iter().zip(key.as_bytes()).take_while(|(a, b)| a == b).count();
        if compact {
            let len = key.len() - shared;
            put(&mut raw, (shared << 4) | (len-1).min(15));
            if len >= 16 { put(&mut raw, len-16); }
            raw.extend_from_slice(&key.as_bytes()[shared..]);
            let start = payload.len();
            let mode = compact_rows(&mut payload, lens.len(), rows, &inverse)?;
            put(&mut raw, ((payload.len() - start) << 2) | mode);
        } else {
            put(&mut raw, shared);
            put(&mut raw, key.len() - shared);
            raw.extend_from_slice(&key.as_bytes()[shared..]);
            pack_rows(&mut raw, lens.len(), rows)?;
        }
        previous = key.as_bytes();
        let limit = if compact {COMPACT_GROUP} else {GROUP};
        if raw.len()+payload.len() >= limit || own {
            flush(&mut out, &mut meta, &mut raw, &mut written, &mut payload, compact, &mut trial)?;
        }
        ensure!(meta.len() <= MAX_META, "Atlas directory exceeds limit");
    }
    if !raw.is_empty() { flush(&mut out, &mut meta, &mut raw, &mut written, &mut payload, compact, &mut trial)?; }
    ensure!(meta.len() <= MAX_META, "Atlas directory exceeds limit");
    let data = zstd::bulk::compress(&meta, if compact {9} else {3})?;
    if let Some(t) = trial {
        if t.saved > 0 && data.len() >= t.saved
            && data.len() >= t.saved + zstd::bulk::compress(&t.meta, 9)?.len() {
            out.rewind()?;
            out.get_ref().set_len(0)?;
            return encode_run(out, path, lens, columns, compact, false);
        }
    }
    ensure!(written + data.len() + FOOTER <= MAX_FILE, "Atlas file limit exceeded");
    out.write_all(&data)?;
    out.write_all(blake3::hash(&data).as_bytes())?;
    out.write_all(&(data.len() as u32).to_le_bytes())?;
    out.write_all(if compact { COMPACT } else { MAGIC })?;
    out.flush()?;
    out.get_ref().sync_all()?;
    drop(out);
    let dir = Directory::open(path)?;
    ensure!(dir.lens() == lens, "Atlas lengths changed on disk");
    let mut expected = columns.iter();
    dir.visit(Select::All, |key, rows| {
        let (name, original) = expected.next().context("unexpected Atlas column")?;
        ensure!(name.as_str() == key && original.as_slice() == rows.as_slice(), "Atlas column changed on disk");
        Ok(())
    })?;
    ensure!(expected.next().is_none(), "missing Atlas column");
    Ok(())
}

fn frame(file: &mut File, offset: u64, size: usize, tag: &[u8], cap: usize, compact: bool) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut compressed = vec![0u8; size];
    file.read_exact(&mut compressed)?;
    ensure!(&blake3::hash(&compressed).as_bytes()[..tag.len()] == tag, "Atlas checksum mismatch");
    if compact && compressed.first().is_some_and(|&b| b <= 1) { return unstripe(&compressed); }
    decompress(&compressed, cap)
}

fn decompress(compressed: &[u8], cap: usize) -> Result<Vec<u8>> {
    let raw = zstd::zstd_safe::get_frame_content_size(compressed).ok().flatten()
        .context("invalid Atlas frame size")?;
    ensure!(raw > 0 && raw <= cap as u64, "oversized Atlas frame");
    Ok(zstd::bulk::decompress(compressed, raw as usize)?)
}

// The cache is private to the calling search thread. Repeated accesses
// promote immutable decoded frames, never logical document IDs or scores.
// A full validation bypasses this tier, and an observed file change
// forces a fresh read and checksum. Only the digest identifies content.
#[derive(Default)]
struct BlockCache {
    frames: BTreeMap<[u8;16], (u64, Rc<[u8]>)>,
    order: BTreeMap<u64, [u8;16]>,
    touched: u64,
    bytes: usize,
}

impl BlockCache {
    // Includes both tree entries, Rc header and allocation overhead.
    fn cost(size: usize) -> usize { size + 256 }
    fn get(&mut self, tag: &[u8;16]) -> Option<Rc<[u8]>> {
        let (age, frame) = self.frames.get_mut(tag)?;
        self.order.remove(age);
        self.touched = self.touched.wrapping_add(1);
        *age = self.touched;
        self.order.insert(*age, *tag);
        Some(frame.clone())
    }
    fn insert(&mut self, tag: [u8;16], frame: Rc<[u8]>, limit: usize) {
        let cost = Self::cost(frame.len());
        if cost > limit || self.frames.contains_key(&tag) { return; }
        while self.bytes + cost > limit {
            let Some((_, old)) = self.order.pop_first() else { return; };
            if let Some((_, dropped)) = self.frames.remove(&old) {
                self.bytes -= Self::cost(dropped.len());
            }
        }
        self.touched = self.touched.wrapping_add(1);
        self.bytes += cost;
        self.order.insert(self.touched, tag);
        self.frames.insert(tag, (self.touched, frame));
    }
}

thread_local! {
    static HOT: RefCell<BlockCache> = RefCell::new(BlockCache::default());
}

#[derive(Clone, Copy)]
enum Select<'a> { All, Exact(&'a [String]), Prefix(&'a [String]) }

impl Directory {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        let modified = metadata.modified().ok();
        let size = usize::try_from(metadata.len())?;
        ensure!((FOOTER..=MAX_FILE).contains(&size), "unexpected Atlas size");
        file.seek(SeekFrom::End(-(FOOTER as i64)))?;
        let mut footer = [0; FOOTER];
        file.read_exact(&mut footer)?;
        let compact = &footer[36..] == COMPACT;
        let adaptive = compact || &footer[36..] == MAGIC;
        ensure!(adaptive || &footer[36..] == LEGACY, "unknown Atlas run format");
        let digest: [u8; 32] = footer[..32].try_into()?;
        let stored = u32::from_le_bytes(footer[32..36].try_into()?) as usize;
        ensure!(stored <= MAX_META * 2 && stored <= size - FOOTER, "bad Atlas directory size");
        let end = (size - FOOTER - stored) as u64;
        let meta = frame(&mut file, end, stored, &digest, MAX_META, false)?;
        let mut input = Input(&meta);
        let docs = input.number(MAX_DOCS)?;
        ensure!(docs > 0, "empty Atlas run");
        let mut lens = Vec::with_capacity(docs);
        for _ in 0..docs { lens.push(input.number(u32::MAX as usize)? as u32); }
        let mut order = Vec::new();
        if compact {
            let count = input.number(docs)?;
            ensure!(count == 0 || count == docs, "invalid Atlas layout size");
            let mut seen = [false; MAX_DOCS];
            for _ in 0..count {
                let id = u16::from_le_bytes(input.take(2)?.try_into()?);
                ensure!((id as usize) < docs && !seen[id as usize], "bad Atlas permutation");
                seen[id as usize] = true;
                order.push(id);
            }
        }
        let len = input.number(MAX_BLOOM)?;
        ensure!(len >= 8 && len.is_power_of_two(), "invalid Atlas Bloom filter");
        let bloom = input.take(len)?.to_vec();
        let mut blocks = Vec::<Block>::new();
        let mut offset = 0;
        while !input.0.is_empty() {
            let n = input.number(MAX_KEY)?;
            let first = std::str::from_utf8(input.take(n)?)?.to_owned();
            let size = input.number(2 * MAX_BLOCK)?;
            let tag = input.take(16)?.try_into()?;
            ensure!(n > 0 && size > 0 && blocks.len() < MAX_KEYS
                && blocks.last().is_none_or(|b| b.first < first)
                && offset + size as u64 <= end, "invalid Atlas block index");
            blocks.push(Block { first, offset, size, tag });
            offset += size as u64;
        }
        ensure!(offset == end, "unreferenced Atlas blocks");
        Ok(Self { path: path.into(), lens, bloom, blocks, digest, adaptive, compact, order, modified, size })
    }

    pub(crate) fn lens(&self) -> &[u32] { &self.lens }

    pub(crate) fn memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.path.as_os_str().len() + self.lens.capacity() * 4
            + self.order.capacity()*2 + self.bloom.capacity() + self.blocks.capacity() * std::mem::size_of::<Block>()
            + self.blocks.iter().map(|b| b.first.capacity() + 32).sum::<usize>()
    }

    pub(crate) fn filter(&self) -> &[u8] { &self.bloom }

    pub(crate) fn may_contain(&self, key: &str) -> bool {
        !self.blocks.is_empty() && probe(self.filter(), key)
    }

    fn visit(&self, select: Select<'_>, mut emit: impl FnMut(&str, Vec<(u32, u32)>) -> Result<()>)
        -> Result<()> {
        let mut indexes: Vec<_> = match select {
            Select::All => (0..self.blocks.len()).collect(),
            Select::Exact(keys) => keys.iter().filter(|k| self.may_contain(k)).filter_map(|k| {
                self.blocks.partition_point(|b| b.first.as_str() <= k.as_str()).checked_sub(1)
            }).collect(),
            Select::Prefix(prefixes) => {
                let mut ids = Vec::new();
                for prefix in prefixes {
                    let i = self.blocks.partition_point(|b| b.first.as_str() <= prefix.as_str())
                        .saturating_sub(1);
                    for j in i..self.blocks.len() {
                        if j != i && !self.blocks[j].first.starts_with(prefix.as_str()) { break; }
                        ids.push(j);
                    }
                }
                ids
            }
        };
        if indexes.is_empty() { return Ok(()); }
        indexes.sort_unstable();
        indexes.dedup();
        let limit = if matches!(select, Select::All) {0} else {crate::memory::display_cache()};
        let mut file = None;
        let mut same = None;
        let mut word = Vec::new();
        let (mut terms, mut postings) = (0usize, 0usize);
        for i in indexes {
            let b = &self.blocks[i];
            let cached = if limit == 0 || self.modified.is_none() { None }
                else { HOT.with(|c| c.borrow_mut().get(&b.tag)) };
            if cached.is_some() && same.is_none() {
                let meta = self.path.metadata()?;
                same = Some(meta.len() == self.size as u64 && meta.modified().ok() == self.modified);
            }
            let raw = if let Some(hit) = cached.filter(|_| same == Some(true)) {
                hit
            } else {
                if file.is_none() { file = Some(File::open(&self.path)?); }
                let bytes = frame(file.as_mut().unwrap(), b.offset, b.size, &b.tag, MAX_BLOCK, self.compact)?;
                let data = Rc::<[u8]>::from(bytes);
                if limit > 0 { HOT.with(|c| c.borrow_mut().insert(b.tag, data.clone(), limit)); }
                data
            };
            let (mut input, mut payload) = if self.compact {
                let (frame, length) = raw.split_at(raw.len().checked_sub(4).context("missing Atlas dictionary")?);
                let n = u32::from_le_bytes(length.try_into()?) as usize;
                ensure!(n > 0 && n < frame.len(), "bad Atlas dictionary length");
                let (keys, payload) = frame.split_at(n);
                (Input(keys), Input(payload))
            } else { (Input(&raw), Input(&[])) };
            word.clear();
            while !input.0.is_empty() {
                let (prefix, size) = if self.compact {
                    let code = input.number((word.len()<<4) | 15)?;
                    let prefix = code >> 4;
                    let mut size = (code & 15) + 1;
                    if size == 16 { size += input.number(MAX_KEY)?; }
                    ensure!(prefix+size <= MAX_KEY, "oversized compact Atlas key");
                    (prefix, size)
                } else {
                    let prefix = input.number(word.len())?;
                    (prefix, input.number(MAX_KEY - prefix)?)
                };
                let suffix = input.take(size)?;
                ensure!(size > 0 && (word.is_empty() || &word[prefix..] < suffix),
                        "invalid Atlas key ordering");
                let first = word.is_empty();
                word.truncate(prefix);
                word.extend_from_slice(suffix);
                let key = std::str::from_utf8(&word)?;
                ensure!((!first || key == b.first.as_str())
                    && self.blocks.get(i + 1).is_none_or(|next| key < next.first.as_str()),
                    "Atlas key outside block");
                let keep = match select {
                    Select::All => true,
                    Select::Exact(list) => list.iter().any(|k| k == key),
                    Select::Prefix(list) => !key.starts_with(':') && !key.starts_with('^')
                        && list.iter().any(|k| key.starts_with(k.as_str())),
                };
                let rows = if self.compact {
                    let code = input.number((MAX_BLOCK<<2) | 3)?;
                    let data = payload.take(code >> 2)?;
                    ensure!(!data.is_empty(), "missing compact Atlas rows");
                    if keep { expand_compact(data, code & 3, self.lens.len(), &self.order)? }
                    else { Vec::new() }
                } else {
                    unpack_rows(&mut input, self.lens.len(), keep, self.adaptive)?
                };
                terms += 1;
                postings += rows.len();
                ensure!(terms <= MAX_KEYS && postings <= MAX_ROWS, "oversized Atlas run");
                if keep {
                    ensure!(self.may_contain(key), "unsound Atlas Bloom filter");
                    emit(key, rows)?;
                }
            }
            ensure!(payload.0.is_empty(), "unreferenced compact Atlas rows");
        }
        Ok(())
    }

    pub(crate) fn select(&self, keys: &[String]) -> Result<Columns> {
        let mut out = Columns::new();
        self.visit(Select::Exact(keys), |k, v| { out.insert(k.to_owned(), v); Ok(()) })?;
        Ok(out)
    }

    pub(crate) fn prefixes(&self, prefixes: &[String]) -> Result<Columns> {
        let mut out = Columns::new();
        self.visit(Select::Prefix(prefixes), |k, v| { out.insert(k.to_owned(), v); Ok(()) })?;
        Ok(out)
    }

    pub(crate) fn all(&self) -> Result<Columns> {
        let mut out = Columns::new();
        self.visit(Select::All, |k, v| { out.insert(k.to_owned(), v); Ok(()) })?;
        Ok(out)
    }

    pub(crate) fn verify(&self) -> Result<()> {
        let now = Self::open(&self.path)?;
        ensure!(now.digest == self.digest && self.compact == now.compact && self.adaptive == now.adaptive,
                "Atlas footer changed");
        self.visit(Select::All, |_, _| Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn striped_lists_are_reversible_and_bounded() -> Result<()> {
        // Cover single-byte, palette, interior and extended-length keys.
        for wide in [false, true] {
            let mut keys = Vec::new();
            let mut payload = Vec::new();
            for i in 0..400usize {
                let size = i%20+1;
                put(&mut keys, (size-1).min(15));
                if size >= 16 { put(&mut keys, size-16); }
                keys.extend_from_slice(&b"abcdefghijklmnopqrst"[..size]);
                let n = 1 + i % if wide { 100 } else { 2 };
                put(&mut keys, (n<<2) | (i&3));
                payload.extend((0..n).map(|k| k as u8));
            }
            let striped = striped(&keys, &payload)?;
            assert_eq!(striped[0], u8::from(wide));
            let size = keys.len() as u32;
            keys.extend_from_slice(&payload);
            keys.extend_from_slice(&size.to_le_bytes());
            assert_eq!(unstripe(&striped)?, keys);
            assert!(unstripe(&striped[..striped.len()-1]).is_err());
            assert!(unstripe(&[0, 7, 0]).is_err());
        }
        Ok(())
    }

    #[test]
    fn striped_competition_charges_the_complete_directory() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let lens = vec![47; 4096];
        let mut cols = Columns::new();
        let mut seed = 127u32;
        for i in 0..12000usize {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            cols.insert(format!("column{i:05}"), vec![(seed >> 20, 5)]);
        }
        let plain = temp.path().join("plain.sft");
        let best = temp.path().join("best.sft");
        encode_run(BufWriter::new(File::create_new(&plain)?), &plain, &lens, &cols, true, false)?;
        write_compact(&best, &lens, &cols)?;
        assert!(best.metadata()?.len() <= plain.metadata()?.len());
        for file in [best, plain] {
            let d = Directory::open(&file)?;
            assert_eq!(d.all()?, cols);
            assert_eq!(d.select(&["column09999".into()])?["column09999"], cols["column09999"]);
            assert_eq!(d.prefixes(&["column000".into()])?.len(), 100);
        }
        Ok(())
    }

    #[test]
    fn compact_coordinates_and_palettes() -> Result<()> {
        let docs = 4096;
        let mut bytes = Vec::new();
        for &weight in SINGLES.iter().chain(&[u32::MAX]) {
            let rows = [(4095, weight)];
            bytes.clear();
            let mode = compact_rows(&mut bytes, docs, &rows, &[])?;
            assert_eq!(expand_compact(&bytes, mode, docs, &[])?, rows);
            if SINGLES.contains(&weight) { assert_eq!(bytes.len(), 2); }
        }
        // Even IDs followed by odd IDs collapse a scattered list to one run.
        let order = (0..4096u16).step_by(2).chain((1..4096u16).step_by(2)).collect::<Vec<_>>();
        let inverse = (0..4096u16).map(|id| id/2 + 2048*(id%2)).collect::<Vec<_>>();
        let rows = (0..4096u32).step_by(2).map(|id| (id, 5)).collect::<Vec<_>>();
        bytes.clear();
        let mode = compact_rows(&mut bytes, docs, &rows, &inverse)?;
        assert_eq!(mode, 2);
        assert_eq!(expand_compact(&bytes, mode, docs, &order)?, rows);
        assert!(expand_compact(&bytes, mode, docs, &[]).is_err());
        assert!(expand_compact(&bytes[1..], mode, docs, &order).is_err());
        assert!(expand_compact(&[12, 0], 3, 10, &[]).is_err());
        assert!(compact_rows(&mut bytes, docs, &[(4096, 5)], &inverse).is_err());
        Ok(())
    }

    #[test]
    fn compact_file_reuses_directory_and_verifies_all_blocks() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("compact.sft");
        let mut cols = Columns::new();
        for i in 0..4096u32 {
            let rows = (0..1024).filter(|d| d%32==i%32)
                .map(|d| (d, if d==i {u32::MAX} else {5})).collect();
            cols.insert(format!("word{i:04}"), rows);
        }
        cols.insert(":1first".into(), vec![(3,25)]);
        cols.insert("^example phrase".into(), vec![(7,5)]);
        cols.insert("نص".repeat(MAX_KEY / 4), vec![(3,5),(1000,7)]);
        cols.insert("末".into(), vec![(1023, 2)]);
        cols.insert("é".into(), vec![]);
        let lens = vec![37; 1024];
        write_compact(&path, &lens, &cols)?;
        let directory = Directory::open(&path)?;
        assert!(directory.compact && directory.blocks.len() > 1);
        assert_eq!(directory.lens(), lens);
        assert_eq!(directory.all()?, cols);
        assert_eq!(directory.prefixes(&["word03".into()])?.len(), 100);
        assert_eq!(directory.select(&["word0035".into()])?["word0035"], cols["word0035"]);
        directory.verify()?;
        let mut damaged = fs::read(&path)?;
        damaged[0] ^= 1;
        fs::write(&path, damaged)?;
        assert!(directory.verify().is_err());
        Ok(())
    }

    #[test]
    fn monotone_codes_cover_dense_sparse_and_boundary_lists() -> Result<()> {
        for docs in [1, 3, 5, 7, 8, 63, 512, 2047, 4095, 4096] {
            for n in (0..=docs).filter(|&n| n <= 35 || n % 17 == 0 || docs - n <= 5) {
                for weight in [0u32, 2, 5, 25] {
                    let rows = (0..n).map(|i| {
                        let d = if n < 2 { docs - 1 } else { i * (docs - 1) / (n - 1) };
                        (d as u32, if weight == 0 { u32::MAX - i as u32 } else { weight })
                    }).collect::<Vec<_>>();
                    let mut raw = Vec::new();
                    pack_rows(&mut raw, docs, &rows)?;
                    let mut input = Input(&raw);
                    assert_eq!(unpack_rows(&mut input, docs, true, true)?, rows);
                    assert!(input.0.is_empty());
                    let mut skipped = Input(&raw);
                    assert!(unpack_rows(&mut skipped, docs, false, true)?.is_empty());
                    assert!(skipped.0.is_empty());
                }
            }
        }
        Ok(())
    }

    fn roundtrip(values: Vec<u32>) -> Result<Option<u8>> {
        let n = values.len();
        let rows = values.into_iter().enumerate()
            .map(|(i,w)| (i as u32,w)).collect::<Vec<_>>();
        let mut bytes = vec![];
        pack_rows(&mut bytes,n,&rows)?;
        let mut skipped = Input(&bytes);
        assert!(unpack_rows(&mut skipped,n,false,true)?.is_empty());
        assert!(skipped.0.is_empty());
        let mut read = Input(&bytes);
        assert_eq!(unpack_rows(&mut read,n,true,true)?, rows);
        assert!(read.0.is_empty());
        let mut header = Input(&bytes);
        header.number(MAX_DOCS * 4 + 3)?;
        let literal:usize = rows.iter().map(|r|number_len(r.1 as usize)).sum();
        assert!(header.0.len() <= literal);
        if header.0.first() != Some(&0) { return Ok(None); }
        header.take(1)?;
        let nbytes = header.number(literal)?;
        assert_eq!(nbytes, header.0.len());
        assert!(unpack_rows(&mut Input(&bytes),n,true,false).is_err());
        assert!(unpack_rows(&mut Input(&bytes[..bytes.len()-1]),n,true,true).is_err());
        Ok(Some(header.0[0]))
    }

    #[test]
    fn exact_rank_entropy_and_sparse_overrides() -> Result<()> {
        let mut matrix = (0..1007u32)
            .map(|i| (1+i%16)*(181+i/16)).collect::<Vec<_>>();
        matrix[311] = u32::MAX;
        assert!(matches!(roundtrip(matrix)?,Some(34..=37)));
        let mut sparse = vec![5; 4096];
        sparse[0] = 9;
        sparse[4000] = u32::MAX;
        assert_eq!(roundtrip(sparse)?,Some(0));
        let mut x = 1u32;
        let mut next = || { x = x.wrapping_mul(1664525).wrapping_add(1013904223); x >> 16 };
        let unary = (0..1024).map(|_|match next()%10 {
            0 => 25, 1 => 2, 2 => 10, _ => 5
        }).collect();
        assert!(matches!(roundtrip(unary)?,Some(1..=4)));
        let binary = (0..1037).map(|_|if next()%2 == 0 {2} else {5}).collect();
        assert!(matches!(roundtrip(binary)?,Some(9..=20)));
        for n in 1..160 {
            for k in 1..=8 {
                roundtrip((0..n).map(|_| match next()%k {
                    0 => 2, 1 => 25, 2 => 5, 3 => 10, 4 => 128, 5 => 127,
                    _ => (next()+1)*2048,
                }).collect())?;
            }
        }
        let mut rows = vec![(0,0);16];
        for bad in [&[0,5,16,2][..], &[0,0], &[2,4,0], &[4,1], &[35,1], &[80]] {
            assert!(unpack_weights(Input(bad),&mut rows).is_err());
        }
        let mut overflow = vec![34, 1, 2, 3, 4];
        put(&mut overflow,u32::MAX as usize);
        assert!(unpack_weights(Input(&overflow),&mut rows).is_err());
        Ok(())
    }

    #[test]
    fn cache_is_bounded_and_promotes_hits() {
        let mut cache = BlockCache::default();
        let limit = 2*BlockCache::cost(32);
        for id in [1,2] {cache.insert([id;16],Rc::from(vec![id;32]),limit);}
        assert!(cache.get(&[1;16]).is_some());
        cache.insert([3;16],Rc::from(vec![3;32]),limit);
        assert!(cache.get(&[2;16]).is_none());
        assert!(cache.get(&[1;16]).is_some());
        assert_eq!(cache.bytes,limit);
        cache.insert([4;16],Rc::from(vec![1;limit]),limit);
        assert!(cache.get(&[4;16]).is_none());
    }

    #[test]
    fn prefix_seeks_and_legacy_frames() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("old.sft");
        let mut cols = Columns::new();
        for k in [":1terms", "^terms index", "test", "term", "terms", "thing", "العراق"] {
            cols.insert(k.to_owned(),vec![(0,5), (1,10)]);
        }
        write(&path,&[1,2],&cols)?;
        // Lists this short always use the v1 literal format.
        let mut bytes = fs::read(&path)?;
        *bytes.last_mut().unwrap() = 1;
        fs::write(&path,bytes)?;
        let directory = Directory::open(&path)?;
        assert_eq!(directory.all()?,cols);
        let matched = directory.prefixes(&["term".into(),"الع".into()])?;
        assert_eq!(matched.keys().map(String::as_str).collect::<Vec<_>>(),["term","terms","العراق"]);
        assert_eq!(directory.prefixes(&[String::new()])?.len(),5);
        assert!(directory.prefixes(&[])?.is_empty());
        fs::remove_file(&path)?;
        assert!(directory.select(&["term".into()]).is_err());
        Ok(())
    }

    #[test]
    fn selective_io_and_folded_filters() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("atlas.sft");
        let mut cols = Columns::new();
        cols.insert("a".into(), (0..1024).map(|i| (i, 5)).collect());
        cols.insert("z".into(), (0..600).map(|i| (i, i + 1)).collect());
        for i in 0..4096 {
            cols.insert(format!(":1استعلام{i}"), vec![(i % 1024, i + 1)]);
        }
        let lens = vec![12; 1024];
        write(&path, &lens, &cols)?;
        let dir = Directory::open(&path)?;
        assert_eq!(dir.lens(), lens);
        assert!(dir.memory_bytes() > 0);
        dir.verify()?;
        assert_eq!(dir.all()?, cols);
        let mut group = [0; 128];
        for (i, &v) in dir.filter().iter().enumerate() { group[i % 128] |= v; }
        for k in cols.keys() { assert!(dir.may_contain(k) && probe(&group, k)); }
        let selected = dir.select(&["z".into(), "z".into(), "missing".into()])?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected["z"], cols["z"]);
        let mut data = fs::read(&path)?;
        data[0] ^= 1;
        fs::write(&path, &data)?;
        assert_eq!(dir.select(&["z".into()])?, selected);
        assert!(dir.verify().is_err());
        assert!(dir.all().is_err());
        *data.last_mut().unwrap() ^= 1;
        fs::write(&path, &data)?;
        assert!(Directory::open(&path).is_err());
        Ok(())
    }
}
