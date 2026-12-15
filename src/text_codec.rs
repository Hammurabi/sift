//! Independent display records. Reuse a matching title or URL prefix in
//! the same row, then choose a literal, Zstd or byte-rANS tail by stored
//! size. Optional entropy frames can win on complete short records.
//! The original Zstd frame wins ties and remains the only encoding for
//! long documents. No mutable dictionary or cross-row reference.
use crate::store;
use anyhow::{ensure, Context, Result};

// Short record layout: tag, version | source | mode, reconstructed length,
// BLAKE3-32 of reconstructed text, payload. Integers are little-endian.
const TAG: u8 = 0xe7;
const VERSION: u8 = 0x10;
const HEADER: usize = 8;
const MAX_LEN: usize = 1536;
const TITLE: u8 = 4;
const URL: u8 = 8;
const RAW: u8 = 0;
const ZSTD: u8 = 1;
const PROSE: u8 = 2;
const NUMERIC: u8 = 3;

// Frozen v1 byte priors. Reserve one count per ASCII byte. Normalize
// cumulative weights in integers so the decoder is identical on all hosts.
// Non-ASCII suffixes stay in a byte-preserving Zstd or literal encoding.
const BITS: u32 = 11;
const SCALE: usize = 1 << BITS;
const LOWER: u32 = 1 << 23;
const ESC: u8 = 127;

struct Model {
    enc: [(u16, u16); 128],
    // Each slot packs the symbol, its offset inside its interval and
    // its frequency. Decoding a byte needs one dependent table lookup.
    dec: [u32; SCALE],
}

const fn model(numeric: bool) -> Model {
    let letters = [
        82, 15, 28, 43, 127, 22, 20, 61, 70, 2, 8, 40, 24,
        67, 75, 19, 1, 60, 63, 91, 28, 10, 24, 2, 20, 1,
    ];
    let mut weights = [0usize; 128];
    let mut i = 0;
    while i < 26 {
        weights[65 + i] = 3;
        weights[97 + i] = if numeric { letters[i] / 5 } else { letters[i] };
        i += 1;
    }
    i = 48;
    while i <= 57 {
        weights[i] = if numeric { 105 } else { 10 };
        i += 1;
    }
    let punctuation = b"()/:-.$?=&!";
    i = 0;
    while i < punctuation.len() {
        weights[punctuation[i] as usize] += 6;
        i += 1;
    }
    let separators = b".,\n'\"/-";
    i = 0;
    while i < separators.len() {
        weights[separators[i] as usize] += 12;
        i += 1;
    }
    weights[32] = 260;
    // In number-heavy text swap the common separator into this interval.
    if numeric { weights[ESC as usize] = 320; }
    let mut total = 0;
    i = 0;
    while i < 128 {
        total += weights[i];
        i += 1;
    }
    let mut table = Model { enc: [(0, 0); 128], dec: [0; SCALE] };
    let mut sum = 0;
    let mut start = 0;
    i = 0;
    while i < 128 {
        sum += weights[i];
        let end = i + 1 + (SCALE - 128) * sum / total;
        let freq = end - start;
        table.enc[i] = (start as u16, freq as u16);
        let mut j = start;
        while j < end {
            table.dec[j] = (freq as u32) << 19 | ((j - start) as u32) << 8 | i as u32;
            j += 1;
        }
        start = end;
        i += 1;
    }
    table
}

static TEXT: Model = model(false);
static NUMBERS: Model = model(true);

#[inline]
fn swap(byte: u8, common: u8) -> u8 {
    if byte == common { ESC } else if byte == ESC { common } else { byte }
}

// A byte-normalized rANS stream is a stack. Encoding backwards allows
// decoding directly into the final string in reading order.
fn entropy(input: &[u8], budget: usize) -> Option<(u8, Vec<u8>)> {
    if input.len() < 16 || input.len() > MAX_LEN || !input.is_ascii() || budget <= 4 {
        return None;
    }
    let numeric = 10 * input.iter().filter(|b| b.is_ascii_digit()).count() >= 3 * input.len();
    let mut out = Vec::with_capacity(budget.min(input.len()));
    let (table, common) = if numeric {
        let mut hist = [0u16; 128];
        for &b in input {
            if b > 32 && !b.is_ascii_digit() { hist[b as usize] += 1; }
        }
        let key = hist.iter().enumerate().max_by_key(|&(_, n)| *n)?.0 as u8;
        out.push(key);
        (&NUMBERS, key)
    } else {
        (&TEXT, ESC)
    };
    let mut state = LOWER;
    for &b in input.iter().rev() {
        let (start, freq) = table.enc[swap(b, common) as usize];
        let f = u32::from(freq);
        while state >= ((LOWER >> BITS) << 8) * f {
            out.push(state as u8);
            if out.len() + 4 >= budget { return None; }
            state >>= 8;
        }
        state = ((state / f) << BITS) + state % f + u32::from(start);
    }
    out.extend_from_slice(&state.to_le_bytes());
    (out.len() < budget).then_some((if numeric { NUMERIC } else { PROSE }, out))
}

