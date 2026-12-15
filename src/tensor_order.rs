//! Reversible token order for immutable snapshots. A row is a mode byte,
//! token count, sorted (delta ID, frequency) pairs, framed order and framed
//! surface patch. Compression and integrity checks belong to the outer page.
//!
//! In mode k, each 32 * 2^k token window has 2^k interleaved stripes.
//! The low bits of each occurrence's stripe ID give its absolute position
//! modulo 2^k. Those bits serve both phrase filtering and reconstruction.
//! Within each stripe, store the exact rank among distinct permutations of
//! its multiset. Even 32! * 32 fits in u128. No floating-point arithmetic.
use anyhow::{bail, ensure, Context, Result};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

const MAX_TEXT: usize = 2 * 1024 * 1024;
const WIDTH: usize = 32;
const GAP: u8 = 7;
const AUTO: u8 = 255;

fn spans(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut begin = None;
    text.char_indices().chain(std::iter::once((text.len(), ' '))).filter_map(move |(i, c)| {
        if c.is_alphanumeric() || c == '_' {
            begin.get_or_insert(i);
            None
        } else {
            begin.take().map(|start| (start, &text[start..i]))
        }
    })
}

pub(crate) fn words(text: &str) -> Vec<String> {
    spans(text).map(|(_, token)| token.to_lowercase()).collect()
}

fn put(out: &mut Vec<u8>, mut x: u64) {
    while x >= 128 {
        out.push(x as u8 | 128);
        x >>= 7;
    }
    out.push(x as u8);
}

fn frame(out: &mut Vec<u8>, data: &[u8]) {
    put(out, data.len() as u64);
    out.extend_from_slice(data);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8> {
        let (&b, rest) = self.0.split_first().context("truncated tensor row")?;
        self.0 = rest;
        Ok(b)
    }

    fn number(&mut self) -> Result<u64> {
        // The largest value is a 32-bit term delta plus a frequency flag.
        let mut x = 0u64;
        for shift in (0..35).step_by(7) {
            let b = self.byte()?;
            x |= u64::from(b & 127) << shift;
            if b < 128 {
                ensure!(shift == 0 || b != 0, "noncanonical tensor integer");
                return Ok(x);
            }
        }
        bail!("oversized tensor integer")
    }

    fn len(&mut self) -> Result<usize> {
        Ok(usize::try_from(self.number()?)?)
    }

    fn frame(&mut self) -> Result<&'a [u8]> {
        let size = self.len()?;
        ensure!(size <= self.0.len(), "truncated tensor frame");
        let (data, rest) = self.0.split_at(size);
        self.0 = rest;
        Ok(data)
    }

    fn string(&mut self) -> Result<&'a str> {
        Ok(std::str::from_utf8(self.frame()?)?)
    }
}

// Default surface is the lowercased word with one preceding space, except
// at position zero. Encode only deviations and retain the final gap verbatim.
const GAPS: [&str; 11] = ["", ", ", ". ", " (", "-", "، ", "\n", "), ", ") ", "'", "/"];

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    let mut out = String::new();
    if let Some(first) = chars.next() {
        out.extend(first.to_uppercase());
    }
    out.push_str(chars.as_str());
    out
}

fn default_gap(i: usize) -> &'static str {
    if i == 0 { "" } else { " " }
}

fn patch(text: &str, n: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let (mut end, mut next, mut seen) = (0, 0, 0);
    for (i, (start, token)) in spans(text).enumerate() {
        let gap = &text[end..start];
        seen += 1;
        end = start + token.len();
        let lower = token.to_lowercase();
        let shape = if lower == token { 0 }
            else if capitalized(&lower) == token { 1 }
            else if lower.to_uppercase() == token { 2 }
            else { 3 };
        let g = if gap == default_gap(i) { 0 }
            else { 1 + GAPS.iter().position(|&s| s == gap).unwrap_or(GAPS.len()) };
        if shape != 0 || g != 0 {
            put(&mut out, (((i - next) << 6) | (g << 2) | shape) as u64);
            if g > GAPS.len() { frame(&mut out, gap.as_bytes()); }
            if shape == 3 { frame(&mut out, token.as_bytes()); }
            next = i + 1;
        }
    }
    ensure!(seen == n, "token IDs do not match tensor token count");
    put(&mut out, 0);
    out.extend_from_slice(text[end..].as_bytes());
    Ok(out)
}

