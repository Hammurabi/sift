//! Immutable live Atlas posting runs. A small footer gives a Bloom filter and
//! the first key and digest of each independently compressed block. Neither
//! steady-state operation nor a query requires an open handle per run.
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(crate) type Columns = BTreeMap<String, Vec<(u32, u32)>>;
const MAGIC: &[u8; 8] = b"SIFT-LX\x01";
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
        for &(_, weight) in rows { put(out, weight as usize); }
    }
    Ok(())
}

fn unpack_rows(input: &mut Input<'_>, docs: usize, keep: bool) -> Result<Vec<(u32, u32)>> {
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
    if weight == 0 {
        for i in 0..n {
            let value = input.number(u32::MAX as usize)?;
            ensure!(value > 0, "zero Atlas weight");
            if keep { rows[i].1 = value as u32; }
        }
    }
    Ok(rows)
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
}

fn flush(out: &mut BufWriter<File>, meta: &mut Vec<u8>, raw: &mut Vec<u8>,
         written: &mut usize) -> Result<()> {
    ensure!(raw.len() <= MAX_BLOCK, "oversized Atlas block");
    let data = zstd::bulk::compress(raw, 3)?;
    *written += data.len();
    ensure!(*written <= MAX_FILE && data.len() <= 2 * MAX_BLOCK, "Atlas file limit exceeded");
    put(meta, data.len());
    meta.extend_from_slice(&blake3::hash(&data).as_bytes()[..16]);
    out.write_all(&data)?;
    raw.clear();
    Ok(())
}

pub(crate) fn write(path: &Path, lens: &[u32], columns: &Columns) -> Result<()> {
    ensure!((1..=MAX_DOCS).contains(&lens.len()) && columns.len() <= MAX_KEYS
        && columns.values().map(Vec::len).sum::<usize>() <= MAX_ROWS, "oversized Atlas run");
    let mut out = BufWriter::new(File::create_new(path)?);
    let mut meta = Vec::new();
    put(&mut meta, lens.len());
    for &len in lens { put(&mut meta, len as usize); }
    let bytes = columns.len().clamp(8, MAX_BLOOM).next_power_of_two();
    let mut bloom = vec![0u8; bytes];
    for key in columns.keys() {
        for p in probes(key, bytes) { bloom[p >> 3] |= 1 << (p & 7); }
    }
    put(&mut meta, bytes);
    meta.extend_from_slice(&bloom);
    let mut written = 0;
    let mut raw = Vec::new();
    let mut previous: &[u8] = &[];
    for (key, rows) in columns {
        ensure!(!key.is_empty() && key.len() <= MAX_KEY, "invalid Atlas key size");
        let own = rows.len() >= 512;
        if !raw.is_empty() && own { flush(&mut out, &mut meta, &mut raw, &mut written)?; }
        if raw.is_empty() {
            put(&mut meta, key.len());
            meta.extend_from_slice(key.as_bytes());
            previous = &[];
        }
        let shared = previous.iter().zip(key.as_bytes()).take_while(|(a, b)| a == b).count();
        put(&mut raw, shared);
        put(&mut raw, key.len() - shared);
        raw.extend_from_slice(&key.as_bytes()[shared..]);
        pack_rows(&mut raw, lens.len(), rows)?;
        previous = key.as_bytes();
        if raw.len() >= GROUP || own { flush(&mut out, &mut meta, &mut raw, &mut written)?; }
        ensure!(meta.len() <= MAX_META, "Atlas directory exceeds limit");
    }
    if !raw.is_empty() { flush(&mut out, &mut meta, &mut raw, &mut written)?; }
    ensure!(meta.len() <= MAX_META, "Atlas directory exceeds limit");
    let data = zstd::bulk::compress(&meta, 3)?;
    ensure!(written + data.len() + FOOTER <= MAX_FILE, "Atlas file limit exceeded");
    out.write_all(&data)?;
    out.write_all(blake3::hash(&data).as_bytes())?;
    out.write_all(&(data.len() as u32).to_le_bytes())?;
    out.write_all(MAGIC)?;
    out.flush()?;
    out.get_ref().sync_all()?;
    drop(out);
    let dir = Directory::open(path)?;
    ensure!(dir.lens() == lens, "Atlas lengths changed on disk");
    let mut expected = columns.iter();
    dir.visit(None, |key, rows| {
        let (name, original) = expected.next().context("unexpected Atlas column")?;
        ensure!(name.as_str() == key && original.as_slice() == rows.as_slice(), "Atlas column changed on disk");
        Ok(())
    })?;
    ensure!(expected.next().is_none(), "missing Atlas column");
    Ok(())
}

