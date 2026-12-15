//! Seekable positional vocabulary. Only the first key and extent of each
//! block are resident. Short postings compress with the front-coded keys.
//! Long postings live immediately after the block, so neither a miss nor an
//! anchor cost estimate needs to read a neighbouring word's positions.
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::mem::size_of;

const MAGIC: &[u8; 8] = b"SIFT-22T";
const FOOTER: usize = MAGIC.len() + 4 + 32;
const TERMS: usize = 256;
const INLINE: usize = 256;
const MAX_TERM: usize = 65536;
const MAX_ROWS: usize = 4 << 20;
const MAX_BLOCK: usize = 256 << 10;
const MAX_POSTING: usize = 128 << 20;
const MAX_DIRECTORY: usize = 32 << 20;
const MAX_DATA: usize = 512 << 20;
type Row = (String, Vec<u8>);

fn put(out: &mut Vec<u8>, mut n: usize) {
    while n >= 128 {
        out.push((n as u8) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(n <= self.0.len(), "short positional dictionary");
        let (part, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(part)
    }

    fn number(&mut self, max: usize) -> Result<usize> {
        let mut acc = 0u64;
        for shift in (0..35).step_by(7) {
            let b = self.take(1)?[0];
            acc |= u64::from(b & 127) << shift;
            if b < 128 {
                ensure!(acc <= max as u64, "positional dictionary value out of range");
                return Ok(acc as usize);
            }
        }
        anyhow::bail!("invalid positional dictionary integer")
    }
}

// File::try_clone shares a cursor with the parent on Unix. Use explicit
// offsets so overlapping search and verification cannot move each other.
pub(super) fn read(file: &File, offset: u64, n: usize) -> Result<Vec<u8>> {
    ensure!(n <= MAX_POSTING, "oversized positional read");
    let mut buffer = vec![0; n];
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(&mut buffer, offset)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut got = 0;
        while got < n {
            let k = file.seek_read(&mut buffer[got..], offset + got as u64)?;
            ensure!(k > 0, "short positional read");
            got += k;
        }
    }
    #[cfg(not(any(unix, windows)))]
    anyhow::bail!("positional file reads unavailable");
    Ok(buffer)
}

pub(super) fn read_verified(file: &File, offset: u64, len: usize, tag: &[u8]) -> Result<Vec<u8>> {
    let data = read(file, offset, len)?;
    ensure!(&blake3::hash(&data).as_bytes()[..tag.len()] == tag, "positional checksum mismatch");
    Ok(data)
}

// Byte prefixes may end inside a scalar. Reassemble the full spelling
// before interpreting it as UTF-8. Both lengths usually fit a single byte.
fn front(out: &mut Vec<u8>, key: &[u8], last: &[u8]) {
    let common = last.iter().zip(key).take_while(|(a,b)| a == b).count();
    let tail = key.len() - common;
    out.push(((common.min(15) << 4) | tail.min(15)) as u8);
    if common >= 15 { put(out, common); }
    if tail >= 15 { put(out, tail); }
    out.extend_from_slice(&key[common..]);
}

fn extent(row: &Row) -> Result<usize> {
    ensure!(!row.0.is_empty() && row.0.len() <= MAX_TERM && row.1.len() <= MAX_POSTING,
            "invalid positional key or posting size");
    Ok(row.0.len() + row.1.len().min(INLINE).max(16) + 16)
}

pub(super) fn encode(rows: Vec<Row>) -> Result<Vec<u8>> {
    ensure!(rows.len() <= MAX_ROWS && rows.windows(2).all(|p| p[0].0 < p[1].0),
            "split or sort positional vocabulary");
    let mut out = Vec::new();
    let mut dir = Vec::new();
    let mut raw = Vec::new();
    let mut at = 0;
    let mut expanded = rows.len() * size_of::<Row>();
    while at < rows.len() {
        let mut bound = 0;
        let mut end = at;
        while end < rows.len() && end-at < TERMS {
            let row = &rows[end];
            let cost = extent(row)?;
            if bound + cost > MAX_BLOCK { break; }
            bound += cost;
            expanded += row.0.len() + row.1.len();
            ensure!(expanded <= MAX_DATA, "split expanded positional dictionary");
            end += 1;
        }
        let block = &rows[at..end];
        let first = &block[0].0;
        put(&mut dir, first.len());
        dir.extend_from_slice(first.as_bytes());
        put(&mut dir, block.len());

        // The first spelling is already in the directory.
        raw.clear();
        let mut last = first.as_bytes();
        let mut external = 0;
        for (i,(key,data)) in block.iter().enumerate() {
            if i != 0 { front(&mut raw, key.as_bytes(), last); }
            last = key.as_bytes();
            put(&mut raw, data.len());
            if data.len() <= INLINE {
                raw.extend_from_slice(data);
            } else {
                raw.extend_from_slice(&blake3::hash(data).as_bytes()[..16]);
                external += data.len();
            }
        }
        ensure!(raw.len() <= MAX_BLOCK, "oversized positional block");
        let packed = if raw.len() > 64 { zstd::bulk::compress(&raw, 5)? } else { Vec::new() };
        let encoded = if !packed.is_empty() && packed.len() < raw.len() { &packed } else { &raw };
        put(&mut dir, raw.len());
        put(&mut dir, encoded.len());
        put(&mut dir, external);
        dir.extend_from_slice(&blake3::hash(encoded).as_bytes()[..16]);
        ensure!(dir.len() <= MAX_DIRECTORY && out.len()+encoded.len()+external+dir.len()+FOOTER <= MAX_DATA,
                "split positional dictionary");
        out.extend_from_slice(encoded);
        for (_,data) in block {
            if data.len() > INLINE { out.extend_from_slice(data); }
        }
        at = end;
    }
    out.extend_from_slice(&dir);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(dir.len() as u32).to_le_bytes());
    out.extend_from_slice(blake3::hash(&dir).as_bytes());
    Ok(out)
}

