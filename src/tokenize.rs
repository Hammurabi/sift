//! Match the existing positional index's unicode61 token boundaries and
//! folding, including the SQLite version's own tables for non-ASCII text.
use anyhow::{ensure, Result};
use rusqlite::Connection;
use std::borrow::Cow;
use std::cell::Cell;

/// SQLite caps an indexed token at 32 KiB, even in the middle of a scalar.
/// Complete that final scalar with the smallest legal continuation bytes.
/// Every differing original byte (and thus every query prefix and sort
/// comparison) survives because no SQLite term can extend a capped term.
pub(crate) fn dictionary_key(raw: &[u8]) -> Result<Cow<'_, str>> {
    const MAX: usize = 32_768;
    match std::str::from_utf8(raw) {
        Ok(s) => Ok(Cow::Borrowed(s)),
        Err(e) if raw.len() == MAX && e.error_len().is_none() => {
            let start = e.valid_up_to();
            let lead = raw[start];
            let width = lead.leading_ones() as usize;
            let mut bytes = Vec::with_capacity(start + width);
            bytes.extend_from_slice(raw);
            if bytes.len() == start + 1 {
                // E0 and F0 require higher second bytes to avoid overlong UTF-8.
                bytes.push(match lead { 0xe0 => 0xa0, 0xf0 => 0x90, _ => 0x80 });
            }
            bytes.resize(start + width, 0x80);
            Ok(Cow::Owned(String::from_utf8(bytes)?))
        }
        Err(e) => Err(e.into()),
    }
}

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
    stream_words(text)
}

/// Offline replay uses the same unicode61 tokenizer and token offsets. Only
/// a single field is held by the private tokenizer at any time.
pub(crate) fn stream_words(text: &str) -> Result<Vec<String>> {
    ensure!(text.len()<=2<<20,"oversized token field");
    if text.is_ascii() {
        // In the ASCII range the only unicode61 token characters are A-Z,
        // a-z and 0-9. This path avoids opening SQLite for common lookups.
        return Ok(text.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| !s.is_empty())
            .map(|w|w[..w.len().min(32768)].to_ascii_lowercase())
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
        let mut words=Vec::new();
        {
            let mut query=db.prepare_cached("SELECT term FROM tokens ORDER BY offset")?;
            let mut rows=query.query([])?;
            while let Some(row)=rows.next()? {
                words.push(dictionary_key(row.get_ref(0)?.as_bytes()?)?.into_owned());
            }
        }
        // Cache only an emptied tokenizer. Errors drop the whole connection.
        db.prepare_cached("INSERT INTO atoms(atoms) VALUES('delete-all')")?
            .execute([])?;
        slot.set(Some(db));
        Ok(words)
    })
}