fn append(out: &mut String, s: &str) -> Result<()> {
    ensure!(s.len() <= MAX_TEXT - out.len(), "oversized tensor text");
    out.push_str(s);
    Ok(())
}

fn surface(ids: &[u32], vocab: &[String], data: &[u8]) -> Result<String> {
    let mut input = Reader(data);
    let mut out = String::new();
    let mut i = 0;
    loop {
        let event = input.len()?;
        let stop = if event == 0 { ids.len() } else {
            ensure!(event & 63 != 0 && event >> 6 < ids.len() - i, "invalid surface event");
            i + (event >> 6)
        };
        while i < stop {
            append(&mut out, default_gap(i))?;
            append(&mut out, vocab.get(ids[i] as usize).context("unknown tensor term")?)?;
            i += 1;
        }
        if event == 0 {
            append(&mut out, std::str::from_utf8(input.0)?)?;
            return Ok(out);
        }
        let g = (event >> 2) & 15;
        let gap = if g == 0 { default_gap(i) }
            else if g == GAPS.len() + 1 { input.string()? }
            else { *GAPS.get(g - 1).context("invalid tensor gap")? };
        append(&mut out, gap)?;
        let word = vocab.get(ids[i] as usize).context("unknown tensor term")?;
        // Lowercasing may expand a scalar (e.g. capital dotted I).
        ensure!(word.len() <= MAX_TEXT * 3, "oversized tensor term");
        match event & 3 {
            0 => append(&mut out, word)?,
            1 => append(&mut out, &capitalized(word))?,
            2 => append(&mut out, &word.to_uppercase())?,
            _ => {
                let literal = input.string()?;
                ensure!(literal.len() <= MAX_TEXT && literal.to_lowercase() == *word,
                    "surface literal mismatch");
                append(&mut out, literal)?;
            }
        }
        i += 1;
    }
}

#[derive(Default)]
struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    fn push(&mut self, mut value: u128, mut width: usize) {
        while width > 0 {
            let offset = self.pos % 8;
            let take = width.min(8 - offset);
            if offset == 0 { self.data.push(0); }
            self.data[self.pos / 8] |= ((value & ((1 << take) - 1)) as u8) << offset;
            self.pos += take;
            width -= take;
            value >>= take;
        }
    }
}

fn read_bits(data: &[u8], pos: &mut usize, width: usize) -> Result<u128> {
    let mut value = 0;
    let mut shift = 0;
    while shift < width {
        let offset = *pos % 8;
        let take = (width - shift).min(8 - offset);
        let b = *data.get(*pos / 8).context("truncated tensor order")?;
        value |= (u128::from(b >> offset) & ((1 << take) - 1)) << shift;
        *pos += take;
        shift += take;
    }
    Ok(value)
}

fn bit_width(choices: u128) -> usize {
    (128 - (choices - 1).leading_zeros()) as usize
}

// Each bag is sorted and has at most WIDTH entries. Removing a word with
// multiplicity f leaves exactly (ways * f) / n possible suffixes.
fn permutations(bag: &[u32]) -> u128 {
    let mut ways = 1u128;
    let mut run = 0;
    for (i, &id) in bag.iter().enumerate() {
        if i == 0 || bag[i - 1] != id { run = 0; }
        run += 1;
        ways = ways * (i + 1) as u128 / run;
    }
    ways
}

fn remove(bag: &mut Vec<u32>, ways: &mut u128, id: u32) -> u128 {
    let left = bag.len() as u128;
    let below = bag.partition_point(|&x| x < id);
    let count = bag[below..].partition_point(|&x| x == id);
    let skip = *ways * below as u128 / left;
    *ways = *ways * count as u128 / left;
    bag.remove(below);
    skip
}

