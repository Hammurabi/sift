//! Small independently replaceable display groups. A 128-bit occupancy map
//! gives stable coordinates across holes and withdrawals. The rank of a bit
//! is its record ordinal. Separate gap/extent bytes from the text plane so
//! Zstd can find repeated titles and phrases across document boundaries.
use crate::store::Document;
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

pub(crate) const TAG: u8 = 0xee;
const WIDTH: i64 = 128;
const MAX_GROUP: i64 = (i64::MAX - 1) / WIDTH;
const MAX_RAW: usize = 4 << 20;
const MAX_FRAME: usize = 5 << 20;
const MAX_BODY: usize = 2 << 20;
const HASH: usize = 16;
type Display = (String, String, Vec<(usize, String)>);

fn put(out: &mut Vec<u8>, mut x: usize) {
    while x >= 128 { out.push(x as u8 | 128); x >>= 7; }
    out.push(x as u8);
}

fn take<'a>(src: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    let (a, b) = src.split_at_checked(len).context("truncated display group")?;
    *src = b;
    Ok(a)
}

fn number(src: &mut &[u8], limit: usize) -> Result<usize> {
    let mut x = 0;
    for shift in [0, 7, 14, 21] {
        let c = take(src, 1)?[0];
        x |= ((c & 127) as usize) << shift;
        if c < 128 {
            ensure!(x <= limit, "display operand out of bounds");
            return Ok(x);
        }
    }
    anyhow::bail!("oversized display operand")
}

fn string<'a>(data: &mut &'a [u8], len: usize) -> Result<&'a str> {
    Ok(std::str::from_utf8(take(data, len)?)?)
}

// Visiting an entry without an output validates all UTF-8 ranges without
// allocating per-field strings. Proof gaps are relative to the prior end.
fn visit(meta: &mut &[u8], data: &mut &[u8], mut out: Option<&mut Display>) -> Result<()> {
    let title = string(data, number(meta, 1024)?)?;
    let display = string(data, number(meta, 64)?)?;
    if let Some(row) = out.as_deref_mut() {
        row.0.push_str(title);
        row.1.push_str(display);
    }
    let mut end = 0;
    for _ in 0..number(meta, 512)? {
        let start = end + number(meta, MAX_BODY)?;
        let len = number(meta, MAX_BODY)?;
        end = start + len;
        ensure!(len > 0 && end <= MAX_BODY, "invalid proof interval");
        let text = string(data, len)?;
        if let Some(row) = out.as_deref_mut() { row.2.push((start, text.to_owned())); }
    }
    Ok(())
}

fn frame(group: i64, mask: u128, meta: &[u8], data: &[u8], level: i32) -> Result<Vec<u8>> {
    ensure!(mask != 0 && 29 + meta.len() + data.len() <= MAX_RAW, "invalid display extent");
    let mut raw = vec![1];
    raw.extend_from_slice(&group.to_le_bytes());
    raw.extend_from_slice(&mask.to_le_bytes());
    raw.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    raw.extend_from_slice(meta);
    raw.extend_from_slice(data);
    let mut encoded = zstd::bulk::compress(&raw, level)?;
    let hash = blake3::hash(&encoded);
    encoded.extend_from_slice(&hash.as_bytes()[..HASH]);
    Ok(encoded)
}

struct Leaf {
    group: i64,
    mask: u128,
    raw: Vec<u8>,
    // Absolute byte starts in each plane. A sentinel follows the last row.
    starts: Vec<(usize, usize)>,
}

