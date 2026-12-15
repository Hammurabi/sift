//! Conditional Atlas postings. Each input names earlier complete operands.
//! Encode in document space for patches or in a related list's ordinal
//! space for subsets. Every surviving ordinal retains its integer weight.
use crate::codec16;
use anyhow::{bail, ensure, Context, Result};
use std::collections::BTreeMap;

type Row = (u32, u32);
type Dict = BTreeMap<String, Vec<Row>>;

const DIRECT: u8 = 0;
const PATCH: u8 = 1;
const SUBSET: u8 = 2;
const QUOTE_PATCH: u8 = 3;
const QUOTE_SUBSET: u8 = 4;
const FIELD: u8 = 5;
const PHRASE: u8 = 6;
const QUOTE_SPLIT: u8 = 7;
const MAX_PARENT: usize = 512;

fn check(rows: &[Row], universe: u32) -> Result<()> {
    ensure!(universe <= 1_000_000 && rows.len() <= universe as usize
        && rows.iter().all(|&(i,w)| i < universe && w > 0)
        && rows.windows(2).all(|p| p[0].0 < p[1].0), "invalid Atlas operand");
    Ok(())
}

fn field(key: &str) -> Option<(&str, u32)> {
    let (word, weight) = if let Some(word) = key.strip_prefix(":1") {
        (word, 25)
    } else {
        (key.strip_prefix(":2")?, 2)
    };
    (!word.is_empty() && !word.contains(' ')).then_some((word, weight))
}

fn words(key: &str) -> Option<Vec<&str>> {
    let terms = key.strip_prefix('^')?.split(' ').take(4).collect::<Vec<_>>();
    ((2..=3).contains(&terms.len()) && terms.iter().all(|s| !s.is_empty())).then_some(terms)
}

// Decode the link but do not chase it. Explicit parents are identified
// by their full keys, never by a lossy fingerprint. The empty key is
// reserved for exact predictions reconstructed from retained quotations.
fn split<'a>(key: &'a str, bytes: &'a [u8]) -> Result<(u8, Vec<&'a str>, &'a [u8])> {
    let (&mode, mut body) = bytes.split_first().context("missing Atlas codec tag")?;
    let deps = match mode {
        DIRECT | QUOTE_PATCH | QUOTE_SUBSET | QUOTE_SPLIT => vec![],
        PATCH | SUBSET => {
            ensure!(body.len() >= 2, "short Atlas parent header");
            let n = u16::from_le_bytes([body[0], body[1]]) as usize;
            ensure!((1..=MAX_PARENT).contains(&n) && body.len() >= 2+n,
                    "invalid Atlas parent length");
            let parent = std::str::from_utf8(&body[2..2+n])?;
            body = &body[2+n..];
            vec![parent]
        },
        FIELD => vec![field(key).context("invalid Atlas field key")?.0],
        PHRASE => words(key).context("invalid Atlas phrase key")?,
        _ => bail!("unknown Atlas codec"),
    };
    ensure!(!key.is_empty() && !body.is_empty() && !deps.contains(&key),
            "invalid Atlas link or payload");
    Ok((mode, deps, body))
}

#[allow(dead_code)]
pub(crate) fn parents<'a>(key: &'a str, bytes: &'a [u8]) -> Result<Vec<&'a str>> {
    Ok(split(key, bytes)?.1)
}

// The sorted support of the rarest operand is always an upper bound.
// Scan small/equally sized lists together, or probe a much larger list.
fn intersection(parts: &[&str], previous: &Dict, n: u32) -> Result<Vec<Row>> {
    let mut operands = Vec::new();
    for &part in parts {
        let v = previous.get(part).context("missing Atlas phrase operand")?;
        check(v, n)?;
        operands.push(v);
    }
    operands.sort_unstable_by_key(|r| r.len());
    let mut support = operands[0].to_vec();
    for operand in &operands[1..] {
        if support.is_empty() { break; }
        if operand.len() > support.len()*16 {
            support.retain(|&(d,_)| operand.binary_search_by_key(&d, |p| p.0).is_ok());
        } else {
            let mut j = 0;
            support.retain(|&(d,_)| {
                while j < operand.len() && operand[j].0 < d { j += 1; }
                j < operand.len() && operand[j].0 == d
            });
        }
    }
    Ok(support)
}

