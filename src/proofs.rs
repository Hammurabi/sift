//! Optional, budgeted quotations from the matched reference display. The
//! champions writer has already checked ordered IDs, URLs, titles and body
//! fingerprints. Offsets here are relative to the reference display. Never
//! concatenate fragments or infer an offset into the original crawl.
use crate::{columns, matcher::{Atom, Expr}, packed, store::urls};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, Row};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const GROUP: u32 = 64;
const TOP: usize = 24;
const PER_PAGE: usize = 4;
const MAX_SPAN: usize = 1024;
const MAX_RAW: usize = GROUP as usize * (MAX_SPAN + PER_PAGE * 10);
const TAG: usize = 16;

struct Span {
    id: u32,
    start: u32,
    text: String,
    gain: u64,
    count: usize,
}

fn group(id: u32) -> u32 { (id - 1) / GROUP }

// Match the evidence verifier's literal boundaries and ASCII-only folding.
// These checks allocate storage. Only the query-time verifier certifies a hit.
fn word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '\u{0300}'..='\u{036f}' | '\u{064b}'..='\u{065f}' | '\u{0670}')
}

fn retained<'a>(tier: &str, body: &'a str) -> &'a str {
    match tier {
        "full" => body,
        // A 1536-byte cut can retreat by up to three bytes for UTF-8.
        // Shorter passages are already cut at whole-word boundaries.
        "passage" if body.len() >= 1533 => body.trim_end_matches(word),
        "passage" => body,
        _ => "", // compact can be a publisher description
    }
}

fn by_value(a: &Span, b: &Span) -> std::cmp::Ordering {
    // Discount isolated, expensive matches. Include a small fixed cost so
    // short fragments do not dominate windows supporting multiple postings.
    (b.gain * (a.text.len() as u64 + 32)).cmp(&(a.gain * (b.text.len() as u64 + 32)))
        .then(a.id.cmp(&b.id)).then(a.start.cmp(&b.start))
}

fn windows(id: u32, body: &str, local: &str, mut needs: BTreeMap<&str, u64>,
           allowance: usize) -> Vec<Span> {
    for s in local.split(|c| !word(c)) {
        if !s.is_empty() && s.len() <= 128 { needs.remove(s.to_ascii_lowercase().as_str()); }
    }
    if needs.is_empty() { return Vec::new(); }
    let whole = body.len() <= allowance.clamp(224, MAX_SPAN);
    let mut spans = Vec::new();
    let mut end = 0;
    for chunk in body.split_whitespace() {
        let at = chunk.as_ptr() as usize - body.as_ptr() as usize;
        if at < end || chunk.len() > 208 { continue; }
        let score = |text: &str, map: &mut BTreeMap<&str, u64>| -> u64 {
            text.split(|c| !word(c)).filter(|s| !s.is_empty() && s.len() <= 128)
                .filter_map(|s| map.remove(s.to_ascii_lowercase().as_str())).sum()
        };
        let before = needs.len();
        let mut gain = score(chunk, &mut needs);
        if gain == 0 { continue; }

        // Extend only to whitespace or a known boundary. Keep all original
        // punctuation and intervening whitespace, including line breaks.
        let (left, right) = if whole { (0, body.len()) } else {
            let left = if at - end <= 48 { end } else {
                body[end..at].char_indices().rev()
                .take_while(|(i, _)| at - (end + *i) <= 48)
                .filter(|(_, c)| c.is_whitespace())
                .map(|(i, c)| end + i + c.len_utf8()).last()
                .unwrap_or(at)
            };
            let stop = at + chunk.len();
            let right = if body.len() - left <= 160 { body.len() } else {
                body[stop..].char_indices().take_while(|(i, _)| stop + *i - left <= 160)
                    .filter(|(_, c)| c.is_whitespace()).map(|(i, _)| stop + i)
                    .last().unwrap_or(stop)
            };
            (left, right)
        };
        gain += score(&body[at + chunk.len()..right], &mut needs);
        spans.push(Span { id, start: left as u32, text: body[left..right].into(),
                          gain, count: before - needs.len() });
        end = right;
        if needs.is_empty() || whole { break; }
    }
    spans.sort_unstable_by(by_value);
    spans.truncate(PER_PAGE);
    spans
}

fn display(reader: &mut columns::Reader, db: &Connection, row: &Row<'_>) -> Result<String> {
    let (_, body) = reader.decode(db, row.get(0)?, row.get_ref(2)?.as_blob()?,
        row.get_ref(3)?.as_str()?, row.get_ref(1)?.as_str()?)?;
    Ok(body)
}

