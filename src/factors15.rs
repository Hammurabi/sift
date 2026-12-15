//! Optional v2 storage for a tensor snapshot. The exact surface is sufficient
//! to regenerate both the vocabulary and the ordinal tensor. Keeping just the
//! chosen stripe mode for each body avoids repeating the codec search on open.
//! A separate digest over the derived dictionary and tensor rows detects any
//! tokenizer/Unicode drift before search. This trades startup work for bytes.
//!
//! Clustered pages share a compression window. Within each window compete a
//! literal column with an exact factorization into references to earlier chunks
//! and a literal residual. Content-defined cuts let pages resynchronize after
//! an insertion. References can cross windows and always point to decoded data.
use super::{body, frame, put, store, Cursor, Document, Input, Page, MAX_INPUT, MAX_WORDS};
use anyhow::{ensure, Context, Result};
use std::collections::{HashMap, HashSet};

pub(super) const MAGIC: &[u8] = b"SIFT-TENSOR\x02";
const WINDOW: usize = 8 << 20;
const MAX_GROUP: usize = 1024;
const MAX_STREAM: usize = WINDOW + (1 << 20);
const MAX_TEXT: usize = 2 << 20;
const MAX_CHUNKS: usize = 1 << 19;

fn add(h: &mut blake3::Hasher, item: &[u8]) {
    h.update(&(item.len() as u64).to_le_bytes()).update(item);
}

fn digest(vocab: &[String]) -> blake3::Hasher {
    let mut h = blake3::Hasher::new();
    h.update(b"SIFT-derived-rows-1");
    for term in vocab { add(&mut h, term.as_bytes()); }
    h
}

// Low bits of a gear hash. Chunk boundaries can be inside UTF-8 code points,
// so the reader validates text only after all pieces have been joined.
fn cuts(input: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let mut start = 0;
    let mut hash = 0u32;
    input.iter().enumerate().filter_map(move |(i, &b)| {
        let v = u32::from(b).wrapping_mul(0x9e37_79b9).rotate_right(17);
        hash = hash.wrapping_mul(2).wrapping_add(v);
        let len = i + 1 - start;
        if i + 1 == input.len() || len >= 1024 || (len >= 96 && hash & 255 == 0) {
            start = i + 1;
            hash = 0;
            Some(start)
        } else { None }
    })
}

// A body starts with its expanded byte length. An even instruction carries
// literal bytes. An odd instruction carries a source ordinal and byte offset.
// The dictionary stores the exact byte slices, so hash collisions are benign.
type Dictionary<'a> = HashMap<&'a [u8], (usize, usize)>;

fn factor<'a>(out: &mut Vec<u8>, index: &mut Dictionary<'a>, doc: usize,
              text: &'a [u8]) -> usize {
    let mut reused = 0;
    let mut start = 0;
    let mut pending = 0;
    for end in cuts(text) {
        let part = &text[start..end];
        if part.len() >= 48 {
            if let Some(&(source, offset)) = index.get(part) {
                if source != doc {
                    if start != pending {
                        put(out, 2 * (start - pending));
                        out.extend_from_slice(&text[pending..start]);
                    }
                    put(out, 2 * part.len() + 1);
                    put(out, source);
                    put(out, offset);
                    reused += part.len();
                    pending = end;
                }
            } else if index.len() < MAX_CHUNKS {
                index.insert(part, (doc, start));
            }
        }
        start = end;
    }
    if pending < text.len() {
        put(out, 2 * (text.len() - pending));
        out.extend_from_slice(&text[pending..]);
    }
    reused
}

fn block(data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= MAX_STREAM, "factor block overflow");
    let mut out = Vec::new();
    put(&mut out, data.len());
    frame(&mut out, &zstd::bulk::compress(data, 16)?);
    Ok(out)
}

fn unblock(cursor: &mut Cursor<'_>) -> Result<Vec<u8>> {
    let len = cursor.num(MAX_STREAM)?;
    let raw = zstd::bulk::decompress(cursor.frame()?, len)?;
    ensure!(raw.len() == len, "invalid factor block");
    Ok(raw)
}