fn ranked(ids: &[u32], sorted: &[(u32, usize)], k: u8) -> Vec<u8> {
    let m = 1usize << k;
    let windows = ids.len().div_ceil(WIDTH * m);
    let width = bit_width((windows * m).max(1) as u128);
    let mut bits = Bits::default();
    for &(_, pos) in sorted {
        let stripe = pos / (WIDTH * m) * m + pos % m;
        bits.push(stripe as u128, width);
    }
    let mut bag = Vec::with_capacity(WIDTH);
    for window in ids.chunks(WIDTH * m) {
        for s in 0..m.min(window.len()) {
            let stripe = window[s..].iter().step_by(m).copied();
            bag.extend(stripe.clone());
            bag.sort_unstable();
            let mut ways = permutations(&bag);
            let width = bit_width(ways);
            let mut rank = 0;
            for id in stripe {
                rank += remove(&mut bag, &mut ways, id);
            }
            bits.push(rank, width);
        }
    }
    bits.data
}

/// IDs must be parallel to words(text), using the snapshot's vocabulary.
/// Mode 255 minimizes the uncompressed order bytes. Byte zero reports the
/// selected mode (0..=6 for ranks or 7 for gap-coded absolute positions).
pub(crate) fn encode(text: &str, ids: &[u32], bits: u8) -> Result<Vec<u8>> {
    ensure!(bits <= GAP || bits == AUTO, "invalid tensor mode");
    ensure!(text.len() <= MAX_TEXT && ids.len() <= MAX_TEXT / 2, "oversized tensor document");
    let display = patch(text, ids.len())?;
    let mut sorted: Vec<_> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
    sorted.sort_unstable();
    let mut out = vec![bits];
    put(&mut out, ids.len() as u64);
    let mut gaps = Vec::new();
    let (mut start, mut base) = (0, 0u64);
    while start < sorted.len() {
        let id = sorted[start].0;
        let mut end = start;
        let mut next = 0;
        while end < sorted.len() && sorted[end].0 == id {
            if bits == AUTO || bits == GAP {
                put(&mut gaps, (sorted[end].1 - next) as u64);
                next = sorted[end].1 + 1;
            }
            end += 1;
        }
        let count = end - start;
        put(&mut out, ((u64::from(id) - base) << 1) | (count > 1) as u64);
        if count > 1 { put(&mut out, (count - 2) as u64); }
        base = u64::from(id) + 1;
        start = end;
    }
    let order = if bits == AUTO {
        let mut best = gaps;
        out[0] = GAP;
        for k in 0..GAP {
            // The residues alone cost at least k bits per token.
            if ids.len() * k as usize > best.len() * 8 { break; }
            let candidate = ranked(ids, &sorted, k);
            // At equal byte size prefer a larger phrase modulus.
            if candidate.len() <= best.len() {
                best = candidate;
                out[0] = k;
            }
        }
        best
    } else if bits == GAP { gaps } else { ranked(ids, &sorted, bits) };
    frame(&mut out, &order);
    frame(&mut out, &display);
    Ok(out)
}

struct Row<'a> {
    mode: u8,
    n: usize,
    terms: Vec<(u32, u32)>,
    order: &'a [u8],
    patch: &'a [u8],
}

fn parse(blob: &[u8]) -> Result<Row<'_>> {
    ensure!(blob.len() <= MAX_TEXT * 16, "oversized tensor row");
    let mut input = Reader(blob);
    let mode = input.byte()?;
    ensure!(mode <= GAP, "invalid stored tensor mode");
    let n = input.len()?;
    ensure!(n <= MAX_TEXT / 2, "oversized tensor sequence");
    let mut terms = Vec::new();
    let (mut remaining, mut base) = (n, 0u64);
    while remaining > 0 {
        let code = input.number()?;
        let id = u32::try_from(base + (code >> 1))?;
        let count = if code & 1 == 0 { 1 } else { input.number()? + 2 };
        ensure!(count <= remaining as u64, "invalid tensor frequency");
        terms.push((id, count as u32));
        remaining -= count as usize;
        base = u64::from(id) + 1;
    }
    let order = input.frame()?;
    let patch = input.frame()?;
    ensure!(input.0.is_empty() && !patch.is_empty(), "invalid tensor frames");
    Ok(Row { mode, n, terms, order, patch })
}

pub(crate) fn counts(blob: &[u8]) -> Result<Vec<(u32, u32)>> {
    Ok(parse(blob)?.terms)
}