fn candidates(teacher: &Connection, target: &Connection, terms: &[(String, u64)],
              allowance: usize) -> Result<Vec<Span>> {
    let mut wants = BTreeMap::<i64, BTreeMap<&str, u64>>::new();
    for (term, df) in terms {
        let atom = Atom { terms: vec![term.clone()], field: None, prefix: false };
        let hits = packed::search(teacher, &[atom], &Expr::Atom(0), "", &[], TOP)?;
        for (rank, (id, _)) in hits.into_iter().enumerate() {
            // Greatest marginal value near the top of a result list.
            let weight = 1024 * (1 + u64::from((*df).max(1).ilog2())) / (rank as u64 + 3);
            wants.entry(id).or_default().insert(term.as_str(), weight);
        }
    }
    let sql = "SELECT d.id,d.url,d.body,d.title,d.tier FROM docs d WHERE d.id=?";
    let mut source = teacher.prepare(&urls::expand(teacher, sql)?)?;
    let mut dest = target.prepare(&urls::expand(target, sql)?)?;
    let mut a = columns::Reader::default();
    let mut b = columns::Reader::default();
    let mut result = Vec::new();
    for (id, needs) in wants {
        let mut rows = dest.query([id])?;
        let row = rows.next()?.context("missing target document")?;
        let tier = row.get_ref(4)?.as_str()?;
        if tier == "full" { continue; }
        let mut reference = source.query([id])?;
        let src = reference.next()?.context("missing reference document")?;
        let kind = src.get_ref(4)?.as_str()?;
        if !matches!(kind, "full" | "passage") { continue; }
        let raw = display(&mut a, teacher, src)?;
        let body = retained(kind, &raw);
        let text = display(&mut b, target, row)?;
        let local = retained(tier, &text);
        if body.is_empty() || body == local { continue; }
        ensure!(body.len() <= u32::MAX as usize, "reference display too large");
        result.extend(windows(id.try_into()?, body, local, needs, allowance));
    }
    result.sort_unstable_by(by_value);
    Ok(result)
}

// Bind the block to its slot, generation and corpus, including the frame
// header. Check this before decompressing or interpreting any byte ranges.
fn tag(block: u32, generation: i64, universe: u32, bytes: &[u8]) -> [u8; TAG] {
    let mut hash = blake3::Hasher::new();
    hash.update(&block.to_le_bytes()).update(&generation.to_le_bytes())
        .update(&universe.to_le_bytes()).update(bytes);
    hash.finalize().as_bytes()[..TAG].try_into().unwrap()
}

fn encode(block: u32, generation: i64, universe: u32, raw: &[u8]) -> Result<Vec<u8>> {
    ensure!(raw.len() <= MAX_RAW, "oversized quotation group");
    let mut bytes = b"QTE1".to_vec();
    bytes.extend(zstd::bulk::compress(raw, 4)?);
    let digest = tag(block, generation, universe, &bytes);
    bytes.extend_from_slice(&digest);
    Ok(bytes)
}

type Blocks = BTreeMap<u32, Vec<u8>>;

fn pack(spans: &[Span], generation: i64, universe: u32, budget: usize)
    -> Result<Option<(Blocks, usize)>> {
    let mut groups = BTreeMap::<u32, Vec<&Span>>::new();
    for span in spans { groups.entry(group(span.id)).or_default().push(span); }
    let mut blocks = Blocks::new();
    let mut spent = 0;
    let mut raw = Vec::new();
    for (block, mut list) in groups {
        raw.clear();
        list.sort_unstable_by_key(|s| (s.id, s.start));
        for s in list {
            raw.extend_from_slice(&s.id.to_le_bytes());
            raw.extend_from_slice(&s.start.to_le_bytes());
            raw.extend_from_slice(&(s.text.len() as u16).to_le_bytes());
            raw.extend_from_slice(s.text.as_bytes());
        }
        let data = encode(block, generation, universe, &raw)?;
        spent += data.len();
        if spent > budget { return Ok(None); }
        blocks.insert(block, data);
    }
    Ok(Some((blocks, spent)))
}