// Five is the codec's cheap default. This involution can mark deletions
// and common field weights without loss or a reserved input u32 value.
fn swap_default(w: u32, other: u32) -> u32 {
    if w == other { 5 } else if w == 5 { other } else { w }
}

fn subset(base: &[Row], rows: &[Row], usual: u32) -> Option<Vec<Row>> {
    if rows.len() > base.len() { return None; }
    let mut out = Vec::with_capacity(rows.len());
    let mut pos = 0;
    for &(d,w) in rows {
        pos += base[pos..].partition_point(|p| p.0 < d);
        if base.get(pos)?.0 != d { return None; }
        out.push((pos as u32, swap_default(w, usual)));
        pos += 1;
    }
    Some(out)
}

// An unchanged coordinate is omitted. At an existing coordinate an
// instruction equal to the old value means delete. Swap that marker
// with five before coding. At a new coordinate retain the literal value.
fn difference(base: &[Row], rows: &[Row]) -> Vec<Row> {
    let mut it = rows.iter().copied().peekable();
    let mut changes = Vec::new();
    for &(d,w) in base {
        while let Some(row) = it.next_if(|p| p.0 < d) { changes.push(row); }
        if let Some((_,v)) = it.next_if(|p| p.0 == d) {
            if v != w { changes.push((d, swap_default(v, w))); }
        } else {
            changes.push((d, 5));
        }
    }
    changes.extend(it);
    changes
}

fn apply(base: &[Row], changes: &[Row]) -> Vec<Row> {
    let mut it = changes.iter().copied().peekable();
    let mut out = Vec::with_capacity(base.len());
    for &(d,w) in base {
        while let Some(row) = it.next_if(|p| p.0 < d) { out.push(row); }
        if let Some((_,v)) = it.next_if(|p| p.0 == d) {
            let weight = swap_default(v, w);
            if weight != w { out.push((d, weight)); }
        } else {
            out.push((d,w));
        }
    }
    out.extend(it);
    out
}

fn choose(best: &mut Vec<u8>, mode: u8, name: &str, data: &[Row], limit: u32) -> Result<()> {
    let link = if name.is_empty() { 0 } else { 2+name.len() };
    if 2+link >= best.len() { return Ok(()); }
    let encoded = codec16::encode(data, limit)?;
    if 1+link+encoded.len() < best.len() {
        best.clear();
        best.push(mode);
        if !name.is_empty() {
            best.extend_from_slice(&(name.len() as u16).to_le_bytes());
            best.extend_from_slice(name.as_bytes());
        }
        best.extend(encoded);
    }
    Ok(())
}

// Split an evidence patch into two disjoint domains. Replacements and
// deletions use small ordinals within the evidence matches. Additions
// outside the predictor still use global ordinals.
fn split_patch(base: &[Row], delta: &[Row], universe: u32) -> Result<Vec<u8>> {
    let (mut inside, mut outside) = (Vec::new(),Vec::new());
    let mut at = 0;
    for &(d,w) in delta {
        while at < base.len() && base[at].0 < d { at += 1; }
        if at < base.len() && base[at].0 == d {
            inside.push((at as u32,w));
        } else {
            outside.push((d,w));
        }
    }
    let changes = codec16::encode(&inside, base.len() as u32)?;
    let additions = codec16::encode(&outside, universe)?;
    let mut out = vec![QUOTE_SPLIT];
    if changes.len() < 255 {
        out.push(changes.len() as u8);
    } else {
        out.push(255);
        out.extend_from_slice(&u32::try_from(changes.len())?.to_le_bytes());
    }
    out.extend(changes);
    out.extend(additions);
    Ok(out)
}

