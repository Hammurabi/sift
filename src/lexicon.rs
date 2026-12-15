//! Immutable term pages. SQLite seeks directly to the first upper fence
//! greater than or equal to a requested term. Within that page, adjacent
//! UTF-8 keys share a byte prefix, even if it ends inside a Unicode scalar.
//!
//! Version 1 stores [magic, mode, payload, BLAKE3-128]. The payload groups
//! posting bytes, key suffixes and integer descriptors into separate streams
//! for Zstd, followed by an eight-byte directory. Giant lists stand alone.
//! Each page is independent of both its predecessor and the document store.
use anyhow::{ensure, Context, Result};
use rusqlite::{params, CachedStatement, Connection};
use std::{borrow::Cow, cell::RefCell, collections::{HashMap, VecDeque}, rc::Rc};

#[path = "offsets.rs"]
mod offsets;

const MAGIC: &[u8; 3] = b"SL\x01";
const HEADER: usize = 4;
const FOOTER: usize = 8;
const TAG: usize = 16;
const MAX_TERMS: usize = 1024;
// SQLite can stop 32 KiB into a UTF-8 scalar. Leave room to complete it.
const MAX_KEY: usize = 32_771;
const MAX_KEYS: usize = 64 * 1024;
const MAX_LIST: usize = 128 * 1024 * 1024;
const MAX_RAW: usize = MAX_LIST + MAX_KEY + 32;
const MAX_DF: u32 = 65_536;
const MAX_PAGE: usize = 16 * 1024;
const TARGET: usize = 3 * 4092 + 704;
const ZSTD_LIMIT: usize = 1024 * 1024;
const EXTERNAL: u8 = 2;

// A default 4 KiB SQLite overflow page carries 4,092 bytes. An index leaf
// cell also holds part of a large record locally. Aim near that floor with
// headroom for the fence term, SQLite record header and variation in Zstd's
// ratio. A poor prediction only changes packing density, never correctness.
fn next_target(raw: usize, stored: usize, count: usize) -> usize {
    let capacity = MAX_PAGE.min(raw * MAX_TERMS / count) * stored / raw;
    let pages = (capacity.saturating_sub(420) / 4092).clamp(1, 3);
    let goal = pages * 4092 + if stored == raw { 704 } else { 395 };
    MAX_PAGE.min(goal * raw / stored)
}

fn put(mut n: u32, dst: &mut Vec<u8>) {
    while n >= 128 {
        dst.push(n as u8 | 128);
        n >>= 7;
    }
    dst.push(n as u8);
}

fn take(src: &mut &[u8]) -> Result<u32> {
    let mut n = 0;
    for shift in (0..=28).step_by(7) {
        let (&b, rest) = src.split_first().context("truncated term integer")?;
        *src = rest;
        ensure!(shift < 28 || b <= 15, "term integer overflow");
        n |= u32::from(b & 127) << shift;
        if b < 128 {
            ensure!(shift == 0 || b != 0, "noncanonical term integer");
            return Ok(n);
        }
    }
    anyhow::bail!("invalid term integer")
}

type StoredPage = (String, Vec<u8>, Option<Vec<u8>>);

// The primary page stores a digest of its external page inside its own
// authenticated frame. A frequency-only read needs just the primary row.
fn split_page(
    postings: &[u8], term: &str, df: u32, compressor: &mut zstd::bulk::Compressor<'_>,
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    if postings.len() <= MAX_PAGE || postings.len() > offsets::MAX || term.len() > 512 {
        return Ok(None);
    }
    let Some(split) = crate::posting::streams::split_at(postings)? else { return Ok(None) };
    let Some(positions) = offsets::encode(&postings[split..], compressor)? else { return Ok(None) };
    if positions.len() < 4096 { return Ok(None); }
    let mut payload = postings[..split].to_vec();
    payload.extend_from_slice(term.as_bytes());
    let base = payload.len();
    payload.push(term.len().min(15) as u8);
    if term.len() >= 15 { put((term.len()-15) as u32, &mut payload); }
    put(((split as u32-1)<<1) | u32::from(df!=1), &mut payload);
    if df != 1 { put(df-2, &mut payload); }
    let meta = (payload.len()-base) as u16;
    payload.extend_from_slice(&1u16.to_le_bytes());
    payload.extend_from_slice(&meta.to_le_bytes());
    payload.extend_from_slice(&(term.len() as u32).to_le_bytes());
    let mut mode = EXTERNAL;
    if (192..=ZSTD_LIMIT).contains(&payload.len()) {
        let compressed = compressor.compress(&payload)?;
        if compressed.len() + payload.len()/64 < payload.len() {
            mode |= 1;
            payload = compressed;
        }
    }
    let mut primary = Vec::with_capacity(HEADER + TAG*2 + payload.len());
    primary.extend_from_slice(MAGIC);
    primary.push(mode);
    primary.extend_from_slice(&blake3::hash(&positions).as_bytes()[..TAG]);
    primary.extend_from_slice(&payload);
    Ok(Some((primary, positions)))
}

