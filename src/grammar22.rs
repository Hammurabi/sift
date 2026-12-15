//! A lossless second encoding of an inverted range. Predict one successor
//! for each symbol, verify every occurrence, then repeat on the resulting
//! phrase symbols. Pairs can recursively cover up to 32 adjacent tokens.
//!
//! The on-disk grammar is inverted at build time. Store each selected
//! phrase's start coordinates once. Its terminal lists refer back to those
//! starts with the exact offsets given by the parse tree. Unmatched sites
//! remain ordinary postings. Expanding one list reconstructs all its
//! original positions without parsing neighboring words or other pages.
//! Matching across two rules is therefore the same as within a rule.
use super::position;
use anyhow::{ensure, Context, Result};
use std::cmp::Reverse;
use std::collections::BTreeMap;

type Rows = Vec<(u32, Vec<u32>)>;
type Columns = Vec<(String, Vec<u8>)>;
const FIELD: u32 = 30;
const OFFSET: u32 = (1 << FIELD) - 1;
const MAGIC: &[u8] = b"GR22";
// An impossible direct header, distinct from the split-stream marker.
const LINK: &[u8] = &[3, 255, 255];
const DEPTH: usize = 5;
const WIDTH: usize = 1 << DEPTH;
const MAX_RULES: usize = (1 << 16) / WIDTH;
const MAX_SHARED: usize = 128 << 10;
const MAX_CELLS: usize = 8 << 20;
const MIN_SITES: usize = 12;

// IDs 1..base name literals, larger IDs are pairs of older symbols.
// Zero represents an unmodeled token and always breaks adjacency.
struct Pair {
    left: u32,
    right: u32,
    width: u32,
}

fn span(id: u32, base: usize, rules: &[Pair]) -> u32 {
    if (id as usize) < base { 1 } else { rules[id as usize - base].width }
}

fn leaves(id: u32, base: usize, rules: &[Pair], out: &mut Vec<usize>) {
    if (id as usize) < base {
        out.push(id as usize - 1);
    } else {
        let pair = &rules[id as usize - base];
        leaves(pair.left, base, rules, out);
        leaves(pair.right, base, rules, out);
    }
}

#[derive(Clone, Copy, Default)]
struct Vote { next: u32, count: u32, selected: u32 }

fn parse(fields: &mut [Vec<u32>], base: usize) -> Vec<Pair> {
    let mut rules = Vec::new();
    for _ in 0..DEPTH {
        // Majority vote nominates a likely successor in bounded space.
        // Votes are never treated as evidence. Count actual matches on
        // the next pass, then replace only nonoverlapping exact pairs.
        let mut votes = vec![Vote::default(); base + rules.len()];
        for field in fields.iter() {
            for pair in field.windows(2) {
                if pair[0] == 0 || pair[1] == 0 { continue; }
                let v = &mut votes[pair[0] as usize];
                if v.count == 0 { v.next = pair[1]; }
                if pair[1] == v.next { v.count += 1; } else { v.count -= 1; }
            }
        }
        for v in &mut votes { v.count = 0; }
        for field in fields.iter() {
            for pair in field.windows(2) {
                let v = &mut votes[pair[0] as usize];
                if pair[1] != 0 && pair[1] == v.next { v.count += 1; }
            }
        }
        let mut candidates = votes.iter().enumerate()
            .filter(|(_, v)| v.count as usize >= MIN_SITES)
            .map(|(i, v)| (Reverse(v.count), i)).collect::<Vec<_>>();
        if candidates.is_empty() { break; }
        if candidates.len() > MAX_RULES {
            candidates.select_nth_unstable(MAX_RULES);
            candidates.truncate(MAX_RULES);
        }
        for (_, i) in candidates {
            let v = &mut votes[i];
            v.selected = (base + rules.len()) as u32;
            let width = span(i as u32, base, &rules) + span(v.next, base, &rules);
            rules.push(Pair { left: i as u32, right: v.next, width });
        }
        for field in fields.iter_mut() {
            let (mut src, mut dst) = (0, 0);
            while src < field.len() {
                let w = field[src];
                let v = votes[w as usize];
                if v.selected != 0 && field.get(src + 1) == Some(&v.next) {
                    field[dst] = v.selected;
                    src += 2;
                } else {
                    field[dst] = w;
                    src += 1;
                }
                dst += 1;
            }
            field.truncate(dst);
        }
    }
    rules
}

fn coordinate(doc: u32, pos: u32) -> u64 {
    (u64::from(doc) << 32) | u64::from(pos)
}