pub(crate) fn build(teacher: &Connection, target: &Connection, terms: &[(String, u64)],
                    gen: i64, universe: usize, budget: usize) -> Result<Value> {
    ensure!(universe > 0 && terms.len() <= 16_384 && budget <= 64 << 20,
            "invalid quotation compiler limits");
    let spans = if budget == 0 { Vec::new() }
        else { candidates(teacher, target, terms, budget / universe)? };
    write(target,spans,gen,universe,budget)
}

// Start with a protected set of exact source intervals. Each proposal adds
// an interval, merges overlaps, then bridges the smallest gaps if we exceed
// the descriptor count. For fixed endpoints the cheapest one-dimensional
// cover by at most K intervals leaves the K-1 largest gaps unfilled. Copy all
// intervening bytes from the same source. Never concatenate distant fragments.
fn layered(id:u32,raw:&str,core:Vec<Span>,mut extra:Vec<Span>)->Vec<Span> {
    let mut ranges=core.iter().map(|s| {
        let start=s.start as usize;
        (start,start+s.text.len(),s.gain+1_000_000,s.count)
    }).collect::<Vec<_>>();
    extra.sort_unstable_by(by_value);
    for proposal in extra {
        let start=proposal.start as usize;
        let end=start+proposal.text.len();
        if ranges.iter().any(|&(a,b,_,_)|a<=start && b>=end) {continue;}
        let mut trial=ranges.clone();
        trial.push((start,end,proposal.gain,proposal.count));
        trial.sort_unstable();
        let mut merged=Vec::<(usize,usize,u64,usize)>::new();
        for (a,b,g,n) in trial {
            if let Some(last)=merged.last_mut().filter(|last|last.1>=a) {
                last.1=last.1.max(b);
                last.2+=g;
                last.3+=n;
            } else {merged.push((a,b,g,n));}
        }
        if merged.len()>PER_PAGE {
            let at=(1..merged.len()).min_by_key(|&i|merged[i].0-merged[i-1].1).unwrap();
            let (_,end,g,n)=merged.remove(at);
            merged[at-1].1=end;
            merged[at-1].2+=g;
            merged[at-1].3+=n;
        }
        if merged.iter().map(|&(a,b,_,_)|b-a).sum::<usize>()<=MAX_SPAN {
            ranges=merged;
        }
    }
    ranges.into_iter().map(|(a,b,gain,count)| Span{id,start:a as u32,
        text:raw[a..b].to_owned(),gain,count}).collect()
}

// The streaming compiler passes the same rank-based priorities from the
// selected posting columns. No secondary positional database is involved.
pub(crate) fn from_tape(target:&Connection,tape:&crate::compile15::Tape,
                 wants:BTreeMap<u32,BTreeMap<&str,u64>>,
                 mut core:Option<BTreeMap<u32,BTreeMap<&str,u64>>>,phrases:&[String],
                 phrase_docs:&BTreeMap<u32,Vec<usize>>,gen:i64,universe:usize,budget:usize)
                 ->Result<Value> {
    let mut spans=Vec::new();
    if budget>0 {
        let sql="SELECT d.id,d.url,d.body,d.title,d.tier FROM docs d WHERE d.id=?";
        let mut dest=target.prepare(&urls::expand(target,sql)?)?;
        let mut reader=columns::Reader::default();
        for (id,needs) in wants {
            let mut rows=dest.query([id])?;
            let row=rows.next()?.context("missing proof target")?;
            let tier=row.get_ref(4)?.as_str()?;
            if tier=="full" { continue; }
            let raw=tape.passage(id)?;
            let local=display(&mut reader,target,row)?;
            let current=retained(tier,&local);
            if raw.is_empty() || current==raw {continue;}
            let mut candidates=windows(id,&raw,current,needs,budget/universe);
            let protected=core.as_mut().map(|by_id|windows(id,&raw,current,
                by_id.remove(&id).unwrap_or_default(),224));
            if let Some(keys)=phrase_docs.get(&id) {
                // A phrase is worth storing as a single interval even if the
                // individual words were already retained in distant places.
                for &index in keys {
                    let needle=phrases[index].as_str();
                    if needle.len()>208 || current.contains(needle) {continue;}
                    let at=raw.match_indices(needle).find_map(|(i,_)| {
                        (!raw[..i].chars().next_back().is_some_and(word) &&
                         !raw[i+needle.len()..].chars().next().is_some_and(word)).then_some(i)
                    });
                    let Some(at)=at else {continue};
                    let end=at+needle.len();
                    let left=raw[..at].char_indices().rev().take_while(|(i,_)|at-*i<=48)
                        .filter(|(_,c)|c.is_whitespace()).map(|(i,c)|i+c.len_utf8()).last().unwrap_or(at);
                    let right=raw[end..].char_indices().take_while(|(i,_)|*i<=60)
                        .filter(|(_,c)|c.is_whitespace()).map(|(i,_)|end+i).last().unwrap_or(end);
                    if let Some(s)=candidates.iter_mut().find(|s|s.start as usize<=at &&
                            end<=s.start as usize+s.text.len()) {
                        s.gain+=6144;
                    } else {
                        candidates.push(Span{id,start:left as u32,text:raw[left..right].into(),
                            gain:6144,count:1});
                    }
                }
                if let Some(base)=protected {
                    spans.extend(layered(id,&raw,base,candidates));
                    continue;
                }
                candidates.sort_unstable_by(by_value);
                let mut kept=Vec::<Span>::new();
                let mut bytes=0;
                for s in candidates {
                    if bytes+s.text.len()>MAX_SPAN || kept.iter().any(|k|
                        (s.start as usize)<k.start as usize+k.text.len() &&
                        (k.start as usize)<s.start as usize+s.text.len()) {continue;}
                    bytes+=s.text.len();
                    kept.push(s);
                    if kept.len()==PER_PAGE {break;}
                }
                spans.extend(kept);
            } else if let Some(base)=protected {
                spans.extend(layered(id,&raw,base,candidates));
            } else {spans.extend(candidates);}
        }
        spans.sort_unstable_by(by_value);
    }
    write(target,spans,gen,universe,budget)
}