pub(crate) struct Builder<'a> {
    db: &'a Connection,
    insert: CachedStatement<'a>,
    buffered: Option<Vec<StoredPage>>,
    seg: i64,
    compressor: zstd::bulk::Compressor<'static>,
    data: Vec<u8>,
    suffixes: Vec<u8>,
    meta: Vec<u8>,
    count: usize,
    target: usize,
    key_bytes: usize,
    last: String,
    last_df: u32,
}

impl<'a> Builder<'a> {
    pub(crate) fn new(db: &'a Connection, seg: i64) -> Result<Self> {
        let mut data = Vec::with_capacity(MAX_PAGE + TAG);
        data.extend_from_slice(MAGIC);
        data.push(0);
        Ok(Self {
            db,
            buffered: None,
            insert: db.prepare_cached("INSERT INTO packed_blocks(seg,last,data) VALUES(?,?,?)")?,
            seg,
            compressor: zstd::bulk::Compressor::new(3)?,
            data,
            suffixes: Vec::new(),
            meta: Vec::new(),
            count: 0,
            target: TARGET,
            key_bytes: 0,
            last: String::new(),
            last_df: 0,
        })
    }

    pub(crate) fn push(&mut self, term: &str, df: u32, postings: &[u8]) -> Result<()> {
        ensure!(!term.is_empty() && term.len() <= MAX_KEY && !term.contains('\0'),
            "invalid dictionary term");
        ensure!(term > self.last.as_str(), "terms out of order");
        ensure!((1..=MAX_DF).contains(&df) && (1..=MAX_LIST).contains(&postings.len()),
            "invalid posting list");
        // Reserve a worst-case integer descriptor. Split before a large
        // term so point reads of adjacent rare words never pull it in.
        let size = self.data.len() + self.meta.len() + self.suffixes.len() + FOOTER;
        if self.count > 0 && (self.count == MAX_TERMS || self.key_bytes + term.len() > MAX_KEYS
            || size + term.len() + postings.len() + 16 > self.target)
        {
            self.flush()?;
        }
        let shared = if self.count == 0 { 0 } else {
            term.bytes().zip(self.last.bytes()).take_while(|(a,b)| a == b).count()
        };
        let suffix = term.len() - shared;
        self.meta.push(((shared.min(15) << 4) | suffix.min(15)) as u8);
        for n in [shared, suffix] {
            if n >= 15 { put((n - 15) as u32, &mut self.meta); }
        }
        // The low bit avoids a separate frequency byte for a singleton.
        put(((postings.len() as u32 - 1) << 1) | u32::from(df != 1), &mut self.meta);
        if df != 1 { put(df - 2, &mut self.meta); }
        self.suffixes.extend_from_slice(&term.as_bytes()[shared..]);
        self.data.extend_from_slice(postings);
        self.last.clear();
        self.last.push_str(term);
        self.last_df = df;
        self.key_bytes += term.len();
        self.count += 1;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.count == 0 { return Ok(()); }
        let split = if self.count == 1 {
            split_page(&self.data[HEADER..], &self.last, self.last_df, &mut self.compressor)?
        } else { None };
        self.data.extend_from_slice(&self.suffixes);
        self.data.extend_from_slice(&self.meta);
        self.data.extend_from_slice(&(self.count as u16).to_le_bytes());
        self.data.extend_from_slice(&(self.meta.len() as u16).to_le_bytes());
        self.data.extend_from_slice(&(self.suffixes.len() as u32).to_le_bytes());
        let raw_len = self.data.len() - HEADER;
        if (192..=ZSTD_LIMIT).contains(&raw_len) {
            let compressed = self.compressor.compress(&self.data[HEADER..])?;
            if compressed.len() + raw_len / 64 < raw_len {
                self.data.truncate(HEADER);
                self.data[3] = 1;
                self.data.extend_from_slice(&compressed);
            }
        }
        if self.count > 1 {
            self.target = next_target(raw_len, self.data.len() - HEADER, self.count);
        }
        let mut external = None;
        if let Some((primary, positions)) = split {
            // Charge for both frames and the second cell. Split only if
            // the read saves at least one page and growth stays under 1%.
            if primary.len() + 4096 < self.data.len() &&
                primary.len() + positions.len() + self.last.len() + 32
                    <= self.data.len() + self.data.len()/100
            {
                self.data = primary;
                external = Some(positions);
            }
        }
        let tag = blake3::hash(&self.data);
        self.data.extend_from_slice(&tag.as_bytes()[..TAG]);
        if let Some(pages) = &mut self.buffered {
            pages.push((self.last.clone(), self.data.clone(), external));
        } else {
            self.insert.execute(params![self.seg, &self.last, &self.data])?;
            if let Some(bytes) = external {
                insert_offsets(self.db, self.seg, &self.last, &bytes)?;
            }
        }
        self.data.truncate(HEADER);
        self.data[3] = 0;
        if self.data.capacity() > 4 * MAX_PAGE { self.data.shrink_to(MAX_PAGE + TAG); }
        self.meta.clear();
        self.suffixes.clear();
        self.count = 0;
        self.key_bytes = 0;
        Ok(())
    }