struct Block {
    first: Box<str>,
    start: u64,
    raw: u32,
    encoded: u32,
    external: u32,
    count: u16,
    tag: [u8;16],
}

pub(super) struct Index {
    blocks: Vec<Block>,
    count: usize,
}

enum Value<'a> {
    Inline(&'a [u8]),
    External(u64,usize,&'a [u8]),
}
impl Value<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Inline(raw) => raw.len(),
            Self::External(_,n,_) => *n,
        }
    }

    fn load(&self, file: &File) -> Result<Vec<u8>> {
        match self {
            Self::Inline(raw) => Ok(raw.to_vec()),
            Self::External(at,n,tag) => read_verified(file, *at, *n, tag),
        }
    }
}

impl Index {
    pub(super) fn open(file: &File, start: u64, bytes: usize) -> Result<Self> {
        ensure!((FOOTER..=MAX_DATA).contains(&bytes), "invalid positional directory extent");
        let end = start.checked_add(bytes as u64).context("positional offset overflow")?;
        ensure!(end <= file.metadata()?.len(), "truncated positional dictionary");
        let tail = read(file, end-FOOTER as u64, FOOTER)?;
        ensure!(&tail[..8] == MAGIC, "unknown positional directory");
        let n = u32::from_le_bytes(tail[8..12].try_into()?) as usize;
        ensure!(n <= MAX_DIRECTORY && n <= bytes-FOOTER, "oversized positional directory");
        let limit = end - (FOOTER+n) as u64;
        let dir = read_verified(file, limit, n, &tail[12..])?;
        let mut input = Input(&dir);
        let mut blocks = Vec::<Block>::new();
        let mut at = start;
        let mut count = 0usize;
        while !input.0.is_empty() {
            let len = input.number(MAX_TERM)?;
            let first = std::str::from_utf8(input.take(len)?)?;
            ensure!(!first.is_empty() && blocks.last().is_none_or(|b| b.first.as_ref() < first),
                    "unordered positional directory");
            let entries = input.number(TERMS)?;
            let raw = input.number(MAX_BLOCK)?;
            let encoded = input.number(raw)?;
            let external = input.number(MAX_DATA)?;
            let tag = input.take(16)?.try_into()?;
            count += entries;
            ensure!(entries > 0 && raw >= entries && encoded > 0 && count <= MAX_ROWS
                    && (encoded + external) as u64 <= limit-at,
                    "invalid positional block extent");
            blocks.push(Block { first: first.into(), start: at, raw: raw as u32,
                encoded: encoded as u32, external: external as u32, count: entries as u16, tag });
            at += (encoded+external) as u64;
        }
        ensure!(at == limit, "stray positional dictionary bytes");
        blocks.shrink_to_fit();
        Ok(Self { blocks, count })
    }

