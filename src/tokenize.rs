//! Match the existing positional index's unicode61 token boundaries and
//! folding, including the SQLite version's own tables for non-ASCII text.
use anyhow::{ensure, Context, Result};
use rusqlite::{ffi, Connection};
use std::borrow::Cow;
use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void};
use std::ptr;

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
    // Keep the connection and tokenizer private to the calling thread.
    static SCRATCH: Cell<Option<Unicode61>> = const { Cell::new(None) };
    static WORD_BUFFER: Cell<WordBuffer> = const {
        Cell::new(WordBuffer { text: String::new(), lengths: Vec::new() })
    };
}

// SQLite may reuse the folded bytes immediately after each callback. Save
// them contiguously, with exact byte lengths so even embedded delimiters
// cannot invent or merge a token. The longest repaired key is 32,771 bytes.
#[derive(Default)]
struct WordBuffer {
    text: String,
    lengths: Vec<u16>,
}

// Invoke the tokenizer that backs the positional index directly. Inserting a
// field into an FTS table, reading fts5vocab and sorting by offset previously
// built and discarded an entire postings index for each non-ASCII field.
struct Unicode61 {
    _db: Connection,
    methods: ffi::fts5_tokenizer,
    handle: *mut ffi::Fts5Tokenizer,
}

impl Unicode61 {
    fn new() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        let mut api: *mut ffi::fts5_api = ptr::null_mut();
        let mut stmt = ptr::null_mut();
        let mut context = ptr::null_mut();
        let mut methods = ffi::fts5_tokenizer { xCreate: None, xDelete: None, xTokenize: None };
        let mut handle = ptr::null_mut();
        // SAFETY: this is FTS5's documented API discovery protocol. The
        // pointer slot lives through finalize, even on a failed bind/step.
        // Only this private connection supplies the function pointers.
        unsafe {
            let rc = ffi::sqlite3_prepare_v2(db.handle(), c"SELECT fts5(?1)".as_ptr(),
                -1, &mut stmt, ptr::null_mut());
            ensure!(rc == ffi::SQLITE_OK && !stmt.is_null(), "cannot prepare FTS5 lookup ({rc})");
            let bind = ffi::sqlite3_bind_pointer(stmt, 1, ptr::addr_of_mut!(api).cast(),
                c"fts5_api_ptr".as_ptr(), None);
            let step = if bind == ffi::SQLITE_OK { ffi::sqlite3_step(stmt) } else { bind };
            let finish = ffi::sqlite3_finalize(stmt);
            ensure!(step == ffi::SQLITE_ROW && finish == ffi::SQLITE_OK && !api.is_null(),
                    "cannot load FTS5 tokenizer API ({step}, {finish})");
            let find = (*api).xFindTokenizer.context("missing FTS5 tokenizer lookup")?;
            let rc = find(api, c"unicode61".as_ptr(), &mut context, &mut methods);
            ensure!(rc == ffi::SQLITE_OK && methods.xDelete.is_some() && methods.xTokenize.is_some(),
                    "missing unicode61 tokenizer ({rc})");
            let create = methods.xCreate.context("missing unicode61 constructor")?;
            let mut args = [c"remove_diacritics".as_ptr(), c"2".as_ptr()];
            let rc = create(context, args.as_mut_ptr(), 2, &mut handle);
            ensure!(rc == ffi::SQLITE_OK && !handle.is_null(), "cannot open unicode61 ({rc})");
        }
        Ok(Self { _db: db, methods, handle })
    }

    fn tokenize(&mut self, text: &str) -> Result<Vec<String>> {
        let mut words = Vec::<String>::new();
        let tokenize = self.methods.xTokenize.context("missing unicode61 tokenizer")?;
        // SAFETY: the input, output and tokenizer remain live and exclusively
        // borrowed throughout this synchronous FTS5_TOKENIZE_DOCUMENT call.
        let rc = unsafe {
            tokenize(self.handle, ptr::addr_of_mut!(words).cast(), 4,
                     text.as_ptr().cast(), text.len().try_into()?, Some(collect_token))
        };
        ensure!(rc == ffi::SQLITE_OK, "unicode61 tokenization failed ({rc})");
        Ok(words)
    }

    fn tokenize_flat(&mut self, text: &str, out: &mut WordBuffer) -> Result<()> {
        let tokenize = self.methods.xTokenize.context("missing unicode61 tokenizer")?;
        // SAFETY: FTS5_TOKENIZE_DOCUMENT is synchronous and only collect_flat
        // accesses the exclusively borrowed output until xTokenize returns.
        let rc = unsafe {
            tokenize(self.handle, ptr::from_mut(out).cast(), 4,
                     text.as_ptr().cast(), text.len().try_into()?, Some(collect_flat))
        };
        ensure!(rc == ffi::SQLITE_OK, "unicode61 tokenization failed ({rc})");
        Ok(())
    }
}