    // Compare complete page streams, including front coding, page tags and
    // Zstandard. Counting integer-code bits alone can prefer a larger index.
    pub(crate) fn buffer(&mut self) { self.buffered = Some(Vec::new()); }

    pub(crate) fn footprint(&mut self) -> Result<usize> {
        self.flush()?;
        let pages = self.buffered.as_ref().context("unbuffered index trial")?;
        Ok(pages.iter().map(|(k, v, positions)| k.len() + v.len() + 20 +
            positions.as_ref().map_or(0, |p| k.len() + p.len() + 32)).sum())
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        self.flush()?;
        if let Some(pages) = self.buffered {
            for (key, data, positions) in pages {
                self.insert.execute(params![self.seg, &key, data])?;
                if let Some(bytes) = positions {
                    insert_offsets(self.db, self.seg, &key, &bytes)?;
                }
            }
        }
        Ok(())
    }
}

fn insert_offsets(db: &Connection, seg: i64, key: &str, bytes: &[u8]) -> Result<()> {
    db.prepare_cached("INSERT INTO packed_offsets(seg,last,data) VALUES(?,?,?)")?
        .execute(params![seg,key,bytes])?;
    Ok(())
}

struct Entry {
    start: u32,
    end: u32,
    df: u32,
    list_end: u32,
}

struct Page<'a> {
    raw: Cow<'a, [u8]>,
    keys: String,
    entries: Vec<Entry>,
}

fn verify(data: &[u8]) -> Result<blake3::Hash> {
    ensure!((HEADER + TAG + 1..=HEADER + MAX_RAW + TAG).contains(&data.len())
        && data.starts_with(MAGIC), "unknown or oversized term page");
    let (frame, tag) = data.split_at(data.len() - TAG);
    let hash = blake3::hash(frame);
    ensure!(&hash.as_bytes()[..TAG] == tag, "term page checksum mismatch");
    ensure!(data[3] <= 3 && (data[3]&EXTERNAL == 0 || frame.len() > HEADER+TAG),
        "unknown or truncated term page mode");
    Ok(hash)
}

// A weighted clock protects repeatedly accessed, expensive-to-rebuild
// pages from one-use scans. Charge actual allocations plus a conservative
// allowance for the two container entries, Rc and allocator slack.
struct Cached {
    page: Rc<Page<'static>>,
    charge: usize,
    priority: u8,
    credit: u8,
}

#[derive(Default)]
struct Reader {
    decoder: Option<zstd::bulk::Decompressor<'static>>,
    hot: HashMap<[u8; 32], Cached>,
    ring: VecDeque<[u8; 32]>,
    used: usize,
}