pub(super) fn encode(input: &Input, order: &[usize], modes: &[u8], vocab: &[String],
                     encoded: &[Vec<u8>]) -> Result<(Vec<u8>, usize, usize)> {
    let mut h = digest(vocab);
    for row in encoded { add(&mut h, row); }
    let mut out = h.finalize().as_bytes().to_vec();
    let mut index = Dictionary::new();
    let (mut begin, mut saved, mut groups) = (0, 0, 0);
    while begin < order.len() {
        let mut end = begin;
        let mut bytes = 0;
        while end < order.len() && end - begin < MAX_GROUP {
            let d = &input.rows[order[end]];
            let next = bytes + d.url.len() + d.title.len() + d.text.len();
            if next > WINDOW { break; }
            bytes = next;
            end += 1;
        }
        ensure!(end > begin, "oversized factor page");
        put(&mut out, end - begin);
        let mut meta = Vec::new();
        let mut direct = Vec::new();
        let mut residual = Vec::new();
        let mut reused = 0;
        for &id in &order[begin..end] {
            let d = &input.rows[id];
            put(&mut meta, id);
            meta.push(modes[id]);
            frame(&mut meta, d.url.as_bytes());
            frame(&mut meta, d.title.as_bytes());
            put(&mut meta, d.text.len());
            direct.extend_from_slice(d.text.as_bytes());
            reused += factor(&mut residual, &mut index, id, d.text.as_bytes());
        }
        out.extend(block(&meta)?);
        let literal = block(&direct)?;
        let alt = if reused > 0 { Some(block(&residual)?) } else { None };
        if let Some(shared) = alt.filter(|b| b.len() < literal.len()) {
            out.push(1);
            out.extend(shared);
            saved += reused;
            groups += 1;
        } else {
            out.push(0);
            out.extend(literal);
        }
        begin = end;
    }
    Ok((out, saved, groups))
}

fn expand(src: &mut Cursor<'_>, rows: &[Option<(Document, u8)>], n: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let op = src.num(2 * MAX_TEXT + 1)?;
        let len = op >> 1;
        ensure!(len > 0 && len <= n - out.len(), "invalid factor length");
        if op & 1 == 0 {
            out.extend_from_slice(src.take(len)?);
        } else {
            let id = src.num(rows.len().saturating_sub(1))?;
            let (page, _) = rows.get(id).and_then(Option::as_ref).context("invalid factor reference")?;
            let at = src.num(page.text.len())?;
            let part = page.text.as_bytes().get(at..at + len).context("bad factor offset")?;
            out.extend_from_slice(part);
        }
    }
    Ok(out)
}