fn restore_patch(base: &[Row], bytes: &[u8], universe: u32) -> Result<Vec<Row>> {
    let (&tag,mut body) = bytes.split_first().context("missing evidence patch length")?;
    let size = if tag != 255 { tag as usize } else {
        ensure!(body.len() >= 4, "truncated evidence patch length");
        let n = u32::from_le_bytes(body[..4].try_into()?) as usize;
        ensure!(n >= 255, "noncanonical evidence patch length");
        body = &body[4..];
        n
    };
    ensure!(size > 0 && size < body.len(), "invalid evidence patch size");
    let edits = codec16::decode(&body[..size],base.len() as u32)?;
    let additions = codec16::decode(&body[size..],universe)?;
    check(&edits,base.len() as u32)?;
    check(&additions,universe)?;
    let mut edit = edits.into_iter().peekable();
    let mut add = additions.into_iter().peekable();
    let mut out = Vec::with_capacity(base.len());
    for (i,&(d,w)) in base.iter().enumerate() {
        while let Some(row) = add.next_if(|p| p.0 < d) { out.push(row); }
        ensure!(add.peek().is_none_or(|p| p.0 != d), "ambiguous evidence insertion");
        if let Some((_,v)) = edit.next_if(|p| p.0 as usize == i) {
            let weight = swap_default(v, w);
            if weight != w { out.push((d,weight)); }
        } else {
            out.push((d,w));
        }
    }
    out.extend(add);
    Ok(out)
}

pub(crate) fn encode(key: &str, rows: &[Row], universe: u32, previous: &Dict,
                     alternatives: &[&str]) -> Result<Vec<u8>> {
    ensure!(!key.is_empty(), "empty Atlas key");
    check(rows, universe)?;
    let mut best = vec![DIRECT];
    best.extend(codec16::encode(rows, universe)?);
    if rows.is_empty() { return Ok(best); }

    if let Some((name,usual)) = field(key) {
        if let Some(base) = previous.get(name) {
            check(base, universe)?;
            if let Some(mapped) = subset(base, rows, usual) {
                choose(&mut best, FIELD, "", &mapped, base.len() as u32)?;
            }
        }
    }
    if let Some(parts) = words(key) {
        if parts.iter().all(|&p| previous.contains_key(p)) {
            let common = intersection(&parts, previous, universe)?;
            if let Some(mapped) = subset(&common, rows, 5) {
                choose(&mut best, PHRASE, "", &mapped, common.len() as u32)?;
            }
        }
    }

    // Restrict fan-in and work on imbalanced lists. Evidence does not
    // cost a stored link, so even tiny terms may benefit from it.
    let quote = alternatives.contains(&"").then_some("");
    for name in quote.into_iter().chain(alternatives.iter().copied()
                            .filter(|s| !s.is_empty()).take(4)) {
        if key == name || name.len() > MAX_PARENT ||
           (!name.is_empty() && name.len()+4 >= best.len()) { continue; }
        let Some(base) = previous.get(name) else { continue; };
        if base.is_empty() || base.len() > rows.len()*16+64 { continue; }
        check(base, universe)?;
        let (patch,relative) = if name.is_empty() {
            (QUOTE_PATCH, QUOTE_SUBSET)
        } else { (PATCH, SUBSET) };
        if let Some(mapped) = subset(base, rows, 5) {
            choose(&mut best, relative, name, &mapped, base.len() as u32)?;
        }
        if base.len() <= rows.len()*2+8 {
            let delta = difference(base, rows);
            if delta.len() <= rows.len() {
                choose(&mut best, patch, name, &delta, universe)?;
            }
            if name.is_empty() && delta.len() >= 4 && best.len() > 5 {
                let split = split_patch(base, &delta, universe)?;
                if split.len() < best.len() { best = split; }
            }
        }
    }
    Ok(best)
}