impl Reader {
    fn get(&mut self, hash: &blake3::Hash) -> Option<Rc<Page<'static>>> {
        let entry = self.hot.get_mut(hash.as_bytes())?;
        entry.credit = (entry.credit + entry.priority).min(8);
        Some(Rc::clone(&entry.page))
    }

    fn admit(&mut self, hash: blake3::Hash, page: Page<'_>, compressed: bool, budget: usize) {
        if page.raw.len() > ZSTD_LIMIT || self.hot.contains_key(hash.as_bytes()) { return; }
        let bytes = match &page.raw {
            Cow::Owned(v) => v.capacity(),
            Cow::Borrowed(v) => v.len(),
        };
        let charge = bytes + page.keys.capacity() +
            page.entries.capacity()*std::mem::size_of::<Entry>() + 512;
        if charge > budget / 4 { return; }
        while self.used + charge > budget || self.hot.len() >= 8192 {
            let Some(key) = self.ring.pop_front() else { return };
            let entry = self.hot.get_mut(&key).unwrap();
            if entry.credit > 0 {
                entry.credit -= 1;
                self.ring.push_back(key);
            } else {
                self.used -= self.hot.remove(&key).unwrap().charge;
            }
        }
        let priority = 1 + u8::from(compressed) +
            u8::from(page.entries.len() * 64 > charge);
        let page = Rc::new(Page {
            raw: Cow::Owned(page.raw.into_owned()), keys: page.keys, entries: page.entries,
        });
        self.hot.insert(*hash.as_bytes(), Cached {page, charge, priority, credit: 0});
        self.ring.push_back(*hash.as_bytes());
        self.used += charge;
    }
}

thread_local! {
    static READER: RefCell<Reader> = RefCell::new(Reader::default());
}

fn unpack(data: &[u8]) -> Result<Cow<'_, [u8]>> {
    let start = HEADER + if data[3]&EXTERNAL != 0 { TAG } else { 0 };
    let body = &data[start..data.len()-TAG];
    match data[3] & !EXTERNAL {
        0 => Ok(Cow::Borrowed(body)),
        1 => {
            let n = zstd::zstd_safe::get_frame_content_size(body).ok().flatten()
                .context("missing term frame size")?;
            ensure!(n <= ZSTD_LIMIT as u64, "oversized term frame");
            let bytes = READER.with(|cell| -> Result<Vec<u8>> {
                let mut r = cell.borrow_mut();
                if r.decoder.is_none() { r.decoder = Some(zstd::bulk::Decompressor::new()?); }
                Ok(r.decoder.as_mut().unwrap().decompress(body, n as usize)?)
            })?;
            ensure!(bytes.len() == n as usize, "inconsistent term frame");
            Ok(Cow::Owned(bytes))
        }
        _ => anyhow::bail!("unknown term page mode"),
    }
}