// The temporary spelling of a coordinate also preserves the required
// document, field, offset sort order.
fn group(sorted: &[u64]) -> Rows {
    let mut rows = Rows::new();
    for &site in sorted {
        let doc = (site >> 32) as u32;
        if let Some((id, positions)) = rows.last_mut() {
            if *id == doc {
                positions.push(site as u32);
                continue;
            }
        }
        rows.push((doc, vec![site as u32]));
    }
    rows
}

// Exclude singletons and very short lists only from dictionary training.
// Their positions and original postings still appear verbatim in the file.
fn templates(lens: &[u32], columns: &[(String, Vec<u8>)])
    -> Result<(Vec<u8>, BTreeMap<usize, Vec<u16>>)>
{
    let base = columns.len() + 1;
    let mut fields = vec![Vec::<u32>::new(); lens.len() * 3];
    let mut allocated = 0usize;
    for (i, (_, raw)) in columns.iter().enumerate() {
        if raw.len() < 8 { continue; }
        for (doc, positions) in position::decode(raw, lens)? {
            for pos in positions {
                let slot = &mut fields[doc as usize * 3 + (pos >> FIELD) as usize];
                let offset = (pos & OFFSET) as usize;
                if offset >= slot.len() {
                    allocated += offset + 1 - slot.len();
                    ensure!(allocated <= MAX_CELLS, "oversized phrase training input");
                    slot.resize(offset + 1, 0);
                }
                ensure!(slot[offset] == 0, "overlapping word coordinates");
                slot[offset] = i as u32 + 1;
            }
        }
    }
    let rules = parse(&mut fields, base);
    let mut starts = vec![Vec::new(); rules.len()];
    for (f, field) in fields.into_iter().enumerate() {
        let mut pos = ((f % 3) as u32) << FIELD;
        for id in field {
            if id as usize >= base {
                starts[id as usize - base].push(coordinate((f / 3) as u32, pos));
            }
            pos += span(id, base, &rules);
        }
    }
    let mut order = starts.iter().enumerate().filter(|(_, s)| s.len() >= MIN_SITES)
        .map(|(i, s)| (Reverse(s.len() * (rules[i].width as usize - 1)), i))
        .collect::<Vec<_>>();
    order.sort_unstable();
    let mut shared = MAGIC.to_vec();
    let mut refs = BTreeMap::<usize, Vec<u16>>::new();
    let mut count = 0;
    for (_, i) in order {
        if count == MAX_RULES { break; }
        let sites = position::encode(&group(&starts[i]), lens.len())?;
        let cost = shared.len() + 5 + sites.len() + (count + 1) * size_of::<Rule>();
        if cost > MAX_SHARED { continue; }
        let mut words = Vec::new();
        leaves((base+i) as u32, base, &rules, &mut words);
        ensure!(words.len() == rules[i].width as usize && words.len() <= WIDTH,
                "invalid recursive symbol");
        shared.push(words.len() as u8);
        shared.extend_from_slice(&(sites.len() as u32).to_le_bytes());
        shared.extend_from_slice(&sites);
        for (offset, word) in words.into_iter().enumerate() {
            refs.entry(word).or_default().push((count * WIDTH + offset) as u16);
        }
        count += 1;
    }
    Ok((shared, refs))
}

struct Rule {
    width: u8,
    sites: Box<[u8]>,
}

pub(super) struct Decoder {
    rules: Box<[Rule]>,
}

impl Decoder {
    pub(super) fn open(shared: &[u8], lens: &[u32]) -> Result<Self> {
        if shared.is_empty() { return Ok(Self { rules: Box::default() }); }
        ensure!(shared.len() <= MAX_SHARED && !lens.is_empty() && lens.len() <= 65536,
                "invalid shared rule extent");
        let mut data = shared.strip_prefix(MAGIC).context("invalid shared rule header")?;
        let mut rules = Vec::new();
        let mut remaining = lens.to_vec();
        let mut used = 0usize;
        while !data.is_empty() {
            ensure!(data.len() >= 5 && rules.len() < MAX_RULES, "invalid shared rule count");
            let width = data[0];
            let size = u32::from_le_bytes(data[1..5].try_into()?) as usize;
            ensure!((2..=WIDTH).contains(&(width as usize)) && size > 0 && size <= data.len()-5,
                    "invalid shared rule length");
            let sites = &data[5..5+size];
            data = &data[5+size..];
            let mut count = 0;
            for (doc, starts) in position::decode(sites, lens)? {
                count += starts.len();
                let mut end = [0; 3];
                for pos in starts {
                    let f = (pos >> FIELD) as usize;
                    let off = pos & OFFSET;
                    let stop = off + u32::from(width);
                    ensure!(off >= end[f] && stop <= lens[doc as usize] && stop <= OFFSET+1,
                            "invalid shared phrase site");
                    end[f] = stop;
                    let room = &mut remaining[doc as usize];
                    *room = room.checked_sub(u32::from(width)).context("excess phrase sites")?;
                    used += width as usize;
                    ensure!(used <= MAX_CELLS, "oversized shared expansion");
                }
            }
            ensure!(count >= MIN_SITES, "insufficient shared support");
            rules.push(Rule { width, sites: sites.into() });
        }
        let decoder = Self { rules: rules.into_boxed_slice() };
        ensure!(!decoder.rules.is_empty() && decoder.bytes() <= MAX_SHARED,
                "invalid shared grammar size");
        Ok(decoder)
    }