fn frame(file: &mut File, offset: u64, size: usize, tag: &[u8], cap: usize) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut compressed = vec![0u8; size];
    file.read_exact(&mut compressed)?;
    ensure!(&blake3::hash(&compressed).as_bytes()[..tag.len()] == tag, "Atlas checksum mismatch");
    let raw = zstd::zstd_safe::get_frame_content_size(&compressed).ok().flatten()
        .context("invalid Atlas frame size")?;
    ensure!(raw > 0 && raw <= cap as u64, "oversized Atlas frame");
    Ok(zstd::bulk::decompress(&compressed, raw as usize)?)
}

impl Directory {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let size = usize::try_from(file.metadata()?.len())?;
        ensure!((FOOTER..=MAX_FILE).contains(&size), "unexpected Atlas size");
        file.seek(SeekFrom::End(-(FOOTER as i64)))?;
        let mut footer = [0; FOOTER];
        file.read_exact(&mut footer)?;
        ensure!(&footer[36..] == MAGIC, "unknown Atlas run format");
        let digest: [u8; 32] = footer[..32].try_into()?;
        let stored = u32::from_le_bytes(footer[32..36].try_into()?) as usize;
        ensure!(stored <= MAX_META * 2 && stored <= size - FOOTER, "bad Atlas directory size");
        let end = (size - FOOTER - stored) as u64;
        let meta = frame(&mut file, end, stored, &digest, MAX_META)?;
        let mut input = Input(&meta);
        let docs = input.number(MAX_DOCS)?;
        ensure!(docs > 0, "empty Atlas run");
        let mut lens = Vec::with_capacity(docs);
        for _ in 0..docs { lens.push(input.number(u32::MAX as usize)? as u32); }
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
        Ok(Self { path: path.into(), lens, bloom, blocks, digest })
    }

    pub(crate) fn lens(&self) -> &[u32] { &self.lens }

    pub(crate) fn memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.path.as_os_str().len() + self.lens.capacity() * 4
            + self.bloom.capacity() + self.blocks.capacity() * std::mem::size_of::<Block>()
            + self.blocks.iter().map(|b| b.first.capacity() + 32).sum::<usize>()
    }

    pub(crate) fn filter(&self) -> &[u8] { &self.bloom }

    pub(crate) fn may_contain(&self, key: &str) -> bool {
        !self.blocks.is_empty() && probe(self.filter(), key)
    }

    fn visit(&self, keys: Option<&[String]>, mut emit: impl FnMut(&str, Vec<(u32, u32)>) -> Result<()>)
        -> Result<()> {
        let indexes: Vec<_> = if let Some(keys) = keys {
            let mut ids = keys.iter().filter(|k| self.may_contain(k)).filter_map(|k| {
                self.blocks.partition_point(|b| b.first.as_str() <= k.as_str()).checked_sub(1)
            }).collect::<Vec<_>>();
            ids.sort_unstable();
            ids.dedup();
            ids
        } else { (0..self.blocks.len()).collect() };
        if indexes.is_empty() { return Ok(()); }
        let mut file = File::open(&self.path)?;
        let mut word = Vec::new();
        let (mut terms, mut postings) = (0usize, 0usize);
        for i in indexes {
            let b = &self.blocks[i];
            let raw = frame(&mut file, b.offset, b.size, &b.tag, MAX_BLOCK)?;
            let mut input = Input(&raw);
            word.clear();
            while !input.0.is_empty() {
                let prefix = input.number(word.len())?;
                let size = input.number(MAX_KEY - prefix)?;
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
                let keep = keys.is_none_or(|list| list.iter().any(|k| k == key));
                let rows = unpack_rows(&mut input, self.lens.len(), keep)?;
                terms += 1;
                postings += rows.len();
                ensure!(terms <= MAX_KEYS && postings <= MAX_ROWS, "oversized Atlas run");
                if keep {
                    ensure!(self.may_contain(key), "unsound Atlas Bloom filter");
                    emit(key, rows)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn select(&self, keys: &[String]) -> Result<Columns> {
        let mut out = Columns::new();
        self.visit(Some(keys), |k, v| { out.insert(k.to_owned(), v); Ok(()) })?;
        Ok(out)
    }

    pub(crate) fn all(&self) -> Result<Columns> {
        let mut out = Columns::new();
        self.visit(None, |k, v| { out.insert(k.to_owned(), v); Ok(()) })?;
        Ok(out)
    }

    pub(crate) fn verify(&self) -> Result<()> {
        ensure!(Self::open(&self.path)?.digest == self.digest, "Atlas footer changed");
        self.visit(None, |_, _| Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
                    assert_eq!(unpack_rows(&mut input, docs, true)?, rows);
                    assert!(input.0.is_empty());
                    let mut skipped = Input(&raw);
                    assert!(unpack_rows(&mut skipped, docs, false)?.is_empty());
                    assert!(skipped.0.is_empty());
                }
            }
        }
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
