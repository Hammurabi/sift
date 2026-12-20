//! Word splitting and normalization shared by indexing and queries.

use rust_stemmers::{Algorithm, Stemmer};
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

#[derive(Clone, Default)]
pub struct Words { tokens: Vec<Token> }

pub struct Stream<'a> { tokens: &'a mut Vec<Token>, at: usize }

impl TokenStream for Stream<'_> {
    fn advance(&mut self) -> bool { self.at += 1; self.at <= self.tokens.len() }
    fn token(&self) -> &Token { &self.tokens[self.at - 1] }
    fn token_mut(&mut self) -> &mut Token { &mut self.tokens[self.at - 1] }
}

impl Tokenizer for Words {
    type TokenStream<'a> = Stream<'a>;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> Stream<'a> {
        self.tokens.clear();
        let mut start = None;
        let mut position = 0;
        for (i, c) in text.char_indices().chain([(text.len(), ' ')]) {
            let wide = is_cjk(c);
            if c.is_alphanumeric() && !wide { start.get_or_insert(i); continue; }
            if let Some(s) = start.take() {
                self.tokens.push(Token { offset_from: s, offset_to: i, position, text: normalize(&text[s..i]), position_length: 1 });
                position += 1;
            }
            // Chinese and Japanese have no spaces, so every character is a token.
            if wide {
                self.tokens.push(Token { offset_from: i, offset_to: i + c.len_utf8(), position, text: c.to_string(), position_length: 1 });
                position += 1;
            }
        }
        self.tokens.retain(|t| !t.text.is_empty() && t.text.len() <= 64);
        Stream { tokens: &mut self.tokens, at: 0 }
    }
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
        let mut w = Words::default();
        let mut s = w.token_stream("Hello 漢字, RTX-5090");
        let mut got = vec![];
        while s.advance() { got.push(s.token().text.clone()); }
        assert_eq!(got, ["hello", "漢", "字", "rtx", "5090"]);
    }
}