pub(crate) fn decode(key: &str, bytes: &[u8], universe: u32, previous: &Dict)
    -> Result<Vec<Row>> {
    ensure!(universe <= 1_000_000, "oversize Atlas universe");
    let (mode, deps, data) = split(key, bytes)?;
    if mode == DIRECT {
        let rows = codec16::decode(data, universe)?;
        check(&rows, universe)?;
        return Ok(rows);
    }
    let common;
    let base = if mode == PHRASE {
        common = intersection(&deps, previous, universe)?;
        &common
    } else {
        let parent = deps.first().copied().unwrap_or("");
        previous.get(parent).context("missing Atlas parent")?
    };
    check(base, universe)?;
    ensure!(!base.is_empty(), "empty Atlas predictor");
    let result = if mode == QUOTE_SPLIT {
        restore_patch(base, data, universe)?
    } else if matches!(mode, PATCH | QUOTE_PATCH) {
        let delta = codec16::decode(data, universe)?;
        check(&delta, universe)?;
        apply(base, &delta)
    } else {
        let mapped = codec16::decode(data, base.len() as u32)?;
        check(&mapped, base.len() as u32)?;
        let usual = if mode == FIELD { field(key).context("missing field")?.1 } else { 5 };
        mapped.into_iter().map(|(i,w)| (base[i as usize].0, swap_default(w,usual))).collect()
    };
    check(&result, universe)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(key: &str, data: &[Row], n: u32, previous: &Dict,
                 links: &[&str]) -> Result<u8> {
        let bytes = encode(key, data, n, previous, links)?;
        assert!(bytes.len() <= codec16::encode(data, n)?.len()+1);
        assert_eq!(decode(key, &bytes, n, previous)?, data);
        assert!(decode(key, &bytes[..bytes.len()-1], n, previous).is_err());
        let mut bad = bytes.clone();
        bad.push(0);
        assert!(decode(key, &bad, n, previous).is_err());
        Ok(bytes[0])
    }

    #[test]
    fn exact_field_and_phrase_support() -> Result<()> {
        let n = 65_536;
        let mut previous = Dict::new();
        let odds = (1..n).step_by(2).map(|d| (d,5)).collect::<Vec<Row>>();
        let common = odds.iter().copied().filter(|p| p.0%5==1).collect::<Vec<Row>>();
        previous.insert("résumé".into(), odds);
        previous.insert("violet".into(), common.clone());
        let saved = encode("^résumé violet", &common, n, &previous, &[])?;
        assert_eq!(saved[0], PHRASE);
        assert_eq!(parents("^résumé violet",&saved)?, ["résumé", "violet"]);
        assert_eq!(roundtrip("^résumé résumé violet", &common, n, &previous, &[])?, PHRASE);
        let title = common.iter().map(|p| (p.0,25)).collect::<Vec<_>>();
        let url = common.iter().map(|p| (p.0,2)).collect::<Vec<_>>();
        assert_eq!(roundtrip(":1violet", &title, n, &previous, &[])?, FIELD);
        assert_eq!(roundtrip(":2violet", &url, n, &previous, &[])?, FIELD);
        assert_eq!(roundtrip("^résumé violet", &[(2,5)], n, &previous, &[])?, DIRECT);
        previous.remove("violet");
        assert!(decode("^résumé violet", &saved, n, &previous).is_err());
        Ok(())
    }

    #[test]
    fn conditional_extremes_and_corrupt_links() -> Result<()> {
        let base = vec![(1,5),(2,u32::MAX),(3,7),(4,1),(5,5),(7,5)];
        let target = vec![(0,1),(1,u32::MAX),(2,5),(3,7),(4,5),(5,2),(6,u32::MAX)];
        assert_eq!(apply(&base, &difference(&base,&target)), target);
        let mut previous = Dict::new();
        previous.insert(String::new(), base.clone());
        previous.insert("ب".into(), base);
        roundtrip("x", &target, 16, &previous, &["","ب"])?;
        roundtrip("x", &[], 0, &Dict::new(), &[])?;
        let large = (0..4096).map(|d| (d*7, d*9+1)).collect::<Vec<_>>();
        previous.insert("ب".into(), large.clone());
        let bytes = encode("x", &large, 65536, &previous, &["ب"])?;
        assert_eq!(bytes[0], PATCH);
        assert_eq!(parents("x", &bytes)?, ["ب"]);
        assert!(decode("x", &bytes, 10, &previous).is_err());
        assert!(decode("ب", &bytes, 65536, &previous).is_err());
        assert!(decode("x", &bytes, 65536, &Dict::new()).is_err());
        previous.insert(String::new(), large.clone());
        assert_eq!(roundtrip("x", &large, 65536, &previous, &["ب",""])?, QUOTE_PATCH);
        for bad in [&[][..], &[FIELD,1], &[PATCH,0,0,0], &[PATCH,1,0,255,1],
                    &[9,0], &[PHRASE,0], &[DIRECT], &[SUBSET,8,0,0]] {
            assert!(decode("x",bad,65536,&previous).is_err());
        }
        Ok(())
    }

    #[test]
    fn split_evidence_domains_are_disjoint() -> Result<()> {
        let base = (0..4096).map(|i| (8*i,5)).collect::<Vec<_>>();
        let mut target = base.iter().copied().filter(|r| r.0%3 != 0)
            .map(|r| (r.0, u32::MAX-r.0)).collect::<Vec<_>>();
        target.push((65535,25));
        let mixed = split_patch(&base, &difference(&base,&target), 65536)?;
        assert_eq!(&mixed[..2], &[QUOTE_SPLIT,255]);
        let mut previous = Dict::new();
        previous.insert(String::new(),base.clone());
        assert_eq!(decode("x",&mixed,65536,&previous)?,target);
        let mut bad = vec![QUOTE_SPLIT,1,0];
        bad.extend(codec16::encode(&[(0,1)],65536)?);
        assert!(decode("x",&bad,65536,&previous).is_err());
        assert!(decode("x",&[QUOTE_SPLIT,255,1,0,0,0,0,0],65536,&previous).is_err());
        assert!(decode("x",&[QUOTE_SPLIT,255,1,2],65536,&previous).is_err());
        assert!(decode("x",&[QUOTE_SPLIT,0],65536,&previous).is_err());
        Ok(())
    }

    #[test]
    fn changing_membership_and_weights() -> Result<()> {
        let mut state = 0x1603_1025u32;
        let mut draw = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 9
        };
        for size in [1,2,7,31,255,1_025] {
            for _ in 0..25 {
                let mut base = Vec::new();
                let mut target = Vec::new();
                for d in 0..size {
                    let w = [5,25,2,1,u32::MAX][draw() as usize % 5];
                    if draw()%3 != 0 { base.push((d,w)); }
                    if draw()%3 != 0 {
                        target.push((d, if draw()%2 == 0 {w} else {5}));
                    }
                }
                assert_eq!(apply(&base, &difference(&base,&target)), target);
                let mut previous = Dict::new();
                if !base.is_empty() {
                    let mixed = split_patch(&base,&difference(&base,&target),size)?;
                    assert_eq!(restore_patch(&base,&mixed[1..],size)?,target);
                }
                previous.insert("a".into(),base.clone());
                previous.insert(String::new(),base.clone());
                roundtrip("b", &target, size, &previous, &["a"])?;
                roundtrip("b", &target, size, &previous, &["","a"])?;
                let sub = base.iter().step_by(2).copied().collect::<Vec<_>>();
                roundtrip("b", &sub, size, &previous, &[""])?;
            }
        }
        Ok(())
    }
}