// The caller first verifies the frame digest. All stream lengths and entry
// boundaries are checked before an entry can be returned to a visitor.
fn decode(data: &[u8]) -> Result<Page<'_>> {
    let raw = unpack(data)?;
    ensure!(raw.len() >= FOOTER, "short term page");
    let (streams, footer) = raw.split_at(raw.len() - FOOTER);
    let count = u16::from_le_bytes(footer[0..2].try_into()?) as usize;
    let meta_bytes = u16::from_le_bytes(footer[2..4].try_into()?) as usize;
    let suffix_bytes = u32::from_le_bytes(footer[4..8].try_into()?) as usize;
    ensure!((1..=MAX_TERMS).contains(&count) && suffix_bytes <= MAX_KEYS
        && (count == 1 || raw.len() <= MAX_PAGE), "invalid term page size");
    let split = streams.len().checked_sub(meta_bytes).context("short term descriptors")?;
    let (payload, mut meta) = streams.split_at(split);
    let list_bytes = payload.len().checked_sub(suffix_bytes).context("short term suffixes")?;
    let mut suffixes = &payload[list_bytes..];
    let mut entries = Vec::with_capacity(count);
    let mut words = Vec::with_capacity(suffix_bytes);
    let mut last_len = 0;
    let mut list_end = 0;
    for _ in 0..count {
        let (&head, rest) = meta.split_first().context("missing term descriptor")?;
        meta = rest;
        let mut lengths = [usize::from(head >> 4), usize::from(head & 15)];
        for n in &mut lengths {
            if *n == 15 {
                let delta = take(&mut meta)? as usize;
                ensure!(delta <= MAX_KEY - 15, "overlong dictionary term");
                *n += delta;
            }
        }
        let [shared, suffix] = lengths;
        let start = words.len();
        ensure!(shared <= last_len && suffix > 0 && suffix <= suffixes.len()
            && shared + suffix <= MAX_KEY && start + shared + suffix <= MAX_KEYS,
            "invalid front-coded term");
        let prev = start - last_len;
        words.extend_from_within(prev..prev + shared);
        words.extend_from_slice(&suffixes[..suffix]);
        suffixes = &suffixes[suffix..];
        ensure!(words[prev..start] < words[start..], "unordered term page");
        last_len = shared + suffix;
        let code = take(&mut meta)?;
        let df = if code & 1 == 0 {
            1
        } else {
            take(&mut meta)?.checked_add(2).context("frequency overflow")?
        };
        let len = (code >> 1) as usize + 1;
        ensure!(df <= MAX_DF && len <= MAX_LIST && len <= list_bytes - list_end,
            "invalid posting span");
        list_end += len;
        entries.push(Entry {
            start: start as u32, end: words.len() as u32, df, list_end: list_end as u32,
        });
    }
    ensure!(meta.is_empty() && suffixes.is_empty() && list_end == list_bytes,
        "trailing term page data");
    if data[3]&EXTERNAL != 0 {
        ensure!(count == 1 &&
            crate::posting::streams::split_at(&raw[..list_bytes])? == Some(list_bytes),
            "invalid position reference");
    }
    let keys = String::from_utf8(words)?;
    ensure!(!keys.contains('\0') && entries.iter().all(|e| keys.is_char_boundary(e.end as usize)),
        "invalid term boundaries");
    Ok(Page { raw, keys, entries })
}

impl Page<'_> {
    fn key(&self, e: &Entry) -> &str {
        &self.keys[e.start as usize..e.end as usize]
    }

    fn list(&self, i: usize) -> &[u8] {
        let start = if i == 0 { 0 } else { self.entries[i - 1].list_end };
        &self.raw[start as usize..self.entries[i].list_end as usize]
    }

    fn check_last(&self, last: &str) -> Result<()> {
        ensure!(self.key(self.entries.last().unwrap()) == last, "term page fence mismatch");
        Ok(())
    }

    fn visit(&self, term: &str, prefix: bool,
             visit: &mut impl FnMut(&str, u32, &[u8]) -> Result<bool>) -> Result<bool> {
        let first = self.entries.partition_point(|e| self.key(e) < term);
        for i in first..self.entries.len() {
            let e = &self.entries[i];
            let key = self.key(e);
            if !(key == term || prefix && key.starts_with(term)) { return Ok(false); }
            if !visit(key, e.df, self.list(i))? || !prefix { return Ok(false); }
        }
        Ok(prefix)
    }
}

fn restore(db: &Connection, seg: i64, term: &str, primary: &[u8], impact: &[u8])
    -> Result<Vec<u8>>
{
    let mut query = db.prepare_cached("SELECT data FROM packed_offsets WHERE seg=? AND last=?")?;
    let mut rows = query.query(params![seg,term])?;
    let bytes = rows.next()?.context("missing position page")?.get_ref(0)?.as_blob()?;
    let positions = offsets::decode(bytes, &primary[HEADER..HEADER+TAG])?;
    ensure!(impact.len()+positions.len() <= MAX_LIST, "oversized restored posting");
    let mut result = Vec::with_capacity(impact.len()+positions.len());
    result.extend_from_slice(impact);
    result.extend_from_slice(&positions);
    Ok(result)
}

// Used for bounded streaming merges. Compaction and phrase checks need
// complete coordinate streams, including physically separated offsets.
pub(crate) fn block_full(db: &Connection, seg: i64, data: &[u8], last: &str)
    -> Result<Vec<(String, u32, Vec<u8>)>>
{
    verify(data)?;
    let page = decode(data)?;
    page.check_last(last)?;
    if data[3]&EXTERNAL != 0 {
        let full = restore(db, seg, last, data, page.list(0))?;
        return Ok(vec![(last.to_owned(), page.entries[0].df, full)]);
    }
    Ok(page.entries.iter().enumerate().map(|(i, e)|
        (page.key(e).to_owned(), e.df, page.list(i).to_vec())).collect())
}