impl Leaf {
    fn decode(encoded: &[u8]) -> Result<Self> {
        ensure!((HASH+1..=MAX_FRAME).contains(&encoded.len()), "invalid display frame size");
        let (body, tag) = encoded.split_at(encoded.len() - HASH);
        ensure!(blake3::hash(body).as_bytes()[..HASH] == *tag, "display checksum mismatch");
        ensure!(zstd::zstd_safe::find_frame_compressed_size(body).ok() == Some(body.len()),
                "invalid display frame");
        let len = zstd::zstd_safe::get_frame_content_size(body).ok().flatten()
            .filter(|&n| n <= MAX_RAW as u64).context("invalid display group size")?;
        let raw = zstd::bulk::decompress(body, len as usize)?;
        let mut data = raw.as_slice();
        ensure!(take(&mut data, 1)? == [1], "unknown display version");
        let group = i64::from_le_bytes(take(&mut data, 8)?.try_into()?);
        let mask = u128::from_le_bytes(take(&mut data, 16)?.try_into()?);
        ensure!((0..=MAX_GROUP).contains(&group) && mask != 0 &&
                (group != MAX_GROUP || mask >> 127 == 0), "invalid display coordinates");
        let n = u32::from_le_bytes(take(&mut data, 4)?.try_into()?) as usize;
        let mut meta = take(&mut data, n)?;
        let mut starts = Vec::with_capacity(mask.count_ones() as usize + 1);
        starts.push((29, 29+n));
        for _ in 0..mask.count_ones() {
            visit(&mut meta, &mut data, None)?;
            starts.push((29+n-meta.len(), raw.len()-data.len()));
        }
        ensure!(meta.is_empty() && data.is_empty(), "trailing display data");
        Ok(Self { group, mask, raw, starts })
    }

    fn ids(&self) -> impl Iterator<Item=i64> + '_ {
        (0..WIDTH).filter(move |&i| self.mask & (1u128 << i) != 0)
            .map(move |i| self.group * WIDTH + i + 1)
    }

    fn index(&self, id: i64) -> Result<usize> {
        ensure!(id > 0 && (id-1)/WIDTH == self.group, "wrong display group");
        let bit = 1u128 << ((id-1) % WIDTH);
        ensure!(self.mask & bit != 0, "missing display row");
        Ok((self.mask & (bit-1)).count_ones() as usize)
    }

    fn get(&self, id: i64) -> Result<Display> {
        let (a, b) = self.starts[self.index(id)?];
        let mut row = Display::default();
        visit(&mut &self.raw[a..], &mut &self.raw[b..], Some(&mut row))?;
        Ok(row)
    }

    fn without(&self, id: i64) -> Result<Option<Vec<u8>>> {
        let i = self.index(id)?;
        let mask = self.mask ^ (1u128 << ((id-1) % WIDTH));
        if mask == 0 { return Ok(None); }
        let (a, b) = self.starts[i];
        let (c, d) = self.starts[i+1];
        let split = self.starts[0].1;
        let meta = [&self.raw[29..a], &self.raw[c..split]].concat();
        let data = [&self.raw[split..b], &self.raw[d..]].concat();
        Ok(Some(frame(self.group, mask, &meta, &data, 5)?))
    }
}

pub(crate) fn stage(stage: &Path, ids: &[i64], docs: &[Document],
                    proofs: &[Vec<(usize, String)>]) -> Result<()> {
    ensure!(ids.len() == docs.len() && ids.len() == proofs.len() && ids.len() <= 4096 &&
            ids.iter().all(|&id| id > 0 && (id-1)/4096 == (ids[0]-1)/4096) &&
            ids.windows(2).all(|p| p[0] < p[1]), "invalid display batch");
    let groups = ids.chunk_by(|a, b| (*a-1)/WIDTH == (*b-1)/WIDTH);
    let mut file = BufWriter::new(File::create_new(stage.join(".leaves"))?);
    let count = usize::from(!ids.is_empty()) + ids.windows(2)
        .filter(|pair| (pair[0]-1)/WIDTH != (pair[1]-1)/WIDTH).count();
    file.write_all(&[count as u8])?;
    let mut i = 0;
    for members in groups {
        let group = (members[0]-1)/WIDTH;
        let mut mask = 0u128;
        let mut meta = Vec::new();
        let mut data = Vec::new();
        for &id in members {
            mask |= 1u128 << ((id-1) % WIDTH);
            let d = &docs[i];
            let display = crate::proof19::display(&d.text);
            ensure!(d.title.len() <= 1024 && display.len() <= 64 && proofs[i].len() <= 512,
                    "invalid display fields");
            put(&mut meta, d.title.len());
            put(&mut meta, display.len());
            put(&mut meta, proofs[i].len());
            data.extend_from_slice(d.title.as_bytes());
            data.extend_from_slice(display.as_bytes());
            let mut end = 0;
            for (at, quote) in &proofs[i] {
                ensure!(*at >= end && *at <= MAX_BODY && !quote.is_empty() && quote.len() <= MAX_BODY-*at &&
                        d.text.get(*at..*at+quote.len()) == Some(quote.as_str()), "invalid source proof");
                put(&mut meta, *at-end);
                put(&mut meta, quote.len());
                data.extend_from_slice(quote.as_bytes());
                end = *at + quote.len();
            }
            ensure!(data.len() <= MAX_RAW, "oversized display group");
            i += 1;
        }
        let bytes = frame(group, mask, &meta, &data, 12)?;
        file.write_all(&(bytes.len() as u32).to_le_bytes())?;
        file.write_all(&bytes)?;
    }
    file.flush()?;
    Ok(())
}