    pub(super) fn bytes(&self) -> usize {
        self.rules.len() * size_of::<Rule>() + self.rules.iter().map(|r| r.sites.len()).sum::<usize>()
    }

    // References are sorted by (rule, offset). A repeated word may have
    // several offsets in one template. Decode that template only once.
    fn expand(&self, refs: &[u16], lens: &[u32]) -> Result<Vec<u64>> {
        ensure!(!refs.is_empty() && refs.windows(2).all(|p| p[0] < p[1]),
                "noncanonical phrase references");
        let mut coords = Vec::new();
        for group in refs.chunk_by(|a, b| *a as usize / WIDTH == *b as usize / WIDTH) {
            let rule = self.rules.get(group[0] as usize / WIDTH).context("unknown phrase rule")?;
            ensure!(usize::from(group[group.len()-1]) % WIDTH < rule.width as usize,
                    "invalid phrase offset");
            for (doc, starts) in position::decode(&rule.sites, lens)? {
                for pos in starts {
                    for &key in group {
                        let shift = key as usize % WIDTH;
                        ensure!((pos & OFFSET) as usize + shift < lens[doc as usize] as usize,
                                "shared token outside document");
                        coords.push(coordinate(doc, pos + shift as u32));
                    }
                }
            }
        }
        Ok(coords)
    }

    pub(super) fn decode(&self, raw: &[u8], lens: &[u32]) -> Result<Rows> {
        let Some(data) = raw.strip_prefix(LINK) else { return position::decode(raw, lens); };
        ensure!(data.len() >= 2, "short phrase link");
        let n = u16::from_le_bytes(data[..2].try_into()?) as usize;
        ensure!(n > 0 && n <= (data.len()-2)/2, "invalid phrase link count");
        let refs = data[2..2+n*2].chunks_exact(2)
            .map(|p| u16::from_le_bytes([p[0],p[1]])).collect::<Vec<_>>();
        let mut coords = self.expand(&refs, lens)?;
        let residual = &data[2+n*2..];
        if !residual.is_empty() {
            for (doc, positions) in position::decode(residual, lens)? {
                ensure!(coords.len() + positions.len() <= MAX_CELLS, "oversized phrase residual");
                coords.extend(positions.into_iter().map(|pos| coordinate(doc, pos)));
            }
        }
        coords.sort_unstable();
        ensure!(coords.windows(2).all(|p| p[0] < p[1]), "overlapping phrase links");
        let rows = group(&coords);
        for (i, positions) in &rows {
            let mut ends = [0u32;3];
            for &p in positions { ends[(p >> FIELD) as usize] = (p & OFFSET) + 1; }
            ensure!(ends.iter().map(|&v| u64::from(v)).sum::<u64>() <= u64::from(lens[*i as usize]),
                    "invalid linked field lengths");
        }
        Ok(rows)
    }

    pub(super) fn frequencies(&self, raw: &[u8], lens: &[u32], field: Option<u32>)
        -> Result<Vec<(u32,u32)>>
    {
        if !raw.starts_with(LINK) {
            return crate::posting::frequencies(raw, lens.len(), field);
        }
        ensure!(field.is_none_or(|f| f < 3), "invalid frequency field");
        let mut rows = Vec::new();
        for (doc, positions) in self.decode(raw, lens)? {
            let mut weight = 0u32;
            for pos in positions {
                let f = pos >> FIELD;
                if field.is_none_or(|selected| f == selected) {
                    weight += [5,25,2][f as usize];
                }
            }
            if weight != 0 { rows.push((doc,weight)); }
        }
        Ok(rows)
    }
}