pub(crate) fn lookup(db: &Connection, seg: i64, term: &str, prefix: bool,
                     visit: impl FnMut(&str, u32, &[u8]) -> Result<bool>) -> Result<()> {
    read::<true>(db, seg, term, prefix, visit)
}

pub(crate) fn lookup_impacts(db: &Connection, seg: i64, term: &str, prefix: bool,
                             mut visit: impl FnMut(&str, u32, &[u8]) -> Result<bool>) -> Result<()> {
    if prefix { return read::<false>(db, seg, term, true, visit); }
    if let Some(hit) = crate::segments::lookup(db, seg, term) {
        visit(term, hit.df, &hit.data)?;
        return Ok(());
    }
    read::<false>(db, seg, term, false, |key, df, list| {
        let more = visit(key, df, list)?;
        crate::segments::admit(db, seg, key, df, list)?;
        Ok(more)
    })
}

/// Stream verified primary lists to the optional scoring index. External
/// position pages remain exclusively in the primary store.
pub(crate) fn visit_scoring(data: &[u8], last: &str,
        mut emit: impl FnMut(&str, u32, &[u8]) -> Result<()>) -> Result<()> {
    verify(data)?;
    let page = decode(data)?;
    page.check_last(last)?;
    for (i, e) in page.entries.iter().enumerate() {
        emit(page.key(e), e.df, page.list(i))?;
    }
    Ok(())
}