fn possible(query: &[u32], masks: &HashMap<u32, u64>, m: usize) -> bool {
    let mut starts = u64::MAX >> (64 - m);
    for (i, id) in query.iter().enumerate() {
        let mask = masks.get(id).copied().unwrap_or(0);
        let offset = i % m;
        starts &= if offset == 0 { mask } else {
            (mask >> offset) | (mask << (m - offset))
        };
        if starts == 0 { return false; }
    }
    true
}

// Keep gap validation shared with display decoding. Each term is an
// independently restartable gap stream, even though its size is implicit.
fn gaps<'a>(
    row: &Row<'a>,
    mut visit: impl FnMut(u32, usize),
    mut stream: impl FnMut(u32, &'a [u8]) -> Result<()>,
) -> Result<()> {
    let mut input = Reader(row.order);
    let mut seen = vec![0u64; row.n.div_ceil(64)];
    for &(id, count) in &row.terms {
        let start = input.0;
        let mut next = 0;
        for _ in 0..count {
            let gap = input.len()?;
            ensure!(gap < row.n - next, "invalid tensor position");
            let p = next + gap;
            let bit = 1u64 << (p % 64);
            ensure!(seen[p / 64] & bit == 0, "duplicate tensor position");
            seen[p / 64] |= bit;
            visit(id, p);
            next = p + 1;
        }
        stream(id, &start[..start.len() - input.0.len()])?;
    }
    ensure!(input.0.is_empty(), "trailing tensor positions");
    Ok(())
}

// Mark only stripes containing a query term. Read their fixed-width
// directory entries directly, skipping all other terms. A match containing
// query[a] in window w can start up to a tokens before w and end up to
// query.len()-1-a tokens after it. Union these ranges for the rarest term.
fn select_stripes(row: &Row<'_>, query: &[u32]) -> Result<Option<Vec<u64>>> {
    let m = 1usize << row.mode;
    let size = WIDTH * m;
    let windows = row.n.div_ceil(size);
    let width = bit_width((windows * m).max(1) as u128);
    let mut masks = HashMap::new();
    let mut rare = (u32::MAX, 0usize);
    for (i, &id) in query.iter().enumerate() {
        let Ok(at) = row.terms.binary_search_by_key(&id, |t| t.0) else { return Ok(None) };
        rare = rare.min((row.terms[at].1, i));
        masks.insert(id, 0u64);
    }
    let a = rare.1;
    let mut selected = vec![0u64; windows];
    let mut anchor = vec![false; windows];
    let mut pos = 0;
    for &(id, count) in &row.terms {
        let Some(mask) = masks.get_mut(&id) else {
            pos += count as usize * width;
            continue;
        };
        for _ in 0..count {
            let s = read_bits(row.order, &mut pos, width)? as usize;
            ensure!(s < windows * m, "invalid tensor stripe");
            let bit = 1u64 << (s % m);
            *mask |= bit;
            selected[s / m] |= bit;
            if id == query[a] { anchor[s / m] = true; }
        }
    }
    if !possible(query, &masks, m) { return Ok(None); }
    let before = a.div_ceil(size);
    let after = (query.len() - 1 - a).div_ceil(size);
    let mut end = 0;
    for (w, &hit) in anchor.iter().enumerate() {
        if !hit { continue; }
        let begin = w.saturating_sub(before);
        if begin > end { selected[end..begin].fill(0); }
        end = (w + 1 + after).min(windows);
    }
    selected[end..].fill(0);
    Ok(Some(selected))
}

// The byte format has no rank offsets. Compute all stripe widths from the
// sorted term stream, keeping actual bags only for stripes we will unrank.
#[derive(Clone, Default)]
struct Stripe {
    ways: u128,
    last: u32,
    len: u8,
    run: u8,
    bag: Vec<u32>,
}