fn restore(mut data: &[u8], numeric: bool, len: usize, out: &mut Vec<u8>) -> Result<()> {
    let (table, common) = if numeric {
        let (&key, rest) = data.split_first().context("missing text code")?;
        ensure!(key < 128, "invalid text code");
        data = rest;
        (&NUMBERS, key)
    } else {
        (&TEXT, ESC)
    };
    ensure!(data.len() >= 4, "truncated text code");
    let (mut bytes, last) = data.split_at(data.len() - 4);
    let mut state = u32::from_le_bytes(last.try_into()?);
    ensure!((LOWER..LOWER * 256).contains(&state), "invalid text state");
    for _ in 0..len {
        let entry = table.dec[state as usize & (SCALE - 1)];
        out.push(swap(entry as u8, common));
        state = (entry >> 19) * (state >> BITS) + ((entry >> 8) & (SCALE as u32 - 1));
        while state < LOWER {
            let (&byte, rest) = bytes.split_last().context("truncated text stream")?;
            bytes = rest;
            state = (state << 8) | u32::from(byte);
        }
    }
    ensure!(state == LOWER && bytes.is_empty(), "invalid text stream");
    Ok(())
}

pub(crate) fn pack(text: &str, title: &str, url: &str, baseline: Vec<u8>) -> Result<Vec<u8>> {
    if text.is_empty() || text.len() > MAX_LEN || baseline.len() <= HEADER {
        return Ok(baseline);
    }
    let mut source = 0;
    let mut shared = 0;
    for (flag, key) in [(TITLE, title), (URL, url)] {
        let n = text.len().min(key.len());
        if n > shared && n >= 8 && text.as_bytes()[..n] == key.as_bytes()[..n] {
            shared = n;
            source = flag;
        }
    }
    let tail = &text[shared..];
    let mut mode = RAW;
    let mut payload = std::borrow::Cow::Borrowed(tail.as_bytes());
    if shared != 0 && tail.len() >= 48 {
        let frame = store::pack(tail)?;
        if frame.len() < payload.len() {
            mode = ZSTD;
            payload = std::borrow::Cow::Owned(frame);
        }
    }
    let budget = (baseline.len() - HEADER).min(payload.len());
    // Skip the entropy trial on highly repetitive records.
    if budget * 2 >= tail.len() {
        if let Some((kind, bytes)) = entropy(tail.as_bytes(), budget) {
            mode = kind;
            payload = std::borrow::Cow::Owned(bytes);
        }
    }
    let incumbent = baseline.len().min(HEADER + payload.len());
    // Reading is unconditional, creation requires an opted-in writer.
    // Skip negligible records and text already compressed to under 20%.
    if text.len() >= 16 && incumbent > HEADER && 5 * incumbent >= text.len()
        && crate::tokens::enabled() {
        if let Some(frame) = crate::entropy::encode_trial(text) {
            if frame.len() < incumbent { return Ok(frame); }
        }
    }
    if HEADER + payload.len() >= baseline.len() { return Ok(baseline); }
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.extend_from_slice(&[TAG, VERSION | source | mode]);
    out.extend_from_slice(&(text.len() as u16).to_le_bytes());
    out.extend_from_slice(&blake3::hash(text.as_bytes()).as_bytes()[..4]);
    out.extend_from_slice(&payload);
    Ok(out)
}