fn read<const POSITIONS: bool>(db: &Connection, seg: i64, term: &str, prefix: bool,
                             mut visit: impl FnMut(&str, u32, &[u8]) -> Result<bool>) -> Result<()> {
    let mut stmt = db.prepare_cached(
        "SELECT last,data FROM packed_blocks WHERE seg=? AND last>=? ORDER BY last"
    )?;
    let mut rows = stmt.query(params![seg, term])?;
    let mut prev = String::new();
    while let Some(row) = rows.next()? {
        let last = row.get_ref(0)?.as_str()?;
        let data = row.get_ref(1)?.as_blob()?;
        // Recompute from SQLite's actual bytes, even on a cache hit. Segment
        // IDs and fence keys can be reused after rollback or across stores.
        let hash = verify(data)?;
        let mut emit = |key: &str, df: u32, list: &[u8]| {
            if POSITIONS && data[3]&EXTERNAL != 0 {
                let full = restore(db, seg, key, data, list)?;
                visit(key, df, &full)
            } else {
                visit(key, df, list)
            }
        };
        let cached = if prefix { None } else {
            READER.with(|cell| cell.borrow_mut().get(&hash))
        };
        if let Some(page) = cached {
            page.check_last(last)?;
            page.visit(term, false, &mut emit)?;
            break;
        }
        let page = decode(data)?;
        page.check_last(last)?;
        ensure!(page.key(&page.entries[0]) > prev.as_str(), "overlapping term pages");
        let more = page.visit(term, prefix, &mut emit)?;
        if !prefix {
            READER.with(|cell| cell.borrow_mut().admit(hash, page, data[3]&1 != 0,
                crate::segments::dictionary_bytes()));
        }
        if !more || !last.starts_with(term) { break; }
        prev.clear();
        prev.push_str(last);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE packed_blocks(seg INTEGER NOT NULL, last TEXT NOT NULL,
             data BLOB NOT NULL, PRIMARY KEY(seg,last)) WITHOUT ROWID;",
        )?;
        Ok(db)
    }

    type Row = (String, u32, Vec<u8>);

    #[test]
    fn predicted_size_accounts_for_frequency_and_compressibility() {
        assert_eq!(next_target(12_400, 12_400, 15), TARGET);
        assert_eq!(next_target(12_400, 6200, 50), (4092 + 395) * 2);
        assert_eq!(next_target(8192, 1024, 1024), MAX_PAGE);
        assert_eq!(next_target(6000, 6000, 1024), 4092 + 704);
    }

    #[test]
    fn clock_reuses_expensive_pages_within_budget() {
        let mut reader = Reader::default();
        let budget = 4096;
        let mut first = None;
        for i in 0..9u32 {
            let hash = blake3::hash(&i.to_le_bytes());
            let page = Page {
                raw: Cow::Owned(vec![0; 256]),
                keys: String::from("a"),
                entries: vec![Entry {start:0, end:1, df:1, list_end:256}],
            };
            reader.admit(hash, page, true, budget);
            if i == 0 { first = Some(hash); }
            assert!(reader.get(first.as_ref().unwrap()).is_some());
            assert!(reader.used <= budget);
            assert_eq!(reader.ring.len(), reader.hot.len());
        }
        assert!(reader.hot.len() < 9);
    }

    #[test]
    fn cold_offsets_are_verified_only_on_position_reads() -> Result<()> {
        use crate::posting::{self, Posting};
        let db = database()?;
        db.execute_batch("CREATE TABLE packed_offsets(
            seg INTEGER, last TEXT, data BLOB, PRIMARY KEY(seg,last)) WITHOUT ROWID")?;
        let n = 8192;
        let mut x = 73u32;
        let posts = (0..n).map(|doc| {
            let mut last = 0;
            let positions = (0..8).map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                last += (x >> 24) + 1;
                last
            }).collect();
            Posting {doc: doc as u32, positions}
        }).collect::<Vec<_>>();
        let list = posting::encode_ordered(&posts, &vec![4096; n])?;
        let mut builder = Builder::new(&db, 7)?;
        builder.buffer();
        builder.push("word", n as u32, &list)?;
        let estimate = builder.footprint()?;
        assert!(!db.prepare("SELECT 1 FROM packed_offsets")?.exists([])?);
        builder.finish()?;
        let raw: Vec<u8> = db.query_row("SELECT data FROM packed_blocks", [], |r|r.get(0))?;
        let cost: i64 = db.query_row("SELECT length(data) FROM packed_offsets", [], |r|r.get(0))?;
        assert!(raw.len() < list.len()/2 && estimate > raw.len()+cost as usize);
        assert_eq!(block_full(&db, 7, &raw, "word")?[0].2, list);
        assert_eq!(read(&db, 7, "wo", true)?[0].2, list);
        let full = read(&db, 7, "word", false)?;
        assert_eq!(posting::decode(&full[0].2, n)?, posts);
        db.execute("UPDATE packed_offsets SET data=zeroblob(length(data))", [])?;
        let mut count = 0;
        lookup_impacts(&db, 7, "word", false, |_, df, bytes| {
            assert_eq!(df, n as u32);
            let rows = posting::frequencies(bytes, n, None)?;
            count = rows.len();
            assert!(rows.iter().all(|(_, tf)| *tf == 40));
            Ok(false)
        })?;
        assert_eq!(count, n);
        assert!(read(&db, 7, "word", false).is_err());
        assert!(block_full(&db, 7, &raw, "word").is_err());
        db.execute("DELETE FROM packed_offsets", [])?;
        assert!(read(&db, 7, "word", false).is_err());
        Ok(())
    }

    fn read(db: &Connection, seg: i64, query: &str, prefix: bool) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        lookup(db, seg, query, prefix, |term, df, data| {
            rows.push((term.to_owned(), df, data.to_vec()));
            Ok(true)
        })?;
        Ok(rows)
    }

    #[test]
    fn random_lists_match_sorted_reference_across_fences() -> Result<()> {
        let db = database()?;
        let mut builder = Builder::new(&db, 1)?;
        let rows: Vec<_> = (0..4500_u32).map(|i| {
            let seed = blake3::hash(&i.to_le_bytes());
            let len = 1 + usize::from(seed.as_bytes()[0] % 32);
            let data = seed.as_bytes()[..len].to_vec();
            let df = if i % 7 == 0 { 1 + i * 13 } else { 1 };
            (format!("science-volume-{i:04}"), df, data)
        }).collect();
        for (term, df, data) in &rows { builder.push(term, *df, data)?; }
        builder.finish()?;
        assert_eq!(read(&db, 1, "", true)?, rows);
        assert_eq!(read(&db, 1, "science-volume-1", true)?, rows[1000..2000]);
        assert!(read(&db, 1, "science", false)?.is_empty());
        assert!(read(&db, 1, "z", true)?.is_empty());
        assert!(read(&db, 2, "", true)?.is_empty());
        for i in (0..rows.len()).step_by(47) {
            assert_eq!(read(&db, 1, &rows[i].0, false)?, rows[i..=i]);
            let between = format!("{}x", rows[i].0);
            assert!(read(&db, 1, &between, false)?.is_empty());
        }
        let mut visited = 0;
        lookup(&db, 1, "science-", true, |term, df, bytes| {
            let nested = read(&db, 1, term, false)?;
            assert_eq!(nested[0].1, df);
            assert_eq!(nested[0].2, bytes);
            visited += 1;
            Ok(visited < 5)
        })?;
        assert_eq!(visited, 5);
        let mut query = db.prepare("SELECT last,data FROM packed_blocks ORDER BY seg,last")?;
        let mut stream = query.query([])?;
        let mut all = Vec::new();
        let mut pages = 0;
        while let Some(row) = stream.next()? {
            let key = row.get_ref(0)?.as_str()?;
            let data = row.get_ref(1)?.as_blob()?;
            assert_eq!(read(&db, 1, key, false)?[0].0, key);
            all.extend(block_full(&db, 1, data, key)?);
            pages += 1;
        }
        assert!(pages > 1);
        assert_eq!(all, rows);
        Ok(())
    }

    #[test]
    fn byte_prefixes_mid_scalar_and_oversize_singletons_roundtrip() -> Result<()> {
        let db = database()?;
        let mut builder = Builder::new(&db, 8)?;
        let mut rows = vec![
            ("éclair".into(), 1, vec![2]),
            ("école".into(), 2, vec![1, 2]),
            ("ê".into(), 3, vec![1, 2, 3]),
            ("الطاقة".into(), 1, vec![4]),
            ("العلم".into(), MAX_DF, vec![0; 33_000]),
            ("文".into(), 4, vec![7]),
            ("🌞".repeat(MAX_KEY / 4), 10, vec![2, 3]),
        ];
        rows.sort();
        for (term, df, data) in &rows { builder.push(term, *df, data)?; }
        builder.finish()?;
        assert_eq!(read(&db, 8, "", true)?, rows);
        assert_eq!(read(&db, 8, "é", true)?.len(), 2);
        assert_eq!(read(&db, 8, "ال", true)?.len(), 2);
        assert!(db.prepare("SELECT 1 FROM packed_blocks WHERE hex(substr(data,4,1))='01'")?
            .exists([])?);
        let mut empty = Builder::new(&db, 9)?;
        assert!(empty.push("a", 0, &[0]).is_err());
        assert!(empty.push("a", 1, &[]).is_err());
        assert!(empty.push(&"a".repeat(MAX_KEY + 1), 1, &[0]).is_err());
        empty.finish()?;
        assert!(read(&db, 9, "", true)?.is_empty());
        Ok(())
    }

    #[test]
    fn cache_checks_actual_bytes_and_never_aliases_another_store() -> Result<()> {
        let a = database()?;
        let b = database()?;
        for (db, id) in [(&a, 1u8), (&b, 2u8)] {
            let mut builder = Builder::new(db, 1)?;
            builder.push("cat", 1, &[id])?;
            assert!(builder.push("cat", 1, &[3]).is_err());
            assert!(builder.push("ant", 1, &[3]).is_err());
            builder.finish()?;
        }
        for db in [&a, &b, &a] {
            let expected = if std::ptr::eq(db, &a) { 1u8 } else { 2u8 };
            assert_eq!(read(db, 1, "cat", false)?[0].2, [expected]);
        }
        let mut data: Vec<u8> = a.query_row("SELECT data FROM packed_blocks", [], |r| r.get(0))?;
        assert!(block_full(&a, 1, &data, "rat").is_err());
        for n in 0..data.len() { assert!(block_full(&a, 1, &data[..n], "cat").is_err()); }
        data[HEADER] ^= 1;
        a.execute("UPDATE packed_blocks SET data=?", [&data])?;
        assert!(read(&a, 1, "cat", false).is_err());
        // Even a correctly checksummed page must not violate its own lengths.
        let end = data.len() - TAG;
        data[end-4..end].fill(255);
        let hash = blake3::hash(&data[..end]);
        data[end..].copy_from_slice(&hash.as_bytes()[..TAG]);
        assert!(block_full(&a, 1, &data, "cat").is_err());
        let mut large = b"SL\x01\x01".to_vec();
        large.extend(zstd::bulk::compress(&vec![0; ZSTD_LIMIT + 1], 1)?);
        let hash = blake3::hash(&large);
        large.extend_from_slice(&hash.as_bytes()[..TAG]);
        assert!(block_full(&a, 1, &large, "cat").is_err());
        Ok(())
    }
}