fn walk_ranked(
    row: &Row<'_>, selected: Option<&[u64]>,
    mut visit: impl FnMut(usize, u32),
) -> Result<usize> {
    let m = 1usize << row.mode;
    let size = WIDTH * m;
    let stripes = row.n.div_ceil(size) * m;
    let width = bit_width(stripes.max(1) as u128);
    ensure!(width * row.n <= row.order.len() * 8, "truncated tensor residues");
    let mut index = vec![Stripe::default(); stripes];
    let mut pos = 0;
    for &(id, count) in &row.terms {
        for _ in 0..count {
            let s = read_bits(row.order, &mut pos, width)? as usize;
            let stripe = index.get_mut(s).context("invalid tensor stripe")?;
            ensure!((stripe.len as usize) < WIDTH, "overfull tensor stripe");
            if stripe.len == 0 { stripe.ways = 1; }
            stripe.len += 1;
            stripe.run = if stripe.last == id { stripe.run + 1 } else { 1 };
            stripe.last = id;
            stripe.ways = stripe.ways * u128::from(stripe.len) / u128::from(stripe.run);
            if selected.is_none_or(|slices| slices[s / m] & (1u64 << (s % m)) != 0) {
                stripe.bag.push(id);
            }
        }
    }
    let mut decoded = 0;
    let mut window = vec![0u32; size.min(row.n)];
    for (w, group) in index.chunks_mut(m).enumerate() {
        let n = (row.n - w * size).min(size);
        let mut live = 0u64;
        for (s, stripe) in group.iter_mut().enumerate() {
            let expected = n.saturating_sub(s).div_ceil(m);
            ensure!(stripe.len as usize == expected, "wrong tensor stripe size");
            if expected == 0 { continue; }
            let mut ways = stripe.ways;
            let mut rank = read_bits(row.order, &mut pos, bit_width(ways))?;
            ensure!(rank < ways, "invalid tensor permutation rank");
            if stripe.bag.is_empty() { continue; }
            live |= 1u64 << s;
            decoded += 1;
            for j in 0..expected {
                let i = (rank * stripe.bag.len() as u128 / ways) as usize;
                let id = stripe.bag[i];
                rank -= remove(&mut stripe.bag, &mut ways, id);
                window[s + j * m] = id;
            }
        }
        if live != 0 {
            for (p, &id) in window[..n].iter().enumerate() {
                if live & (1u64 << (p % m)) != 0 { visit(w * size + p, id); }
            }
        }
    }
    ensure!(pos.div_ceil(8) == row.order.len(), "trailing tensor order");
    if pos % 8 != 0 {
        ensure!(row.order[pos / 8] >> (pos % 8) == 0, "nonzero tensor padding");
    }
    Ok(decoded)
}

pub(crate) fn decode(blob: &[u8], vocab: &[String]) -> Result<String> {
    let row = parse(blob)?;
    let mut ids = vec![0; row.n];
    if row.mode == GAP {
        gaps(&row, |id, p| ids[p] = id, |_, _| Ok(()))?;
    } else {
        walk_ranked(&row, None, |p, id| ids[p] = id)?;
    }
    surface(&ids, vocab, row.patch)
}

// Streaming KMP over absolute positions. A skipped stripe is a gap, never
// an adjacency. Continuous matches may cross any number of window boundaries.
struct Matcher<'a> {
    query: &'a [u32],
    prefix: Vec<usize>,
    matched: usize,
    next: usize,
}

impl<'a> Matcher<'a> {
    fn new(query: &'a [u32]) -> Self {
        let mut prefix = vec![0; query.len()];
        let mut matched = 0;
        for i in 1..query.len() {
            while matched > 0 && query[i] != query[matched] { matched = prefix[matched - 1]; }
            if query[i] == query[matched] { matched += 1; }
            prefix[i] = matched;
        }
        Self { query, prefix, matched: 0, next: 0 }
    }

    fn push(&mut self, p: usize, id: u32) {
        if self.found() { return; }
        if p != self.next { self.matched = 0; }
        self.next = p + 1;
        while self.matched > 0 && id != self.query[self.matched] {
            self.matched = self.prefix[self.matched - 1];
        }
        if id == self.query[self.matched] { self.matched += 1; }
    }

    fn found(&self) -> bool { self.matched == self.query.len() }
}