pub(crate) fn unpack(bytes: &[u8], title: &str, url: &str) -> Result<String> {
    if bytes.first() == Some(&crate::entropy::TAG) {
        return crate::entropy::decode(bytes);
    }
    if bytes.first() != Some(&TAG) { return store::unpack(bytes); }
    ensure!(bytes.len() >= HEADER && bytes[1] & 0xf0 == VERSION, "invalid short body");
    let len = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
    ensure!((1..=MAX_LEN).contains(&len) && bytes.len() <= HEADER + len, "bad body length");
    let key = match bytes[1] & 12 {
        0 => "",
        TITLE => title,
        URL => url,
        _ => anyhow::bail!("invalid text prefix"),
    };
    let prefix = &key.as_bytes()[..key.len().min(len)];
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(prefix);
    let n = len - prefix.len();
    let data = &bytes[HEADER..];
    match bytes[1] & 3 {
        RAW => {
            ensure!(data.len() == n, "literal text length mismatch");
            out.extend_from_slice(data);
        }
        ZSTD => {
            ensure!(zstd::zstd_safe::get_frame_content_size(data).ok().flatten() == Some(n as u64)
                && zstd::zstd_safe::find_frame_compressed_size(data).ok() == Some(data.len()),
                "invalid text frame");
            out.extend_from_slice(store::unpack(data)?.as_bytes());
        }
        mode => restore(data, mode == NUMERIC, n, &mut out)?,
    }
    ensure!(out.len() == len && blake3::hash(&out).as_bytes()[..4] == bytes[4..HEADER],
            "short body checksum mismatch");
    Ok(String::from_utf8(out)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(s: &str, title: &str, url: &str) -> Result<Vec<u8>> {
        pack(s, title, url, store::pack(s)?)
    }

    #[test]
    fn frozen_streams_and_all_ascii_bytes() -> Result<()> {
        for (input, mode, expected) in [
            ("A sample of text", PROSE, vec![36,221,40,169,120,126,125,49,83,171,138,94,110]),
            ("12,94,11,45,62,78", NUMERIC, vec![44,193,159,253,57,38,161,101,113,22,18,85,2]),
        ] {
            let (kind, data) = entropy(input.as_bytes(), 256).unwrap();
            assert_eq!(mode, kind);
            assert_eq!(data, expected);
            let mut bytes = Vec::new();
            restore(&data, mode == NUMERIC, input.len(), &mut bytes)?;
            assert_eq!(bytes, input.as_bytes());
        }
        let mut input: Vec<u8> = (0..=127).collect();
        let numeric = b"3,1024;".repeat(100);
        for suffix in [b"".as_slice(), numeric.as_slice()] {
            input.extend_from_slice(suffix);
            let (kind, data) = entropy(&input, 4096).unwrap();
            let mut out = Vec::new();
            restore(&data, kind == NUMERIC, input.len(), &mut out)?;
            assert_eq!(out, input);
            for cut in 0..data.len() {
                assert!(restore(&data[..cut], kind == NUMERIC, input.len(), &mut Vec::new()).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn metadata_and_legacy_frames() -> Result<()> {
        let url = "https://weather.example/measurements";
        let title = "Rainfall summary for September";
        let full = "古い記事と新しい記事の一覧".repeat(60);
        for input in [
            String::new(), title.to_owned(), url.to_owned(), title[..12].to_owned(),
            format!("{title}\nبغداد 10 mm"), format!("{url}\n雨"),
            format!("{title}\n{}", "storm expected ".repeat(80)),
            "short\0body".into(), "x".repeat(1536), full,
        ] {
            let old = store::pack(&input)?;
            assert_eq!(unpack(&old, title, url)?, input);
            let new = encode(&input, title, url)?;
            assert!(new == old || new.len() < old.len());
            assert_eq!(unpack(&new, title, url)?, input);
            if input.len() > MAX_LEN { assert_eq!(new, old); }
        }
        let new = encode(title, title, url)?;
        assert_eq!(new.len(), HEADER);
        assert!(unpack(&new, "Different title", url).is_err());
        Ok(())
    }

    #[test]
    fn rejects_malformed_records() -> Result<()> {
        for input in ["An article about data and travel.", "2026/11/03 15:01:08 0546856700"] {
            let data = encode(input, "", "")?;
            assert_eq!(data[0], TAG);
            for n in 1..data.len() {
                assert!(unpack(&data[..n], "", "").is_err());
            }
            let mut bad = data.clone();
            bad[4] ^= 1;
            assert!(unpack(&bad, "", "").is_err());
            bad[2..4].fill(0xff);
            assert!(unpack(&bad, "", "").is_err());
        }
        Ok(())
    }

    #[test]
    #[ignore = "diagnostic release benchmark for display bodies"]
    fn measure_text_codec() -> Result<()> {
        use std::{hint::black_box, time::{Duration, Instant}};
        let samples: Vec<_> = (0..128).map(|i| {
            let url = format!("https://site{}.example/observations/{i}", i % 7);
            let title = format!("Field observations at station {i}");
            let text = match i % 4 {
                0 => format!("{title}\nThe first survey was completed in October. The next visit will cover the northern valley and stations farther downstream."),
                1 => (0..42).map(|j| format!("{}:{},", i + j, (i * 269 + j * 51) % 5031)).collect::<String>(),
                2 => format!("{title}\n{}", "قياس درجة الحرارة اليومية ".repeat(30)),
                _ => format!("A reference guide to the public weather service. Links to regional forecasts and hourly summaries for district {i}."),
            };
            (text, title, url)
        }).collect();
        let old = samples.iter().map(|(s, _, _)| store::pack(s)).collect::<Result<Vec<_>>>()?;
        let new = samples.iter().map(|(s, t, u)| encode(s, t, u)).collect::<Result<Vec<_>>>()?;
        for ((s, t, u), data) in samples.iter().zip(&new) {
            assert_eq!(&unpack(data, t, u)?, s);
        }
        let mut times = [[Duration::ZERO; 2]; 2];
        for round in 0..64 {
            for mode in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                for (s, t, u) in &samples {
                    black_box(if mode == 0 { store::pack(s)? } else { encode(s, t, u)? });
                }
                times[mode][0] += start.elapsed();
                let start = Instant::now();
                for (i, (_, t, u)) in samples.iter().enumerate() {
                    black_box(if mode == 0 { store::unpack(&old[i])? } else { unpack(&new[i], t, u)? });
                }
                times[mode][1] += start.elapsed();
            }
        }
        for (mode, frames) in [old, new].iter().enumerate() {
            let bytes: usize = frames.iter().map(Vec::len).sum();
            let [write, read] = times[mode].map(|t| (samples.len() * 64) as f64 / t.as_secs_f64());
            println!("TEXT mode={mode} bytes={bytes} pack/s={write:.0} unpack/s={read:.0}");
        }
        Ok(())
    }
}