// The caller commits the references and group rows in one transaction.
// A group is sealed only once. Never replace a live group on a key collision.
pub(crate) fn install(db: &Connection, stage: &Path) -> Result<Vec<i64>> {
    let mut reader = BufReader::new(File::open(stage.join(".leaves"))?);
    let mut n = [0];
    reader.read_exact(&mut n)?;
    ensure!(n[0] <= 32, "invalid display group count");
    let mut ids = Vec::new();
    let mut insert = db.prepare_cached("INSERT INTO atlas_leaves(id,data) VALUES(?,?)")?;
    for _ in 0..n[0] {
        let mut len = [0; 4];
        reader.read_exact(&mut len)?;
        let size = u32::from_le_bytes(len) as usize;
        ensure!(size <= MAX_FRAME, "oversized staged display frame");
        let mut bytes = vec![0; size];
        reader.read_exact(&mut bytes)?;
        let leaf = Leaf::decode(&bytes)?;
        ids.extend(leaf.ids());
        insert.execute(params![leaf.group, bytes])?;
    }
    ensure!(reader.read(&mut n)? == 0 && ids.windows(2).all(|p| p[0] < p[1]) &&
            ids.iter().all(|&id| (id-1)/4096 == (ids[0]-1)/4096), "invalid staged display groups");
    Ok(ids)
}

struct Cached { data: Box<[u8]>, leaf: Leaf, cost: usize }
thread_local! {
    static HOT: RefCell<VecDeque<Cached>> = const { RefCell::new(VecDeque::new()) };
}

pub(crate) fn load(db: &Connection, id: i64) -> Result<Display> {
    ensure!(id > 0, "invalid display ID");
    let mut query = db.prepare_cached("SELECT data FROM atlas_leaves WHERE id=?")?;
    let mut rows = query.query([(id-1)/WIDTH])?;
    let data = rows.next()?.context("missing display group")?.get_ref(0)?.as_blob()?;
    HOT.with(|slot| {
        let mut hot = slot.borrow_mut();
        if let Some(i) = hot.iter().position(|v| v.data.as_ref() == data) {
            let item = hot.remove(i).unwrap();
            let result = item.leaf.get(id);
            hot.push_front(item);
            return result;
        }
        let leaf = Leaf::decode(data)?;
        let result = leaf.get(id)?;
        let cost = leaf.raw.capacity() + data.len() + leaf.starts.capacity() * std::mem::size_of::<(usize, usize)>() + 256;
        let limit = crate::memory::display_cache();
        if cost <= limit {
            let mut total = hot.iter().map(|v| v.cost).sum::<usize>() + cost;
            while total > limit || hot.len() >= 128 { total -= hot.pop_back().unwrap().cost; }
            hot.push_front(Cached { data: data.into(), leaf, cost });
        }
        Ok(result)
    })
}

pub(crate) fn forget(db: &Connection, url: &str) -> Result<()> {
    let id: Option<i64> = db.prepare_cached(concat!("SELECT id FROM docs WHERE ",
        crate::store::urls::predicate!("?1"), " AND body=x'ee'"))?
        .query_row([url], |r| r.get(0)).optional()?;
    if let Some(id) = id {
        ensure!(id > 0, "invalid display ID");
        let group = (id-1)/WIDTH;
        let bytes: Vec<u8> = db.prepare_cached("SELECT data FROM atlas_leaves WHERE id=?")?
            .query_row([group], |r| r.get(0))?;
        let leaf = Leaf::decode(&bytes)?;
        match leaf.without(id)? {
            Some(data) => db.prepare_cached("UPDATE atlas_leaves SET data=? WHERE id=?")?
                .execute(params![data, group])?,
            None => db.prepare_cached("DELETE FROM atlas_leaves WHERE id=?")?.execute([group])?,
        };
    }
    Ok(())
}