impl Drop for Unicode61 {
    fn drop(&mut self) {
        // SAFETY: new() constructs one owned handle, and its connection is
        // still open. No callback can be running while this value is dropped.
        if let Some(delete) = self.methods.xDelete {
            unsafe { delete(self.handle); }
        }
    }
}

unsafe extern "C" fn collect_token(ctx: *mut c_void, _: c_int, term: *const c_char,
                                  len: c_int, _: c_int, _: c_int) -> c_int {
    if term.is_null() || len <= 0 { return ffi::SQLITE_ERROR; }
    // Do not unwind across the C ABI. FTS5 caps the *folded* bytes on
    // insertion, after unicode61 emits them, potentially splitting a scalar.
    std::panic::catch_unwind(|| {
        // SAFETY: xTokenize returns the context passed above and provides a
        // token buffer valid for this callback. Copy it before returning.
        let raw = unsafe { std::slice::from_raw_parts(term.cast::<u8>(), (len as usize).min(32_768)) };
        let Ok(key) = dictionary_key(raw) else { return ffi::SQLITE_ERROR; };
        unsafe { (*ctx.cast::<Vec<String>>()).push(key.into_owned()); }
        ffi::SQLITE_OK
    }).unwrap_or(ffi::SQLITE_ERROR)
}

unsafe extern "C" fn collect_flat(ctx: *mut c_void, _: c_int, term: *const c_char,
                                 len: c_int, _: c_int, _: c_int) -> c_int {
    if term.is_null() || len <= 0 { return ffi::SQLITE_ERROR; }
    std::panic::catch_unwind(|| {
        // SAFETY: tokenize_flat supplies the live WordBuffer. The folded
        // term belongs to FTS5 and is readable for this callback only.
        let raw = unsafe { std::slice::from_raw_parts(term.cast::<u8>(), (len as usize).min(32_768)) };
        let Ok(key) = dictionary_key(raw) else { return ffi::SQLITE_ERROR; };
        let Ok(length) = u16::try_from(key.len()) else { return ffi::SQLITE_ERROR; };
        let out = unsafe { &mut *ctx.cast::<WordBuffer>() };
        out.text.push_str(&key);
        out.lengths.push(length);
        ffi::SQLITE_OK
    }).unwrap_or(ffi::SQLITE_ERROR)
}

#[cfg(test)]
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
        let mut tokenizer = match slot.take() {
            Some(tokenizer) => tokenizer,
            None => Unicode61::new()?,
        };
        let words = tokenizer.tokenize(text)?;
        slot.set(Some(tokenizer));
        Ok(words)
    })
}