fn write(target:&Connection,spans:Vec<Span>,gen:i64,universe:usize,budget:usize)->Result<Value> {
    // Measure real grouped, compressed bytes. Compression is not perfectly
    // monotone. Keep an actual fitting prefix, never an estimated cost.
    let (mut lo, mut hi) = (0, spans.len());
    let mut take = hi;
    let (mut blocks, mut spent) = (Blocks::new(), 0);
    while lo < hi {
        if let Some((data, bytes)) = pack(&spans[..take], gen, universe.try_into()?, budget)? {
            blocks = data;
            spent = bytes;
            lo = take;
            if budget - spent <= budget / 50 { break; }
        } else {
            hi = take - 1;
        }
        take = lo + (hi - lo).div_ceil(2);
    }
    let mut insert = target.prepare("INSERT INTO packed_champions VALUES(?1,?2,?3,?4)")?;
    for (block, bytes) in &blocks {
        insert.execute(params![format!("!{block}"), universe as i64, gen, bytes])?;
    }
    let kept = &spans[..lo];
    Ok(json!({
        "documents": kept.iter().map(|s| s.id).collect::<BTreeSet<_>>().len(),
        "spans": lo, "covered_postings": kept.iter().map(|s| s.count).sum::<usize>(),
        "groups": blocks.len(), "payload_bytes": spent, "budget_bytes": budget
    }))
}