pub(crate) fn phrase(blob: &[u8], query: &[u32]) -> Result<bool> {
    let row = parse(blob)?;
    if query.is_empty() || query.len() > row.n { return Ok(false); }
    let mut matcher = Matcher::new(query);
    if row.mode == GAP {
        let wanted = query.iter().copied().collect::<std::collections::HashSet<_>>();
        let mut streams = Vec::new();
        let mut queue = BinaryHeap::new();
        gaps(&row, |_, _| {}, |id, bytes| {
            if wanted.contains(&id) {
                let mut src = Reader(bytes);
                queue.push(Reverse((src.len()?, streams.len())));
                streams.push((id, src));
            }
            Ok(())
        })?;
        if streams.len() != wanted.len() { return Ok(false); }
        while let Some(Reverse((p, index))) = queue.pop() {
            let (id, src) = &mut streams[index];
            matcher.push(p, *id);
            if matcher.found() { break; }
            if !src.0.is_empty() { queue.push(Reverse((p + 1 + src.len()?, index))); }
        }
    } else {
        let Some(selected) = select_stripes(&row, query)? else { return Ok(false) };
        walk_ranked(&row, Some(&selected), |p, id| matcher.push(p, id))?;
    }
    Ok(matcher.found())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dictionary(text: &str) -> (Vec<String>, Vec<u32>) {
        let terms = words(text);
        let mut vocab = terms.clone();
        vocab.sort();
        vocab.dedup();
        let ids = terms.iter().map(|w| vocab.binary_search(w).unwrap() as u32).collect();
        (vocab, ids)
    }

    #[test]
    fn exact_surface_and_frequencies() -> Result<()> {
        assert_eq!(words("A_B \tنعم…iPHONE"), ["a_b", "نعم", "iphone"]);
        for text in [
            "", "\n\0🙂\t", "   A, b. C (d)  E / F-G\n", "_ _ _",
            "İSTANBUL İ K ẞ Straße STRASSE ΑΣ ΔΣ ΣA e\u{301} 中文",
            "Hello, Hello، مرحباً بالعالم! SIFT_sEaRcH 🦀\r\n",
        ] {
            let (vocab, ids) = dictionary(text);
            let mut smallest = usize::MAX;
            let expected: Vec<_> = (0..vocab.len() as u32)
                .map(|t| (t, ids.iter().filter(|&&id| id == t).count() as u32)).collect();
            for k in 0..=GAP {
                let blob = encode(text, &ids, k)?;
                smallest = smallest.min(blob.len());
                assert_eq!(blob[0], k);
                assert_eq!(decode(&blob, &vocab)?, text);
                assert_eq!(counts(&blob)?, expected);
                assert!(!phrase(&blob, &[])?);
                assert_eq!(phrase(&blob, &ids)?, !ids.is_empty());
            }
            let best = encode(text, &ids, AUTO)?;
            assert_eq!(best.len(), smallest);
            assert!(best[0] <= GAP);
            assert_eq!(decode(&best, &vocab)?, text);
        }
        Ok(())
    }

    #[test]
    fn exact_order_across_windows_and_repeated_phrases() -> Result<()> {
        let vocab: Vec<_> = (0..80).map(|w| format!("w{w}")).collect();
        let mut ids: Vec<u32> = (0..32).rev().collect(); // rank 32! - 1
        let mut state = 0x2659u32;
        for _ in 32..2117 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            ids.push((state >> 16) % 80);
        }
        ids[126..132].copy_from_slice(&[1, 1, 1, 1, 1, 2]);
        let text = ids.iter().map(|&id| vocab[id as usize].as_str()).collect::<Vec<_>>().join(" ");
        for k in (0..=GAP).chain(std::iter::once(AUTO)) {
            let blob = encode(&text, &ids, k)?;
            assert_eq!(decode(&blob, &vocab)?, text);
            for &boundary in &[32, 64, 128, 256, 512, 1024, 2048] {
                assert!(phrase(&blob, &ids[boundary - 31..boundary + 66])?);
            }
            assert!(phrase(&blob, &[1, 1, 1, 2])?);
            assert!(!phrase(&blob, &[1, 1, 1, 1, 1, 1, 2])?);
            assert!(!phrase(&blob, &[79, u32::MAX])?);
            assert!(phrase(&blob, &ids)?);
        }
        Ok(())
    }

    #[test]
    fn rare_anchor_limits_decoding_without_losing_boundary_hits() -> Result<()> {
        for k in 0..=6 {
            let size = WIDTH << k;
            let mut ids = vec![0u32; 5 * size + 1];
            // The unique 1 lies at the very end of window 1. Occurrences
            // of 2 outside the anchor's range should never be unranked.
            ids[0] = 2;
            ids[2 * size - 1] = 1;
            ids[2 * size] = 2;
            ids[5 * size] = 2;
            let text = ids.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
            let blob = encode(&text, &ids, k)?;
            let row = parse(&blob)?;
            let slices = select_stripes(&row, &[1, 2])?.unwrap();
            let decoded = walk_ranked(&row, Some(&slices), |p, id| assert_eq!(id, ids[p]))?;
            assert_eq!(decoded, 2);
            assert!(phrase(&blob, &[1, 2])?);
            assert!(phrase(&blob, &[0, 0, 1, 2, 0])?);
            assert!(phrase(&blob, &[0, 2])?); // last, partial window
            assert!(!phrase(&blob, &[2, 1])?);
            // A residue-compatible decoy on the far side of the boundary.
            ids[2 * size] = 0;
            ids[2 * size + (1usize << k)] = 2;
            let text = ids.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
            assert!(!phrase(&encode(&text, &ids, k)?, &[1, 2])?);
        }
        Ok(())
    }

    #[test]
    fn overlapping_matches_and_missing_positions_are_not_concatenated() -> Result<()> {
        let mut ids = vec![0u32; 165];
        ids[65] = 1;
        ids[129] = 2;
        let text = ids.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
        for k in 0..=GAP {
            let blob = encode(&text, &ids, k)?;
            // At k=0 each 64-token phrase spans three arithmetic windows,
            // with the rare anchor near opposite ends in the two cases.
            assert!(phrase(&blob, &ids[3..67])?);
            assert!(phrase(&blob, &ids[63..127])?);
            assert!(!phrase(&blob, &[1, 2])?);
            assert!(!phrase(&blob, &[0, 1, 0, 2])?);
            assert!(!phrase(&blob, &vec![0; 66])?);
            assert!(phrase(&blob, &vec![0; 65])?);
        }
        Ok(())
    }

    #[test]
    fn residue_filter_is_only_a_necessary_condition() -> Result<()> {
        let blob = encode("a x x b", &[0, 2, 2, 1], 1)?;
        let row = parse(&blob)?;
        assert!(select_stripes(&row, &[0, 0])?.is_none()); // incompatible residues
        assert!(select_stripes(&row, &[0, 1])?.is_some()); // compatible but separated
        assert!(!phrase(&blob, &[0, 1])?);
        assert!(phrase(&blob, &[0, 2, 2, 1])?);
        let max_id = encode("x x", &[u32::MAX, u32::MAX], 6)?;
        assert_eq!(counts(&max_id)?, vec![(u32::MAX, 2)]);
        assert!(phrase(&max_id, &[u32::MAX; 2])?);
        Ok(())
    }

    #[test]
    fn invalid_rows_fail_without_panicking() -> Result<()> {
        let (vocab, ids) = dictionary("a b c");
        let blob = encode("a b c", &ids, 0)?;
        for len in 0..blob.len() {
            assert!(decode(&blob[..len], &vocab).is_err());
            assert!(phrase(&blob[..len], &[0]).is_err());
        }
        assert!(decode(&blob, &[]).is_err());
        assert!(encode("a b c", &ids[..2], 0).is_err());
        assert!(encode("a b c", &ids, 8).is_err());
        assert!(encode(&" ".repeat(MAX_TEXT + 1), &[], 0).is_err());
        assert!(counts(&[0, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err());
        // Mode, n, three singleton entries, order length, rank, patch length, patch.
        for rank in [6, 7, 8, 255] {
            assert!(decode(&[0, 3, 0, 0, 0, 1, rank, 1, 0], &vocab).is_err());
        }
        assert!(decode(&[GAP, 2, 0, 0, 2, 0, 0, 1, 0], &vocab).is_err());
        assert!(decode(&[1, 2, 0, 0, 1, 0, 1, 0], &vocab).is_err());
        assert!(decode(&[0, 0, 0, 2, 0, 0xff], &vocab).is_err());
        Ok(())
    }
}
