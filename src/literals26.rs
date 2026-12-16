//! Resident excerpts for an immutable shard. Group related pages to share
//! compression history. A random read expands at most one 4 KiB block
//! or a single larger excerpt. Exact title prefixes remain in the title.
//! Document ordinals, token positions and the snapshot on disk are unchanged.
use super::Doc;
use crate::store;
use anyhow::{ensure, Context, Result};
use std::mem::{size_of_val, take};

const BLOCK: usize = 4 << 10;
const MAX_EXCERPT: usize = 16 << 10; // v6 retained display limit
const TITLE: u16 = 1 << 15;

#[derive(Default)]
pub(super) struct Literals {
    // (block, offset, size | TITLE). Empty suffixes need no block.
    // Explicit lengths preserve even embedded separators.
    slots: Box<[[u16; 3]]>,
    blocks: Box<[Box<[u8]>]>,
}

impl Literals {
    pub(super) fn build(docs: &mut [Doc]) -> Result<Self> {
        ensure!(docs.len() <= u16::MAX as usize && docs.iter().all(|d| d.display.len() <= MAX_EXCERPT),
                "oversized literal group");
        let mut order = Vec::with_capacity(docs.len());
        for (i, doc) in docs.iter_mut().enumerate() {
            if doc.display.is_empty() {
                doc.display = String::new();
            } else {
                order.push(i);
            }
        }
        let rows = &*docs;
        order.sort_by_cached_key(|&i| {
            let doc = &rows[i];
            (doc.lang.as_str(), doc.url.split('/').nth(2).unwrap_or(""), doc.display.as_str())
        });
        let mut slots = vec![[0u16; 3]; docs.len()];
        let mut blocks = Vec::new();
        let mut raw = String::new();
        for i in order {
            // Drop each old allocation as soon as its bytes enter this block.
            let doc = &mut docs[i];
            let display = take(&mut doc.display);
            let (text, flag) = match display.strip_prefix(doc.title.as_str()) {
                Some(suffix) if !doc.title.is_empty() => (suffix, TITLE),
                _ => (display.as_str(), 0),
            };
            if text.is_empty() {
                slots[i][2] = flag;
                continue;
            }
            // Repeated boilerplate can leave identical suffixes even when
            // the original titles differ. Share only byte-identical ranges.
            if (raw.len() <= BLOCK || raw.len() == text.len()) && raw.ends_with(text) {
                slots[i] = [blocks.len() as u16, (raw.len()-text.len()) as u16, text.len() as u16 | flag];
                continue;
            }
            if !raw.is_empty() && raw.len() + text.len() > BLOCK {
                blocks.push(store::pack(&raw)?.into_boxed_slice());
                raw.clear();
            }
            // A group holds at least one document. The checks above ensure
            // that all three components fit even for a full final block.
            slots[i] = [blocks.len() as u16, raw.len() as u16, text.len() as u16 | flag];
            raw.push_str(text);
        }
        if !raw.is_empty() {
            blocks.push(store::pack(&raw)?.into_boxed_slice());
        }
        Ok(Self { slots: slots.into_boxed_slice(), blocks: blocks.into_boxed_slice() })
    }

    pub(super) fn text(&self, i: usize, title: &str) -> Result<String> {
        let &[block, offset, tag] = self.slots.get(i).context("invalid literal ordinal")?;
        let size = (tag & !TITLE) as usize;
        let prefix = if tag & TITLE != 0 { title } else { "" };
        if size == 0 { return Ok(prefix.to_owned()); }
        let packed = self.blocks.get(block as usize).context("invalid literal block")?;
        let raw = store::unpack(packed)?;
        let start = offset as usize;
        if start == 0 && size == raw.len() && prefix.is_empty() { return Ok(raw); }
        let suffix = raw.get(start..start + size).context("invalid literal byte range")?;
        let mut text = String::with_capacity(prefix.len() + size);
        text.push_str(prefix);
        text.push_str(suffix);
        Ok(text)
    }

    pub(super) fn bytes(&self) -> usize {
        size_of_val(self.slots.as_ref()) + size_of_val(self.blocks.as_ref())
            + self.blocks.iter().map(|block| block.len()).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_across_groups_preserves_ordinals_and_utf8() -> Result<()> {
        let expected = [
            "東京".repeat(2500), String::new(), "بغداد".repeat(1500),
            "Café\n\0\tβ".to_owned(), "a".repeat(16384), "a".repeat(16384),
            "é".repeat(8192), "last".to_owned(), String::new(),
        ];
        let mut docs = expected.iter().enumerate().map(|(i, text)| Doc {
            display: text.clone(), lang: ["zh", "ar", "fr"][i % 3].to_owned(),
            url: format!("https://host{}.test/{i}", i % 2), ..Doc::default()
        }).collect::<Vec<_>>();
        let data = Literals::build(&mut docs)?;
        assert!(docs.iter().all(|doc| doc.display.capacity() == 0));
        assert!(data.blocks.len() > 1);
        for block in &data.blocks {
            let raw = store::unpack(block)?;
            assert!(raw.len() <= BLOCK || expected.contains(&raw));
        }
        for i in (0..docs.len()).rev() {
            assert_eq!(data.text(i, &docs[i].title)?, expected[i]);
        }
        assert!(data.text(docs.len(), "").is_err());
        assert!(data.bytes() < expected.iter().map(String::len).sum::<usize>());
        Ok(())
    }

    #[test]
    fn exact_fit_empty_rows_and_invalid_ranges() -> Result<()> {
        let mut docs = vec![Doc::default(); 3];
        let empty = Literals::build(&mut docs)?;
        assert_eq!(empty.bytes(), 3 * 6);
        assert!(empty.blocks.is_empty());
        assert_eq!(empty.text(1, "unused")?, "");
        assert_eq!(Literals::default().bytes(), 0);
        docs[0].display = "é".repeat(BLOCK / 4);
        docs[2].display = "α".repeat(BLOCK / 4);
        let mut data = Literals::build(&mut docs)?;
        assert_eq!(data.blocks.len(), 1);
        assert_eq!(store::unpack(&data.blocks[0])?.len(), BLOCK);
        assert_eq!(data.text(0, "")?, "é".repeat(BLOCK / 4));
        assert_eq!(data.text(2, "")?, "α".repeat(BLOCK / 4));
        assert_eq!(data.text(1, "")?, "");
        data.slots[0][1] = 1;
        assert!(data.text(0, "").is_err());
        docs[1].display = "x".repeat(MAX_EXCERPT + 1);
        assert!(Literals::build(&mut docs).is_err());
        Ok(())
    }

    #[test]
    fn exact_title_only_and_shared_unicode_suffixes() -> Result<()> {
        let pairs = [
            ("A", "A\n東京"), ("B", "B\n東京"), ("Café", "Café"),
            ("غير موجود", ""), ("cafe", "Café\n東京"), ("", "Title"),
        ];
        let mut docs = pairs.iter().map(|&(title, text)| Doc {
            title: title.to_owned(), display: text.to_owned(), ..Doc::default()
        }).collect::<Vec<_>>();
        let data = Literals::build(&mut docs)?;
        assert_eq!(data.slots[0], data.slots[1]);
        assert_eq!(data.slots[2][2], TITLE);
        assert_eq!(data.slots[4][2] & TITLE, 0);
        for (i, &(title, text)) in pairs.iter().enumerate() {
            assert_eq!(data.text(i, title)?, text);
        }
        Ok(())
    }
}
