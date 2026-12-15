//! One canonical capture for the mutable display, the Atlas compiler and
//! search snippets. The journal stores only the bytes outside the selected
//! display span. Its tag covers the logical record, including metadata, so
//! a metadata-only update still invalidates the relevant document.
use crate::{columns, store::{self, Document}};
use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, Row};
use serde::Deserialize;
use std::collections::BTreeSet;

const SHARED: u8 = 0xd6;
const TAG: usize = 12;
const RAW: u32 = 1 << 31;
const MAX_BODY: usize = 2 << 20;
const MAX_LEGACY: usize = 13 << 20;

fn identity(d: &Document) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    h.update(&d.timestamp.to_le_bytes());
    // SQLite can store -0.0 as an integer.
    let quality = if d.quality == 0.0 { 0.0 } else { d.quality };
    h.update(&quality.to_le_bytes());
    for bytes in [&d.url, &d.title, &d.lang, &d.text] {
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(bytes.as_bytes());
    }
    h.finalize()
}

pub(crate) fn encode(d: &Document, display: &str) -> Result<Vec<u8>> {
    ensure!((1..=MAX_BODY).contains(&d.text.len()), "invalid Atlas source length");
    let mut out = Vec::with_capacity(TAG + 1);
    out.push(SHARED);
    out.extend_from_slice(&identity(d).as_bytes()[..TAG]);
    if d.text == display { return Ok(out); }

    // Zero denotes a publisher summary outside the body. Otherwise the
    // splice position is one-based and measured in UTF-8 bytes.
    let mut joined;
    let (at, rest) = match d.text.find(display).filter(|_| !display.is_empty()) {
        None => (0, d.text.as_str()),
        Some(0) => (1, &d.text[display.len()..]),
        Some(i) => {
            joined = String::with_capacity(d.text.len() - display.len());
            joined.push_str(&d.text[..i]);
            joined.push_str(&d.text[i + display.len()..]);
            (i as u32 + 1, joined.as_str())
        }
    };
    let packed = if rest.len() >= 48 { store::pack(rest)? } else { Vec::new() };
    let (mode, body) = if !packed.is_empty() && packed.len() < rest.len() {
        (at, packed.as_slice())
    } else {
        (at | RAW, rest.as_bytes())
    };
    out.extend_from_slice(&mode.to_le_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

// The writer has already established exact equality by signature. Reuse
// the previous residual without decoding the display or recompressing it.
pub(crate) fn retime(db: &Connection, id: i64, d: &Document) -> Result<Vec<u8>> {
    let mut bytes: Vec<u8> = db.prepare_cached("SELECT payload FROM atlas_feed WHERE id=?")?
        .query_row([id], |r| r.get(0))?;
    if bytes.first() == Some(&SHARED) {
        ensure!(bytes.len() > TAG, "truncated Atlas source");
        bytes[1..=TAG].copy_from_slice(&identity(d).as_bytes()[..TAG]);
        Ok(bytes)
    } else {
        // The v1 journal did not reference display bytes. The column can
        // still be staged in this transaction, so emit an independent body.
        encode(d, "")
    }
}

fn reconstruct(rest: &[u8], display: String) -> Result<String> {
    if rest.is_empty() { return Ok(display); }
    let (word, body) = rest.split_at_checked(4).context("truncated source offset")?;
    let field = u32::from_le_bytes(word.try_into()?);
    ensure!((1..=MAX_BODY).contains(&body.len()), "invalid source extent");
    let mut text = if field & RAW != 0 {
        std::str::from_utf8(body)?.to_owned()
    } else {
        ensure!(zstd::zstd_safe::find_frame_compressed_size(body).ok() == Some(body.len()),
                "invalid Atlas residual");
        store::unpack(body)?
    };
    let pos = (field & !RAW) as usize;
    if pos > 0 {
        ensure!(text.len()+display.len() <= MAX_BODY && text.is_char_boundary(pos-1),
                "invalid Atlas display splice");
        text.insert_str(pos-1, &display);
    }
    Ok(text)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Legacy {
    url: String, title: String, text: String, quality: f64, lang: String, timestamp: i64,
}

fn legacy(bytes: &[u8], d: &Document) -> Result<String> {
    ensure!((1..=14 << 20).contains(&bytes.len()), "invalid Atlas frame length");
    let raw = if bytes.starts_with(&[0x28,0xb5,0x2f,0xfd]) {
        ensure!(zstd::zstd_safe::find_frame_compressed_size(bytes).ok() == Some(bytes.len()),
                "invalid legacy Atlas Zstd frame");
        let size = zstd::zstd_safe::get_frame_content_size(bytes).ok().flatten()
            .filter(|&n| n > 0 && n < MAX_LEGACY as u64).context("invalid Atlas frame size")?;
        zstd::bulk::decompress(bytes, size as usize)?
    } else {
        use flate2::{Decompress, FlushDecompress, Status};
        let mut decoder = Decompress::new(true);
        let mut raw = Vec::with_capacity(MAX_LEGACY);
        let status = decoder.decompress_vec(bytes, &mut raw, FlushDecompress::Finish)?;
        ensure!(status == Status::StreamEnd && decoder.total_in() == bytes.len() as u64,
                "invalid legacy Atlas zlib frame");
        raw
    };
    let row: Legacy = serde_json::from_slice(&raw)?;
    ensure!(row.url == d.url && row.title == d.title && row.timestamp == d.timestamp
            && row.lang == d.lang && (row.quality-d.quality).abs() <= f64::EPSILON,
            "legacy Atlas metadata mismatch");
    Ok(row.text)
}

const SQL: &str = "SELECT d.id,d.url,d.title,d.body,d.timestamp,d.lang,d.quality,d.digest,f.payload
    FROM docs d LEFT JOIN atlas_feed f ON f.id=d.id WHERE d.id BETWEEN ? AND ? ORDER BY d.id";

fn decode(db: &Connection, reader: &mut columns::Reader, row: &Row<'_>, verify: bool)
    -> Result<Document>
{
    let id = row.get(0)?;
    let url: String = row.get(1)?;
    let packed = row.get_ref(3)?.as_blob()?;
    let stored = row.get_ref(2)?.as_str()?;
    let (title, display) = if verify {
        reader.decode(db, id, packed, stored, &url)?
    } else {
        reader.search(db, id, packed, stored, &url)?
    };
    let mut d = Document {
        url, title, timestamp: row.get(4)?, lang: row.get(5)?, quality: row.get(6)?,
        tier: "full".into(), ..Document::default()
    };
    let bytes = row.get_ref(8)?.as_blob().context("missing Atlas source")?;
    if packed == [crate::leaf19::TAG] {
        // The digest belongs to the accepted body. A retained prefix cannot
        // reproduce it. The sealed book authenticates its own kept spans.
        ensure!(bytes.len()==TAG+1 && bytes[0]==SHARED &&
            row.get_ref(7)?.as_blob()?.len()==32, "invalid sealed capture");
        d.text=display;
        d.tier="passage".into();
        return Ok(d);
    }
    let shared = bytes.first() == Some(&SHARED);
    if shared {
        let (header, rest) = bytes.split_at_checked(1+TAG).context("truncated Atlas source")?;
        d.text = reconstruct(rest, display)?;
        ensure!(identity(&d).as_bytes()[..TAG] == header[1..], "Atlas source checksum mismatch");
    } else {
        d.text = legacy(bytes, &d)?;
    }
    ensure!((1..=MAX_BODY).contains(&d.text.len()) && d.timestamp > 0
            && (0.0..=1.0).contains(&d.quality), "invalid Atlas document");
    if verify || !shared {
        let mut h = blake3::Hasher::new();
        for word in d.text.split_whitespace() { h.update(word.as_bytes()).update(&[0]); }
        ensure!(h.finalize().as_bytes() == row.get_ref(7)?.as_blob()?,
                "Atlas body digest mismatch");
    }
    Ok(d)
}

pub(crate) fn load(db: &Connection, id: i64) -> Result<Document> {
    let mut stmt = db.prepare_cached(&store::urls::expand(db, SQL)?)?;
    let mut rows = stmt.query([id, id])?;
    decode(db, &mut columns::Reader::default(),
           rows.next()?.context("withdrawn Atlas document")?, false)
}

// Literal matching can work directly on shared symbols. Older journals
// still use their original full capture on the fallback path.
pub(crate) fn frequencies(db:&Connection,id:i64,atoms:&[crate::matcher::Atom])->Result<(u32,Vec<u32>)> {
    let (tag,url):(Vec<u8>,String)=db.prepare_cached(&store::urls::expand(db,
        "SELECT d.body,d.url FROM docs d WHERE d.id=?")?)?.query_row([id],|r|Ok((r.get(0)?,r.get(1)?)))?;
    if tag.first()==Some(&crate::book::TAG) {
        return crate::book::frequencies(db,id,&tag,&url,atoms);
    }
    let d=load(db,id)?;
    let mut counts=vec![0;atoms.len()];
    let mut len=0;
    for (f,s) in [&d.text,&d.title,&d.url].into_iter().enumerate() {
        let terms=crate::tokenize::stream_words(s)?;
        len+=terms.len();
        crate::book::score(&terms.iter().map(String::as_str).collect::<Vec<_>>(),f as u32,atoms,&mut counts);
    }
    Ok((len as u32,counts))
}

// The caller owns a consistent read transaction. A delta only seeks
// requested IDs, so scattered recrawls do not read unrelated large bodies.
pub(crate) fn load_range(db: &Connection, lo: i64, hi: i64, only: Option<&BTreeSet<i64>>,
                         mut callback: impl FnMut(i64,Document)->Result<()>) -> Result<()> {
    ensure!(lo > 0 && lo <= hi, "invalid Atlas source bounds");
    let mut reader = columns::Reader::default();
    let mut stmt = db.prepare_cached(&store::urls::expand(db, SQL)?)?;
    let mut visit = |a,b| -> Result<()> {
        let mut rows = stmt.query([a,b])?;
        while let Some(row) = rows.next()? {
            callback(row.get(0)?, decode(db, &mut reader, row, true)?)?;
        }
        Ok(())
    };
    if let Some(keys) = only {
        for &id in keys.range(lo..=hi) { visit(id,id)?; }
    } else {
        visit(lo,hi)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{atlas_feed, store::{Outcome, Store}};

    fn document(id: u32) -> Document {
        let title = format!("A repeated introductory paragraph {id}");
        Document {
            url: format!("https://example.test/items/{id}"),
            text: format!("{title}\n  {}  مادة", "coastal atlas ".repeat(128)),
            title, quality: 0.75, tier: "full".into(), timestamp: 111,
            lang: "en".into(), ..Document::default()
        }
    }

    #[test]
    fn arbitrary_splices_and_short_residuals_are_exact() -> Result<()> {
        let mut d = document(1);
        d.text = "عراق\n\tالطاقة  solar 🌓".to_owned();
        for display in [d.text.as_str(), "عراق", "الطاقة  solar", "🌓", "summary", ""] {
            let frame = encode(&d, display)?;
            assert_eq!(frame.len() == 1+TAG, d.text == display);
            assert_eq!(reconstruct(&frame[1+TAG..], display.to_owned())?, d.text);
        }
        let mut invalid = (RAW | 2).to_le_bytes().to_vec();
        invalid.extend_from_slice("مادة".as_bytes());
        assert!(reconstruct(&invalid, "abc".into()).is_err());
        Ok(())
    }

    #[test]
    fn shared_metadata_and_sparse_replay() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open_compact(dir.path(), None)?;
        atlas_feed::init(&s.db,true)?;
        let mut d = document(1);
        assert_eq!(s.put(d.clone())?, Outcome::Indexed);
        let mut second = document(2);
        second.tier = "compact".into();
        second.description = "publisher summary".into();
        assert_eq!(s.put(second.clone())?, Outcome::Indexed);
        let length: i64 = s.db.query_row("SELECT length(payload) FROM atlas_feed WHERE id=1",
                                         [], |r| r.get(0))?;
        assert_eq!(length as usize, 1+TAG);
        d.timestamp += 1;
        s.put(d.clone())?;
        let full = load(&s.db,1)?;
        assert_eq!((full.title,full.text,full.timestamp), (d.title,d.text,d.timestamp));
        assert_eq!(load(&s.db,2)?.text,second.text);
        s.db.execute("UPDATE atlas_feed SET payload=x'd601' WHERE id=1",[])?;
        assert!(load(&s.db,1).is_err());
        let keys = BTreeSet::from([2,3]);
        let mut seen = Vec::new();
        load_range(&s.db,1,4096,Some(&keys),|id,doc| {
            assert_eq!(doc.text,second.text);
            seen.push(id);
            Ok(())
        })?;
        assert_eq!(seen, vec![2]);
        s.db.execute("UPDATE docs SET digest=zeroblob(32) WHERE id=2",[])?;
        assert!(load_range(&s.db,2,2,None,|_,_|Ok(())).is_err());
        Ok(())
    }

    #[test]
    fn legacy_journals_accept_one_frame_and_reject_trailing_bytes() -> Result<()> {
        use std::io::Write;
        let d = document(11);
        let body = serde_json::json!({"url":d.url,"title":d.title,"text":d.text,
            "quality":d.quality,"lang":d.lang,"timestamp":d.timestamp}).to_string();
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        zlib.write_all(body.as_bytes())?;
        for mut frame in [zlib.finish()?, store::pack(&body)?] {
            assert_eq!(legacy(&frame,&d)?,d.text);
            frame.push(0);
            assert!(legacy(&frame,&d).is_err());
        }
        Ok(())
    }
}