/// Query-side alternatives fit the existing Unicode61 vocabulary, so old
/// indexes stay searchable. This is a bounded light stemmer and a small
/// entity/dialect lexicon, not an attempt at general translation.
pub(crate) fn arabic_variants(original: &str) -> Vec<String> {
    if original.len() > 128 || original.is_empty() { return vec![]; }
    let mut out = Vec::new();
    let mut add = |s: String| {
        if out.len() < 9 && !s.is_empty() && s != original && !out.contains(&s) {
            out.push(s);
        }
    };
    let mut key = String::new();
    for c in original.chars() {
        key.push(match c {
            'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
            'ى' => 'ي',
            'ک' => 'ك',
            'ی' => 'ي',
            '٠'..='٩' => (b'0' + (c as u32 - '٠' as u32) as u8) as char,
            '۰'..='۹' => (b'0' + (c as u32 - '۰' as u32) as u8) as char,
            '\u{0640}' | '\u{064b}'..='\u{065f}' | '\u{0670}' => continue,
            c if c.is_alphanumeric() => c.to_ascii_lowercase(),
            _ => return vec![],
        });
    }
    if key.chars().all(|c| c.is_ascii_digit()) {
        add(key.clone());
        for zero in ['٠', '۰'] {
            add(key.bytes().filter_map(|b| char::from_u32(zero as u32 + u32::from(b-b'0'))).collect());
        }
        return out;
    }

    let aliases: &[&str] = match key.as_str() {
        "iraq" | "عراق" | "العراق" => &["العراق", "عراق", "iraq"],
        "baghdad" | "بغداد" => &["بغداد", "baghdad"],
        "basra" | "basrah" | "البصرة" | "بصرة" => &["البصرة", "بصرة", "basra", "basrah"],
        "mosul" | "الموصل" | "موصل" => &["الموصل", "موصل", "mosul"],
        "erbil" | "اربيل" | "hawler" => &["أربيل", "اربيل", "erbil", "hawler"],
        "عربي" | "العربية" | "عربية" | "arabic" => &["عربي", "العربية", "عربية", "arabic"],
        "تكنولوجيا" | "تقنية" | "التقنية" | "technology" => &["تقنية", "التقنية", "تكنولوجيا", "technology"],
        "اكو" | "يوجد" => &["يوجد", "اكو", "أكو"],
        "ماكو" => &["لا يوجد", "ليس هناك"],
        "شلون" | "كيف" => &["كيف", "شلون"],
        "وين" | "اين" => &["أين", "اين", "وين"],
        "هسه" | "هسة" | "الان" => &["الآن", "الان", "هسه", "هسة"],
        "شكد" | "كم" => &["كم", "شكد"],
        _ => &[],
    };
    for a in aliases {
        if !original.eq_ignore_ascii_case(a) { add((*a).to_owned()); }
    }
    if !key.chars().all(|c| matches!(c, 'ء'..='ي')) { return out; }
    add(key.clone());
    let mut stem = key.as_str();
    for clitic in ["وال", "فال", "بال", "كال", "لل", "ال"] {
        if let Some(s) = stem.strip_prefix(clitic) {
            if s.chars().count() >= 3 { stem = s; break; }
        }
    }
    if stem.chars().count() >= 3 {
        add(stem.to_owned());
        add(format!("ال{stem}"));
        if let Some(rest) = stem.strip_prefix('ا') {
            for h in ['أ','إ','آ'] {
                add(format!("{h}{rest}"));
                add(format!("ال{h}{rest}"));
            }
        }
        if let Some(base) = stem.strip_suffix('ي') {
            add(format!("{base}ى"));
        }
        for suffix in ["ات","ون","ين","ها","هم","نا"] {
            if let Some(base) = stem.strip_suffix(suffix) {
                if base.chars().count() >= 3 {
                    add(base.to_owned());
                    add(format!("ال{base}"));
                    if suffix == "ات" { add(format!("{base}ة")); }
                }
                break;
            }
        }
    }
    out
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
    fn complete_only_a_split_terminal_scalar_at_sqlites_limit() -> Result<()> {
        let db = scratch()?;
        let mut previous = String::new();
        let prefix = "a".repeat(32_767);
        for suffix in ["ش", "語", "\u{10000}"] {
            db.execute("INSERT INTO atoms(input) VALUES(?)", [format!("{prefix}{suffix}")])?;
        }
        let mut stmt = db.prepare("SELECT CAST(term AS BLOB) FROM tokens ORDER BY term")?;
        let mut rows = stmt.query([])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let raw = row.get_ref(0)?.as_blob()?;
            assert_eq!(raw.len(), 32_768);
            assert!(std::str::from_utf8(raw).is_err());
            let key = dictionary_key(raw)?;
            assert!(key.as_bytes().starts_with(raw));
            assert!(key.len() <= 32_771);
            assert!(previous.as_str() < key.as_ref());
            previous = key.into_owned();
            count += 1;
        }
        assert_eq!(count, 3);
        for (tail, scalar) in [
            (&[0xe0][..], '\u{800}'), (&[0xf0][..], '\u{10000}'),
            (&[0xe8, 0xaa][..], '\u{8a80}'), (&[0xf4, 0x8f, 0xbf][..], '\u{10ffc0}'),
        ] {
            let mut raw = vec![b'b'; 32_768 - tail.len()];
            raw.extend_from_slice(tail);
            assert!(dictionary_key(&raw)?.ends_with(scalar));
        }
        assert!(matches!(dictionary_key(b"normal")?, Cow::Borrowed(_)));
        assert!(dictionary_key(&[0xf0, 0x90]).is_err());
        assert!(dictionary_key(&[0xff; 32_768]).is_err());
        let mut invalid = vec![b'a'; 32_768];
        invalid[32_766..].copy_from_slice(&[0xed, 0xa0]);
        assert!(dictionary_key(&invalid).is_err());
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