/// Visit the stream_words sequence with transient borrows. The visitor runs
/// entirely in Rust, after returning the SQLite tokenizer to its slot. It
/// can safely trigger nested tokenization while the outer buffer is in use.
pub(crate) fn visit_words(text: &str, mut visit: impl FnMut(&str)) -> Result<()> {
    ensure!(text.len() <= 2 << 20, "oversized token field");
    if text.is_empty() { return Ok(()); }
    WORD_BUFFER.with(|slot| {
        let mut buf = slot.take();
        if text.is_ascii() {
            // Folding the whole field once also handles arbitrarily long
            // words. Skip all remaining bytes of a truncated word.
            buf.text.push_str(text);
            buf.text.make_ascii_lowercase();
            let mut start = 0;
            for (i, byte) in buf.text.bytes().enumerate() {
                if !byte.is_ascii_alphanumeric() {
                    if start < i { visit(&buf.text[start..i.min(start + 32_768)]); }
                    start = i + 1;
                }
            }
            if start < text.len() {
                visit(&buf.text[start..text.len().min(start + 32_768)]);
            }
        } else {
            buf.text.reserve(text.len());
            buf.lengths.reserve(text.len() / 6);
            SCRATCH.with(|tokenizers| -> Result<()> {
                let mut tokenizer = match tokenizers.take() {
                    Some(t) => t,
                    None => Unicode61::new()?,
                };
                tokenizer.tokenize_flat(text, &mut buf)?;
                tokenizers.set(Some(tokenizer));
                Ok(())
            })?;
            let mut start = 0;
            for &len in &buf.lengths {
                let end = start + usize::from(len);
                visit(&buf.text[start..end]);
                start = end;
            }
        }
        // Avoid pinning a rare, very large document on every worker.
        if buf.text.capacity() <= 128 << 10 && buf.lengths.capacity() <= 32 << 10 {
            buf.text.clear();
            buf.lengths.clear();
            slot.set(buf);
        }
        Ok(())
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
    fn native_tokenizer_matches_fts5vocab_on_mixed_and_capped_fields() -> Result<()> {
        let db = scratch()?;
        let compare = |text: &str| -> Result<()> {
            db.execute("INSERT INTO atoms(rowid,input) VALUES(1,?)", [text])?;
            let mut expected = Vec::new();
            {
                let mut stmt = db.prepare("SELECT CAST(term AS BLOB) FROM tokens ORDER BY offset")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    expected.push(dictionary_key(row.get_ref(0)?.as_blob()?)?.into_owned());
                }
            }
            db.execute("INSERT INTO atoms(atoms) VALUES('delete-all')", [])?;
            assert_eq!(stream_words(text)?, expected);
            let mut visited = Vec::new();
            visit_words(text, |word| visited.push(word.to_owned()))?;
            assert_eq!(visited, expected);
            Ok(())
        };
        for width in 32_764..=32_770 {
            compare(&format!("東京 {}語語 café {}ش {}𐀀", "x".repeat(width),
                             "أ".repeat(width/2), "p".repeat(width)))?;
        }
        let pieces = ["a", "Ω", "Ạ", "ش", "َ", "東京", "e\u{301}", "٣", "ß", "ı", "İ",
                      "🧪", "\u{e000}", " ", "\0", "_", "-", "・", "2", "!!", "\n"];
        let mut seed = 1789u32;
        for _ in 0..96 {
            let mut text = String::new();
            for _ in 0..128 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                text.push_str(pieces[seed as usize % pieces.len()]);
            }
            compare(&text)?;
        }
        Ok(())
    }

    #[test]
    fn visitor_matches_ascii_caps_random_fields_and_nested_calls() -> Result<()> {
        let compare = |s: &str| -> Result<()> {
            let mut got = Vec::new();
            visit_words(s, |word| got.push(word.to_owned()))?;
            assert_eq!(got, stream_words(s)?);
            Ok(())
        };
        compare("")?;
        compare("___.,\0-\nABC_\tX4y.Z\0\0q9")?;
        for n in [32_767, 32_768, 32_769, 70_000] {
            compare(&format!("A {} z9 {}", "B".repeat(n), "F".repeat(n)))?;
        }
        let mut seed = 2137u32;
        for _ in 0..128 {
            let text = (0..1024).map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                char::from((seed >> 25) as u8)
            }).collect::<String>();
            compare(&text)?;
        }
        let mut outer = Vec::new();
        visit_words("Café Ω Ω بغداد", |word| {
            compare("東京 Å_B\0C").unwrap();
            compare("Title 123").unwrap();
            outer.push(word.to_owned());
        })?;
        assert_eq!(outer, stream_words("Café Ω Ω بغداد")?);
        assert!(visit_words(&"A".repeat((2 << 20) + 1), |_| panic!("oversized input")).is_err());
        Ok(())
    }

    #[test]
    fn bounded_scratch_has_no_leftover_rows() -> Result<()> {
        assert!(words("a\0b").is_err());
        assert!(words(&"é".repeat(1025)).is_err());
        assert_eq!(words(&"é".repeat(1024))?, vec!["e".repeat(1024)]);
        SCRATCH.with(|slot| -> Result<()> {
            let tokenizer = slot.take().expect("scratch initialized");
            assert!(!tokenizer._db.prepare("SELECT 1 FROM sqlite_schema LIMIT 1")?.exists([])?);
            Ok(())
        })
    }
}