    pub(super) fn count(&self) -> usize { self.count }

    pub(super) fn bytes(&self) -> usize {
        size_of::<Self>() + self.blocks.capacity()*size_of::<Block>()
            + self.blocks.iter().map(|b| b.first.len()).sum::<usize>()
    }

    // Visit each entry at most once without allocating a String per miss.
    // An early return is safe after the entire compressed block is verified.
    fn visit(&self, file: &File, i: usize,
             mut f: impl FnMut(&str,Value<'_>) -> Result<bool>) -> Result<()> {
        let b = &self.blocks[i];
        let bytes = read_verified(file, b.start, b.encoded as usize, &b.tag)?;
        let raw = if b.encoded < b.raw {
            zstd::bulk::decompress(&bytes, b.raw as usize)?
        } else { bytes };
        ensure!(raw.len() == b.raw as usize, "short positional block");
        let mut input = Input(&raw);
        let mut key = b.first.as_bytes().to_vec();
        let mut offset = b.start + u64::from(b.encoded);
        let stop = offset + u64::from(b.external);
        for j in 0..b.count {
            if j != 0 {
                let h = input.take(1)?[0] as usize;
                let shared = if h >> 4 == 15 { input.number(MAX_TERM)? } else { h >> 4 };
                let n = if h & 15 == 15 { input.number(MAX_TERM)? } else { h & 15 };
                ensure!(shared <= key.len() && shared+n <= MAX_TERM, "bad positional key prefix");
                let tail = input.take(n)?;
                ensure!(&key[shared..] < tail, "unordered positional key");
                key.truncate(shared);
                key.extend_from_slice(tail);
            }
            let word = std::str::from_utf8(&key)?;
            let n = input.number(MAX_POSTING)?;
            let value = if n <= INLINE {
                Value::Inline(input.take(n)?)
            } else {
                ensure!(n as u64 <= stop-offset, "out-of-range positional payload");
                let at = offset;
                offset += n as u64;
                Value::External(at,n,input.take(16)?)
            };
            if !f(word,value)? { return Ok(()); }
        }
        ensure!(input.0.is_empty() && offset == stop && self.blocks.get(i+1)
            .is_none_or(|b| key.as_slice() < b.first.as_bytes()), "invalid positional block end");
        Ok(())
    }

    fn find<T>(&self, file: &File, term: &str,
               mut read: impl FnMut(Value<'_>) -> Result<T>) -> Result<Option<T>> {
        let after = self.blocks.partition_point(|b| b.first.as_ref() <= term);
        if after == 0 { return Ok(None); }
        let mut hit = None;
        self.visit(file, after-1, |word,value| {
            if word == term { hit = Some(read(value)?); }
            Ok(word < term)
        })?;
        Ok(hit)
    }

    pub(super) fn length(&self, file: &File, term: &str) -> Result<Option<usize>> {
        self.find(file,term,|value| Ok(value.len()))
    }

    pub(super) fn get(&self, file: &File, term: &str) -> Result<Option<Vec<u8>>> {
        self.find(file,term,|value| value.load(file))
    }

    pub(super) fn all(&self, file: &File) -> Result<Vec<Row>> {
        let mut expanded = self.count * size_of::<Row>();
        let mut rows = Vec::with_capacity(self.count);
        for i in 0..self.blocks.len() {
            self.visit(file,i,|word,value| {
                expanded += word.len() + value.len();
                ensure!(expanded <= MAX_DATA, "oversized expanded positional dictionary");
                rows.push((word.to_owned(),value.load(file)?));
                Ok(true)
            })?;
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn embedded_dictionary_keeps_cursor_and_exact_spellings() -> Result<()> {
        let mut rows = (0..1077).map(|id| {
            let n = if id % 71 == 0 { 2048 } else { id % 17 };
            (format!("waterway{id:04}"), vec![id as u8; n])
        }).collect::<Vec<_>>();
        rows.extend([
            ("é".into(), vec![1; 256]), ("ê".into(), vec![3; 257]),
            ("言語".into(), vec![4; 32]), ("جامعة".into(), vec![5; 33]),
            ("أ".repeat(16000), vec![6; 256 << 10]),
            ("أ".repeat(16001), vec![7; 1]),
        ]);
        rows.sort_unstable();
        let data = encode(rows.clone())?;
        let mut file = tempfile::tempfile()?;
        file.write_all(&[0xAA; 113])?;
        file.write_all(&data)?;
        file.write_all(&[0xBB; 17])?;
        let index = Index::open(&file,113,data.len())?;
        assert!(index.blocks.len() > 4);
        assert!(index.bytes() < data.len());
        assert_eq!(index.all(&file)?,rows);
        for (term,payload) in rows.iter().rev().step_by(17) {
            assert_eq!(index.get(&file,term)?.as_ref(),Some(payload));
            assert_eq!(index.length(&file,term)?,Some(payload.len()));
        }
        for b in &index.blocks { assert!(index.get(&file,&b.first)?.is_some()); }
        for term in ["", "waterway0001x", "waterway9999", "肆", "🫖"] {
            assert!(index.get(&file,term)?.is_none());
        }
        #[cfg(unix)]
        assert_eq!(file.stream_position()?,113+data.len() as u64+17);
        Ok(())
    }

    #[test]
    fn damaged_blocks_fail_on_access_and_compaction() -> Result<()> {
        let mut data = encode(vec![("a".into(),vec![1]),("b".into(),vec![0;INLINE+1])])?;
        let mut file = tempfile::tempfile()?;
        file.write_all(&data)?;
        let index = Index::open(&file,0,data.len())?;
        let at = index.blocks[0].encoded as usize;
        data[at] ^= 0x80;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&data)?;
        // An independent small term reads the dictionary but never reads
        // a neighbouring dense extent. A full walk must check both.
        assert_eq!(index.get(&file,"a")?,Some(vec![1]));
        assert_eq!(index.length(&file,"b")?,Some(INLINE+1));
        assert!(index.get(&file,"b").is_err());
        assert!(index.all(&file).is_err());
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&[data[0]^0xff])?;
        assert!(index.get(&file,"a").is_err());
        file.seek(SeekFrom::End(-1))?;
        file.write_all(&[data.last().unwrap()^0x40])?;
        assert!(Index::open(&file,0,data.len()).is_err());
        assert!(Index::open(&file,0,data.len()+1).is_err());
        assert!(Index::open(&file,u64::MAX,data.len()).is_err());
        Ok(())
    }

    #[test]
    fn invalid_order_is_rejected_and_empty_directory_is_valid() -> Result<()> {
        assert!(encode(vec![("a".into(),vec![]),("a".into(),vec![])]).is_err());
        assert!(encode(vec![("b".into(),vec![]),("a".into(),vec![])]).is_err());
        assert!(encode(vec![("".into(),vec![])]).is_err());
        assert!(encode(vec![("x".repeat(MAX_TERM+1),vec![])]).is_err());
        let data = encode(vec![])?;
        let mut file = tempfile::tempfile()?;
        file.write_all(&data)?;
        let index = Index::open(&file,0,data.len())?;
        assert!(index.all(&file)?.is_empty());
        assert_eq!(index.get(&file,"a")?,None);
        Ok(())
    }
}
