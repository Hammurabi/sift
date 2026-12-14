//! Match the existing positional index's unicode61 token boundaries and
//! folding, including the SQLite version's own tables for non-ASCII text.
use anyhow::{ensure, Result};
use rusqlite::Connection;
use std::cell::Cell;

thread_local! {
    // A reader can have a read-only database and an open search snapshot.
    // Keep the tokenizer private, in memory, and independent of that store.
    static SCRATCH: Cell<Option<Connection>> = const { Cell::new(None) };
}

fn scratch() -> Result<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "PRAGMA temp_store=MEMORY;
         PRAGMA secure_delete=ON;
         CREATE VIRTUAL TABLE atoms USING fts5(
             input, content='', tokenize='unicode61 remove_diacritics 2'
         );
         CREATE VIRTUAL TABLE tokens USING fts5vocab(atoms,'instance');",
    )?;
    Ok(db)
}

/// Tokenize one literal query atom, keeping repeated words in phrase order.
/// Apply the prefix operator, if present, to the last token afterwards.
pub(crate) fn words(text: &str) -> Result<Vec<String>> {
    ensure!(text.len() <= 2048 && !text.contains('\0'), "invalid query atom");
    if text.is_ascii() {
        // In the ASCII range the only unicode61 token characters are A-Z,
        // a-z and 0-9. This path avoids opening SQLite for common lookups.
        return Ok(text.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .collect());
    }

    SCRATCH.with(|slot| {
        let db = match slot.take() {
            Some(db) => db,
            None => scratch()?,
        };
        db.prepare_cached("INSERT INTO atoms(rowid,input) VALUES(1,?)")?
            .execute([text])?;
        // fts5vocab naturally scans dictionary order, not occurrence order.
        let words = db.prepare_cached("SELECT term FROM tokens ORDER BY offset")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Cache only an emptied tokenizer. Errors drop the whole connection.
        db.prepare_cached("INSERT INTO atoms(atoms) VALUES('delete-all')")?
            .execute([])?;
        slot.set(Some(db));
        Ok(words)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(db: &Connection, text: &str) -> Result<Vec<String>> {
        db.execute("INSERT INTO docs(body) VALUES(?)", [text])?;
        let id = db.last_insert_rowid();
        let mut stmt = db.prepare("SELECT term FROM hits WHERE doc=? ORDER BY offset")?;
        let result = stmt.query_map([id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(result)
    }

    #[test]
    fn matches_document_index_and_preserves_order() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE VIRTUAL TABLE docs USING fts5(
                body,title,url,content='',tokenize='unicode61 remove_diacritics 2'
             );
             CREATE VIRTUAL TABLE hits USING fts5vocab(docs,'instance');",
        )?;
        for b in 1u8..=127 {
            let text = format!("X{}Y", char::from(b));
            assert_eq!(words(&text)?, reference(&db, &text)?, "ASCII byte {b}");
        }
        for text in [
            "", "___ !? ", "CamelCase 42;foo-bar.42", "Zèbre café cafe\u{301} ZÈBRE",
            "العربية، الشَّمْسِيَّة! ٤٢", "東京 東京。漢字", "İstanbul Straße Σ σ ς",
            "Cộng hòa Việt Nam", "a🧪b \u{e000}", "，。！", "بعد الفاصل",
        ] {
            assert_eq!(words(text)?, reference(&db, text)?, "{text}");
        }
        Ok(())
    }

    #[test]
    fn bounded_scratch_has_no_leftover_rows() -> Result<()> {
        assert!(words("a\0b").is_err());
        assert!(words(&"é".repeat(1025)).is_err());
        assert_eq!(words(&"é".repeat(1024))?, vec!["e".repeat(1024)]);
        SCRATCH.with(|slot| -> Result<()> {
            let db = slot.take().expect("scratch initialized");
            assert!(!db.prepare("SELECT 1 FROM tokens LIMIT 1")?.exists([])?);
            assert!(!db.prepare("SELECT 1 FROM atoms LIMIT 1")?.exists([])?);
            Ok(())
        })
    }
}