// Direct rows are canonical ground truth. Pair formation is a heuristic,
// never a reason to drop an occurrence. Keep the smaller payload per word
// and charge all rule data before accepting a complete candidate.
pub(super) fn from_columns(lens: &[u32], columns: &[(String, Vec<u8>)])
    -> Result<Option<(Vec<u8>, Columns)>>
{
    let count = lens.iter().map(|&v| u64::from(v)).sum::<u64>();
    if count < (2*MIN_SITES) as u64 || count > MAX_CELLS as u64 ||
        lens.len() > 65_536 || columns.len() > 2_000_000 {
        return Ok(None);
    }
    let (shared, links) = templates(lens, columns)?;
    if links.is_empty() { return Ok(None); }
    let decoder = Decoder::open(&shared, lens)?;
    let mut savings = 0usize;
    let mut replacements = BTreeMap::new();
    for (word, refs) in links {
        let direct = &columns[word].1;
        if refs.len() > u16::MAX as usize || direct.len() <= LINK.len()+2+refs.len()*2 {
            continue;
        }
        let mut predicted = decoder.expand(&refs, lens)?;
        predicted.sort_unstable();
        let mut rows = position::decode(direct, lens)?;
        let mut cursor = 0;
        rows.retain_mut(|(doc, positions)| {
            positions.retain(|&pos| {
                if predicted.get(cursor) == Some(&coordinate(*doc,pos)) {
                    cursor += 1;
                    false
                } else { true }
            });
            !positions.is_empty()
        });
        ensure!(cursor == predicted.len(), "grammar generated a spurious position");
        let mut raw = LINK.to_vec();
        raw.extend_from_slice(&(refs.len() as u16).to_le_bytes());
        for key in refs { raw.extend_from_slice(&key.to_le_bytes()); }
        if !rows.is_empty() { raw.extend(position::encode(&rows, lens.len())?); }
        if raw.len() >= direct.len() { continue; }
        savings += direct.len() - raw.len();
        replacements.insert(word, raw);
    }
    if savings <= shared.len() { return Ok(None); }
    let mut output = Vec::with_capacity(columns.len());
    for (i, (word, direct)) in columns.iter().enumerate() {
        let bytes = if let Some(raw) = replacements.remove(&i) {
            ensure!(decoder.decode(&raw, lens)? == position::decode(direct, lens)?,
                    "recursive posting round trip mismatch");
            raw
        } else { direct.clone() };
        output.push((word.clone(), bytes));
    }
    Ok(Some((shared,output)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::super::Doc;

    #[test]
    fn predicted_templates_preserve_all_offsets_and_exceptions() -> Result<()> {
        // Vary the starting offset so the direct codec cannot predict
        // every position using a single constant column.
        let mut docs = Vec::new();
        let mut bodies = Vec::new();
        for i in 0..416usize {
            let prefix = format!("{} ", i).repeat(i*37%91 + 1);
            let extra = if i%7 == 0 { " science science beta" } else { "" };
            let template = concat!("science science physics history gamma alpha beta ",
                                   "delta sigma epsilon zeta tau rho violet red earth orange blue green ",
                                   "black white gold silver copper");
            bodies.push(format!("{prefix}{template}{extra}"));
            docs.push(Doc {
                title: format!("جامعة بغداد {}", i),
                url: format!("https://example.test/a/{i}"),
                ..Doc::default()
            });
        }
        let (original, lens) = position::build_count(&docs, &bodies)?;
        let (shared, columns) = from_columns(&lens, &original)?.expect("templates should win");
        let decoder = Decoder::open(&shared, &lens)?;
        assert!(decoder.bytes() <= MAX_SHARED);
        assert!(decoder.rules.iter().any(|r| r.width >= 4));
        assert!(columns.iter().any(|(_,b)| b.starts_with(LINK)));
        let total = |v:&Columns| v.iter().map(|x|x.1.len()).sum::<usize>();
        assert!(total(&columns)+shared.len() < total(&original));
        for ((key, raw), (word, direct)) in columns.iter().zip(&original) {
            assert_eq!(key, word);
            assert_eq!(decoder.decode(raw, &lens)?, position::decode(direct, &lens)?);
            for f in [None, Some(0), Some(1), Some(2)] {
                assert_eq!(decoder.frequencies(raw, &lens, f)?,
                           crate::posting::frequencies(direct, lens.len(), f)?);
            }
        }
        assert!(Decoder::open(&shared[..shared.len()-1],&lens).is_err());
        assert!(Decoder::open(&shared,&vec![1; lens.len()]).is_err());
        let unknown = [3,255,255,1,0,255,255];
        assert!(decoder.decode(&unknown,&lens).is_err());
        assert!(decoder.decode(&[3,255,255,2,0,0,0,0,0],&lens).is_err());
        Ok(())
    }

    #[test]
    fn sparse_input_never_pays_a_per_word_tag() -> Result<()> {
        let lens = vec![1; 32];
        let mut columns = Vec::new();
        for id in 0..32 {
            columns.push((format!("word{id:03}"), position::encode(&[(id,vec![0])],32)?));
        }
        assert!(from_columns(&lens, &columns)?.is_none());
        let decoder = Decoder::open(&[], &lens)?;
        for (i, (_, raw)) in columns.iter().enumerate() {
            assert_eq!(decoder.decode(raw, &lens)?, [(i as u32, vec![0])]);
        }
        Ok(())
    }
}
