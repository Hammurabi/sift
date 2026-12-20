//! Word splitting and normalization shared by indexing and queries.

use rust_stemmers::{Algorithm, Stemmer};

/// Normalized words in order.
pub fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = None;
    let mut push = |w: String| if !w.is_empty() && w.len() <= 64 { out.push(w); };
    for (i, c) in text.char_indices().chain([(text.len(), ' ')]) {
        let wide = is_cjk(c);
        if c.is_alphanumeric() && !wide { start.get_or_insert(i); continue; }
        if let Some(s) = start.take() { push(normalize(&text[s..i])); }
        // Chinese and Japanese have no spaces, so every character is a word.
        if wide { push(c.to_string()); }
    }
    out
}

fn is_cjk(c: char) -> bool { matches!(c as u32, 0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x2ffff) }

fn fold(c: char) -> Option<char> {
    Some(match c {
        // Arabic vowel marks and the decorative stretch character.
        '\u{064b}'..='\u{065f}' | '\u{0670}' | '\u{0640}' => return None,
        'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
        'ى' | 'ی' => 'ي', 'ک' => 'ك', 'ة' | 'ە' => 'ه',
        '٠'..='٩' => char::from(b'0' + (c as u32 - 0x660) as u8),
        '۰'..='۹' => char::from(b'0' + (c as u32 - 0x6f0) as u8),
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a', 'ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' => 'e', 'ì' | 'í' | 'î' | 'ï' | 'ı' => 'i', 'ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => 'o', 'ù' | 'ú' | 'û' | 'ü' => 'u', 'ý' | 'ÿ' => 'y',
        'ş' => 's', 'ğ' => 'g',
        _ => c,
    })
}

pub fn normalize(word: &str) -> String {
    let w: String = word.chars().flat_map(char::to_lowercase).filter_map(fold).collect();
    if w.chars().any(|c| ('\u{0600}'..='\u{06ff}').contains(&c)) { return arabic(&w); }
    thread_local!(static EN: Stemmer = Stemmer::create(Algorithm::English));
    if w.len() > 3 && w.bytes().all(|b| b.is_ascii_lowercase()) { return EN.with(|s| s.stem(&w).into_owned()); }
    w
}

/// Light stemming: drop the article with its joined particles, and common endings.
/// A lone leading و stays, because many words simply begin with it.
fn arabic(word: &str) -> String {
    let mut w: Vec<char> = word.chars().collect();
    for p in ["وال", "بال", "كال", "فال", "ال", "لل"] {
        let n = p.chars().count();
        if w.len() >= n + 2 && w.iter().copied().take(n).eq(p.chars()) { w.drain(..n); break; }
    }
    for s in ["ها", "ان", "ات", "ون", "ين", "يه", "ه", "ي"] {
        let n = s.chars().count();
        if w.len() >= n + 2 && w[w.len() - n..].iter().copied().eq(s.chars()) { w.truncate(w.len() - n); }
    }
    w.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forms_meet() {
        let same = |a: &str, b: &str| assert_eq!(normalize(a), normalize(b), "{a} {b}");
        same("Recipes", "recipe");
        same("الوصفات", "وصفات");
        same("مُحَمَّد", "محمد");
        same("مكتبة", "المكتبه");
        same("café", "CAFE");
        same("٢٠٢٦", "2026");
        assert_eq!(words("Hello 漢字, RTX-5090"), ["hello", "漢", "字", "rtx", "5090"]);
    }
}