pub(crate) fn read(db: &Connection, id: i64) -> Result<Vec<(usize, String)>> {
    let mut spans = Vec::new();
    if id <= 0 || id > i64::from(u32::MAX) ||
        !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='packed_champions'")?.exists([])? {
        return Ok(spans);
    }
    let id = id as u32;
    let block = group(id);
    let mut query = db.prepare_cached(
        "SELECT c.universe,c.generation,c.payload FROM packed_champions c JOIN sift_mutation m
            ON m.id=1 AND m.visible=c.generation WHERE c.term=?")?;
    let mut rows = query.query([format!("!{block}")])?;
    let Some(row) = rows.next()? else { return Ok(spans); };
    let universe: u32 = row.get(0)?;
    let bytes = row.get_ref(2)?.as_blob()?;
    ensure!(bytes.len() > 4 + TAG && bytes.len() <= MAX_RAW + 1024 &&
            bytes.starts_with(b"QTE1"), "invalid quotation header");
    let (frame, digest) = bytes.split_at(bytes.len() - TAG);
    ensure!(digest == &tag(block, row.get(1)?, universe, frame)[..], "quotation checksum mismatch");
    let raw = zstd::bulk::decompress(&frame[4..], MAX_RAW)?;
    let mut data = raw.as_slice();
    let mut previous = (0, 0usize);
    while !data.is_empty() {
        ensure!(data.len() >= 10, "truncated quotation header");
        let doc = u32::from_le_bytes(data[..4].try_into()?);
        let start = u32::from_le_bytes(data[4..8].try_into()?) as usize;
        let len = u16::from_le_bytes(data[8..10].try_into()?) as usize;
        ensure!(doc > 0 && doc <= universe && group(doc) == block &&
                (doc, start) >= previous && (1..=MAX_SPAN).contains(&len) && data.len() >= 10 + len,
                "invalid quotation range");
        let text = std::str::from_utf8(&data[10..10 + len])?;
        if doc == id { spans.push((start, text.to_owned())); }
        previous = (doc, start.checked_add(len).context("quotation offset overflow")?);
        data = &data[10 + len..];
    }
    ensure!(spans.len() <= PER_PAGE, "too many quotations");
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_costs_use_the_original_bytes() {
        let raw="a...b__c........d......e";
        let point=|s:&str|Span{id:1,start:raw.find(s).unwrap() as u32,text:s.into(),gain:1,count:1};
        let result=layered(1,raw,vec![point("a"),point("b"),point("d"),point("e")],vec![point("c")]);
        assert_eq!(result.iter().map(|s|s.text.as_str()).collect::<Vec<_>>(),["a","b__c","d","e"]);
        let raw="ü".repeat(900);
        let window=|start:u32|Span{id:1,start,text:raw[..600].into(),gain:1,count:1};
        let kept=layered(1,&raw,vec![window(0)],vec![window(1000)]);
        assert_eq!(kept.len(),1);
        assert_eq!(kept[0].start,0);
    }

    #[test]
    fn only_missing_whole_body_words_can_win() {
        let clipped = format!("{} alpha", "a".repeat(1527));
        assert_eq!(clipped.len(), 1533);
        assert!(!retained("passage", &clipped).contains("alpha"));
        assert_eq!(retained("full", &clipped), clipped);
        assert!(retained("compact", "description").is_empty());
        let keys = BTreeMap::from([("alpha", 1), ("beta", 3)]);
        assert!(windows(1, "alphabet BETA", "beta", keys.clone(), 32).is_empty());
        let selected = windows(1, "title Alpha β", "beta", keys, 32);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].text, "title Alpha β");
        assert_eq!(selected[0].gain, 1);
    }

    #[test]
    fn groups_preserve_exact_disjoint_utf8_ranges_and_reject_swaps() -> Result<()> {
        let db = Connection::open_in_memory()?;
        assert!(read(&db, 1)?.is_empty());
        db.execute_batch("CREATE TABLE packed_champions(term TEXT PRIMARY KEY, universe INTEGER,
                            generation INTEGER, payload BLOB) WITHOUT ROWID;
                          CREATE TABLE sift_mutation(id INTEGER PRIMARY KEY, visible INTEGER);
                          INSERT INTO sift_mutation VALUES(1, 17);")?;
        let source = format!("باب  first\n{} final   بغداد", "نص ".repeat(120));
        let mut chosen = windows(1, &source, "", BTreeMap::from([("first", 9), ("بغداد", 17)]), 64);
        assert_eq!(chosen.len(), 2);
        chosen.extend(windows(64, "another page", "", BTreeMap::from([("page", 3)]), 64));
        let (groups, size) = pack(&chosen, 17, 128, 4096)?.unwrap();
        assert_eq!(groups.len(), 1);
        assert!(pack(&chosen, 17, 128, size - 1)?.is_none());
        let mut bytes = groups[&0].clone();
        for key in ["!0", "!1"] {
            db.execute("INSERT INTO packed_champions VALUES(?,128,17,?)", params![key, &bytes])?;
        }
        let pieces = read(&db, 1)?;
        assert_eq!(pieces.len(), 2);
        assert!(pieces[0].1.contains("first") && pieces[1].1.contains("بغداد"));
        for (start, text) in pieces {
            assert_eq!(source.get(start..start + text.len()), Some(text.as_str()));
        }
        assert_eq!(read(&db, 64)?, vec![(0, "another page".to_string())]);
        assert!(read(&db, 63)?.is_empty());
        assert!(read(&db, 65).is_err());
        db.execute("UPDATE sift_mutation SET visible=18", [])?;
        assert!(read(&db, 1)?.is_empty());
        bytes[5] ^= 1;
        db.execute("UPDATE sift_mutation SET visible=17", [])?;
        db.execute("UPDATE packed_champions SET payload=? WHERE term='!0'", [&bytes])?;
        assert!(read(&db, 1).is_err());
        Ok(())
    }
}