pub(super) fn read(cursor: &mut Cursor<'_>, n: usize, terms: usize)
    -> Result<(Vec<String>, Vec<Page>)> {
    let expected = cursor.take(32)?;
    let mut docs: Vec<Option<(Document, u8)>> = (0..n).map(|_| None).collect();
    let (mut bytes, mut count, mut tokens) = (0, 0, 0);
    let mut words = HashSet::new();
    while count < n {
        let size = cursor.num(MAX_GROUP.min(n - count))?;
        ensure!(size > 0, "empty factor group");
        let raw_meta = unblock(cursor)?;
        let mut meta = Cursor(&raw_meta);
        let shared = cursor.num(1)? != 0;
        let raw = unblock(cursor)?;
        let mut bodies = Cursor(&raw);
        let mut used = 0;
        for _ in 0..size {
            let id = meta.num(n - 1)?;
            ensure!(docs[id].is_none(), "duplicate factor ordinal");
            let mode = meta.num(7)? as u8;
            let url = meta.string()?;
            let title = meta.string()?;
            let length = meta.num(MAX_TEXT)?;
            used += url.len() + title.len() + length;
            ensure!(used <= WINDOW && bytes + used <= MAX_INPUT && title.len() <= 8192 &&
                    store::canonical_url(&url)? == url, "invalid factor metadata");
            let text = if shared {
                String::from_utf8(expand(&mut bodies, &docs, length)?)?
            } else {
                std::str::from_utf8(bodies.take(length)?)?.to_owned()
            };
            for term in body::words(&text) {
                tokens += 1;
                words.insert(term);
                ensure!(tokens <= MAX_WORDS && words.len() <= terms, "factor vocabulary overflow");
            }
            docs[id] = Some((Document { url, title, text, ..Default::default() }, mode));
        }
        bodies.end()?;
        meta.end()?;
        count += size;
        bytes += used;
    }
    ensure!(words.len() == terms, "incomplete factor vocabulary");
    let mut vocab = words.into_iter().collect::<Vec<_>>();
    vocab.sort_unstable();
    let map: HashMap<_, _> = vocab.iter().enumerate().map(|(i,w)| (w.as_str(), i as u32)).collect();
    let mut h = digest(&vocab);
    let mut pages = Vec::with_capacity(n);
    for item in docs {
        let (d, mode) = item.context("missing factor ordinal")?;
        let ids = body::words(&d.text).into_iter().map(|w|
            map.get(w.as_str()).copied().context("missing factor word")).collect::<Result<Vec<_>>>()?;
        let blob = body::encode(&d.text, &ids, mode)?;
        let mut row = Vec::new();
        frame(&mut row, d.url.as_bytes());
        frame(&mut row, d.title.as_bytes());
        frame(&mut row, &blob);
        add(&mut h, &row);
        pages.push(Page { url: d.url, title: d.title, blob });
    }
    ensure!(h.finalize().as_bytes() == expected, "mismatched derived tensor");
    Ok((vocab, pages))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{build, Snapshot, NAME};
    use anyhow::Result;
    use std::fs;

    #[test]
    fn exact_references_can_split_multibyte_text_but_cannot_point_forward() -> Result<()> {
        let template = "مواد مختارة ☀ and 文本 ".repeat(120);
        let mut index = Dictionary::new();
        let mut first = Vec::new();
        assert_eq!(factor(&mut first, &mut index, 0, template.as_bytes()), 0);
        let next = format!("{template}End.");
        let mut patch = Vec::new();
        assert!(factor(&mut patch, &mut index, 1, next.as_bytes()) >= 1024);
        let mut rows = vec![None];
        assert!(expand(&mut Cursor(&patch), &rows, next.len()).is_err());
        rows[0] = Some((Document { text: template.clone(), ..Default::default() }, 0));
        let mut cursor = Cursor(&patch);
        assert_eq!(expand(&mut cursor, &rows, next.len())?, next.as_bytes());
        cursor.end()?;
        assert!(expand(&mut Cursor(&[0]), &rows, 1).is_err());
        assert!(expand(&mut Cursor(&[3, 0, 0xff]), &rows, 1).is_err());
        Ok(())
    }

    #[test]
    fn factor_trial_verifies_file_size_search_ordinals_and_derived_digest() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("input.jsonl");
        let text = (0..160).map(|i| format!("Passage {i} دمشق Слово. ")).collect::<String>();
        let mut input = String::new();
        for d in 0..96 {
            let item = serde_json::json!({"url":format!("https://example.org/{d}"),
                "title":format!("Title {d}"), "text":format!("{text} row{d}!")});
            input.push_str(&item.to_string());
            input.push('\n');
        }
        fs::write(&source, input)?;
        let legacy = tmp.path().join("v1");
        let v2 = tmp.path().join("trial");
        let control = build(&legacy,&source,0,0,255,7,0,2048,200,false,false)?;
        let candidate = build(&v2,&source,0,0,255,7,0,2048,200,false,true)?;
        assert_eq!(candidate["legacy_bytes"], control["bytes"]);
        assert_eq!(candidate["factor_selected"], true);
        assert_eq!(candidate["bytes"], candidate["factor_trial_bytes"]);
        let a = Snapshot::open(&legacy)?;
        let b = Snapshot::open(&v2)?;
        assert_eq!(a.row(33,true)?, b.row(33,true)?);
        assert_eq!(a.lists, b.lists);
        assert_eq!(a.search("دمشق Слово",10,true,false,None,false)?["results"],
                   b.search("دمشق Слово",10,true,false,None,false)?["results"]);
        b.check()?;
        let mut bytes = fs::read(v2.join(NAME))?;
        let hash_offset = {
            let mut cursor = Cursor(&bytes[MAGIC.len()..]);
            for _ in 0..5 { cursor.num(u32::MAX as usize)?; }
            bytes.len()-cursor.0.len()
        };
        bytes[hash_offset] ^= 1;
        let end = bytes.len() - 32;
        let checksum = blake3::hash(&bytes[..end]);
        bytes[end..].copy_from_slice(checksum.as_bytes());
        assert!(Snapshot::parse(&bytes).is_err());
        Ok(())
    }
}
