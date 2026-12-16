//! Resident excerpts for an immutable shard. Group related pages to share
//! compression history. A random read expands at most one 32 KiB block.
//! Document ordinals, token positions and the snapshot on disk are unchanged.
use super::Doc;
use crate::store;
use anyhow::{ensure, Context, Result};
use std::mem::{size_of_val, take};

const BLOCK: usize = 32 << 10;

#[derive(Default)]
pub(super) struct Literals {
    // (block, offset, size) in bytes. Zero size is an empty excerpt and
    // needs no block. Explicit lengths preserve even embedded separators.
    slots: Box<[[u16; 3]]>,
    blocks: Box<[Box<[u8]>]>,
}

impl Literals {
    pub(super) fn build(docs: &mut [Doc]) -> Result<Self> {
        ensure!(docs.len() <= u16::MAX as usize && docs.iter().all(|d| d.display.len() <= BLOCK),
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
            let text = take(&mut docs[i].display);
            if raw.len() + text.len() > BLOCK {
                blocks.push(store::pack(&raw)?.into_boxed_slice());
                raw.clear();
            }
            // A group holds at least one document. The checks above ensure
            // that all three components fit even for a full final block.
            slots[i] = [blocks.len() as u16, raw.len() as u16, text.len() as u16];
            raw.push_str(&text);
        }
        if !raw.is_empty() {
            blocks.push(store::pack(&raw)?.into_boxed_slice());
        }
        Ok(Self { slots: slots.into_boxed_slice(), blocks: blocks.into_boxed_slice() })
    }

    pub(super) fn text(&self, i: usize) -> Result<String> {
        let &[block, offset, size] = self.slots.get(i).context("invalid literal ordinal")?;
        if size == 0 { return Ok(String::new()); }
        let packed = self.blocks.get(block as usize).context("invalid literal block")?;
        let raw = store::unpack(packed)?;
        let start = offset as usize;
        Ok(raw.get(start..start + size as usize).context("invalid literal byte range")?.to_owned())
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
            assert!(store::unpack(block)?.len() <= BLOCK);
        }
        for i in (0..docs.len()).rev() {
            assert_eq!(data.text(i)?, expected[i]);
        }
        assert!(data.text(docs.len()).is_err());
        assert!(data.bytes() < expected.iter().map(String::len).sum::<usize>());
        Ok(())
    }

    #[test]
    fn exact_fit_empty_rows_and_invalid_ranges() -> Result<()> {
        let mut docs = vec![Doc::default(); 3];
        let empty = Literals::build(&mut docs)?;
        assert_eq!(empty.bytes(), 3 * 6);
        assert!(empty.blocks.is_empty());
        assert_eq!(empty.text(1)?, "");
        assert_eq!(Literals::default().bytes(), 0);
        docs[0].display = "é".repeat(BLOCK / 4);
        docs[2].display = docs[0].display.clone();
        let mut data = Literals::build(&mut docs)?;
        assert_eq!(data.blocks.len(), 1);
        assert_eq!(data.text(0)?, data.text(2)?);
        assert_eq!(data.text(1)?, "");
        data.slots[0][1] = 1;
        assert!(data.text(0).is_err());
        docs[1].display = "x".repeat(BLOCK + 1);
        assert!(Literals::build(&mut docs).is_err());
        Ok(())
    }
}