pub(crate) fn check(db: &Connection) -> Result<()> {
    if !db.prepare("SELECT 1 FROM sqlite_schema WHERE name='atlas_leaves' AND type='table'")?.exists([])? {
        ensure!(!db.prepare("SELECT 1 FROM docs WHERE body=x'ee' LIMIT 1")?.exists([])?,
                "missing display table");
        return Ok(());
    }
    let mut docs = db.prepare("SELECT id FROM docs WHERE body=x'ee' ORDER BY id")?;
    let mut ids = docs.query_map([], |r| r.get::<_, i64>(0))?;
    let mut stmt = db.prepare("SELECT id,data FROM atlas_leaves ORDER BY id")?;
    let mut groups = stmt.query([])?;
    while let Some(row) = groups.next()? {
        let leaf = Leaf::decode(row.get_ref(1)?.as_blob()?)?;
        ensure!(leaf.group == row.get::<_,i64>(0)?, "display group key mismatch");
        for id in leaf.ids() {
            ensure!(ids.next().transpose()? == Some(id), "orphan or missing display row");
        }
    }
    ensure!(ids.next().transpose()?.is_none(), "orphan display reference");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holes_withdrawal_and_frame_changes() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE docs(id INTEGER PRIMARY KEY,url TEXT,body BLOB);")?;
        check(&db)?;
        forget(&db, "legacy")?;
        db.execute_batch("CREATE TABLE atlas_leaves(id INTEGER PRIMARY KEY,data BLOB NOT NULL);")?;
        let temp = tempfile::tempdir()?;
        let ids = [1i64, 3, 128, 129, 4096];
        let docs = ids.iter().map(|id| Document {
            title:format!("Title {id}"), text:format!("{}東京 العربية {id}", "coast ".repeat(24)),
            ..Document::default()
        }).collect::<Vec<_>>();
        let proofs = vec![vec![(144usize, "東京".to_string()), (151, "العربية".to_string())]; ids.len()];
        stage(temp.path(), &ids, &docs, &proofs)?;
        assert_eq!(install(&db, temp.path())?, ids);
        for (i, &id) in ids.iter().enumerate() {
            db.execute("INSERT INTO docs VALUES(?,?,x'ee')", params![id,format!("https://test.example/{id}")])?;
            let (title, display, spans) = load(&db, id)?;
            assert_eq!(title, docs[i].title);
            assert_eq!(display, crate::proof19::display(&docs[i].text));
            assert_eq!(spans, proofs[i]);
        }
        check(&db)?;
        assert!(load(&db, 2).is_err());
        for id in [3, 129] {
            forget(&db, &format!("https://test.example/{id}"))?;
            assert!(check(&db).is_err());
            db.execute("DELETE FROM docs WHERE id=?", [id])?;
            check(&db)?;
            assert!(load(&db, id).is_err());
        }
        assert_eq!(load(&db, 128)?.2, proofs[2]);
        db.execute("UPDATE atlas_leaves SET data=zeroblob(length(data)) WHERE id=0", [])?;
        assert!(load(&db, 128).is_err());
        assert!(check(&db).is_err());
        Ok(())
    }

    #[test]
    fn forbid_invalid_proof_offsets_and_truncated_frames() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let doc = Document { text:"café".to_owned(), ..Document::default() };
        assert!(stage(temp.path(), &[1], &[doc], &[vec![(4,"é".to_owned())]]).is_err());
        let encoded = frame(0, 1, &[1,0,0], b"a", 1)?;
        assert_eq!(Leaf::decode(&encoded)?.get(1)?.0, "a");
        for end in 0..encoded.len() {
            assert!(Leaf::decode(&encoded[..end]).is_err());
        }
        Ok(())
    }
}
