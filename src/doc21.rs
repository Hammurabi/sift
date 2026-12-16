//! A second, independently decodable representation for large draft runs.
//! All references are local to the frame. Copy exact UTF-8 bytes only and
//! keep interval geometry independent of whether the literal was predicted.
use super::*;

const TEXT: usize = 2 << 20;
const QUOTE: usize = 16_384;
const WORDS: usize = 1024;
// Tier 2 remains the legacy full document followed by an explicit digest.
// Tier 3 commits to the complete body in the display slot instead.
const VERIFIED_FULL: u8 = 3;

fn host(url: &str) -> &str {
    url.split('/').nth(2).unwrap_or_default()
}

// Same-language neighbors share URL prefixes. Inside one site adjacent
// titles and excerpts can also have the same header and footer. Both
// spans must fit in the shorter string, even when the middle is empty.
fn template(out: &mut Vec<u8>, last: &str, value: &str) {
    let a = last.bytes().zip(value.bytes()).take_while(|(a,b)| a == b).count();
    let mut a = if a >= 4 {a} else {0};
    while !last.is_char_boundary(a) { a -= 1; }
    let b = last[a..].bytes().rev().zip(value[a..].bytes().rev())
        .take_while(|(a,b)| a == b).count();
    let mut b = if b >= 4 {b} else {0};
    while !last.is_char_boundary(last.len()-b) { b -= 1; }
    put(out,a);
    put(out,b);
    blob(out,&value.as_bytes()[a..value.len()-b]);
}

fn charge(left: &mut usize, bytes: usize) -> Result<()> {
    *left = left.checked_sub(bytes).context("oversized expanded document plane")?;
    Ok(())
}

fn expand(r: &mut Input<'_>, last: &str, max: usize, left: &mut usize) -> Result<String> {
    let a = r.num(last.len().min(max))?;
    let b = r.num((last.len()-a).min(max-a))?;
    let middle = std::str::from_utf8(r.blob(max-a-b)?)?;
    charge(left,a+b+middle.len())?;
    let mut out = String::with_capacity(a+b+middle.len());
    out.push_str(last.get(..a).context("invalid template prefix")?);
    out.push_str(middle);
    out.push_str(last.get(last.len()-b..).context("invalid template suffix")?);
    Ok(out)
}

// Starting from corpus-wide vocabulary order, keep only literals that
// recur within this range and pay for their own copy and references.
// No dependency on a dictionary that a later compaction could retire.
fn vocabulary<'a>(docs: &[Doc], seed: &'a [u8]) -> Vec<&'a str> {
    let words = std::str::from_utf8(seed).unwrap_or("").split_whitespace()
        .filter(|s| s.len() >= 5).collect::<BTreeSet<_>>();
    let mut counts = HashMap::<&str,usize>::new();
    for d in docs {
        for (_,s) in &d.quotes {
            if let Some(word) = words.get(s.as_str()) { *counts.entry(*word).or_default() += 1; }
        }
    }
    let mut selected = counts.into_iter()
        .filter(|(s,n)| n*(s.len()-2) > s.len()+1).collect::<Vec<_>>();
    selected.sort_unstable_by(|(a,n),(b,m)| m.cmp(n).then(a.cmp(b)));
    selected.into_iter().take(WORDS).map(|(s,_)|s).collect()
}

// Shuffle the bytes of each 64-bit measurement by significance. This
// isolates shared exponents and the slow-changing high timestamp bytes.
// In particular no floating point signal is rounded.
fn plane(d: &Doc, field: usize) -> u64 {
    match field {
        0 => d.timestamp as u64,
        1 => d.quality.to_bits(),
        2 => d.seo.to_bits(),
        _ => d.pagerank.to_bits(),
    }
}

fn template_plane(docs: &[Doc], order: &[usize], seed: &[u8],
                  mut tiers: Option<&mut [usize]>) -> Result<Vec<u8>> {
    let n = docs.len();
    let mut raw = Vec::new();
    put(&mut raw,n+2);
    // Ordinals of previous joint frames are strictly smaller than n.
    put(&mut raw,n);
    for &i in order { put(&mut raw,i); }
    for &i in order { put(&mut raw,docs[i].len as usize); }
    for field in 0..4 {
        for shift in (0..64).step_by(8) {
            for &i in order { raw.push((plane(&docs[i],field) >> shift) as u8); }
        }
    }
    let mut last = "";
    for &i in order {
        let d = &docs[i];
        blob(&mut raw,d.lang.as_bytes());
        if let Some(slots) = tiers.as_deref_mut() { slots[i] = raw.len(); }
        raw.push(match d.tier.as_str() {
            "compact" => 0, "passage" => 1, "full" => 2, _ => bail!("invalid tier"),
        });
        template(&mut raw,last,&d.url);
        last = &d.url;
    }
    let words = vocabulary(docs,seed);
    put(&mut raw,words.len());
    let mut references = HashMap::new();
    for (i,s) in words.iter().enumerate() {
        blob(&mut raw,s.as_bytes());
        references.insert(*s,i);
    }
    let marker = raw.len();
    raw.extend_from_slice(&[0;4]);
    let mut literals = Vec::new();
    for (j,&i) in order.iter().enumerate() {
        let d = &docs[i];
        let last = j.checked_sub(1).map(|k| &docs[order[k]])
            .filter(|p| p.lang == d.lang && host(&p.url) == host(&d.url));
        template(&mut raw,last.map_or("",|p| p.display.as_str()),&d.display);
        if let Some(at) = d.display.find(&d.title) {
            put(&mut raw,at+1);
            put(&mut raw,d.title.len());
        } else {
            put(&mut raw,0);
            template(&mut raw,last.map_or("",|p| p.title.as_str()),&d.title);
        }
        put(&mut raw,d.quotes.len());
        let mut end = 0;
        for (off,s) in &d.quotes {
            ensure!(*off >= end && *off <= TEXT && (1..=QUOTE).contains(&s.len()),"invalid quote");
            put(&mut raw,*off-end);
            end = *off+s.len();
            // The common case stores a short length and contributes
            // literal bytes to the shared stream. Reserve zero for a
            // dictionary word or exact same-page title substring.
            if let Some(&id) = references.get(s.as_str()) {
                put(&mut raw,0);
                put(&mut raw,id+1);
            } else if let Some(at) = (s.len() >= 6).then(||d.title.find(s.as_str())).flatten() {
                put(&mut raw,0);
                put(&mut raw,0);
                put(&mut raw,at);
                put(&mut raw,s.len());
            } else {
                put(&mut raw,s.len());
                literals.extend_from_slice(s.as_bytes());
            }
        }
        ensure!(raw.len()+literals.len()<=MAX_RAW,"split large template frame");
    }
    let layout = u32::try_from(raw.len()-marker-4)?;
    raw[marker..marker+4].copy_from_slice(&layout.to_le_bytes());
    blob(&mut raw,&literals);
    drop(literals);
    for d in docs { raw.extend(d.digest); }
    Ok(raw)
}

fn encode(docs: &[Doc], order: &[usize], seed: &[u8]) -> Result<Vec<u8>> {
    frame(&template_plane(docs,order,seed,None)?,16)
}

// Compete on complete frame lengths including the dictionary. One-row
// updates stay on the existing fast path. Do not retain both workspaces.
pub(super) fn best(docs: &[Doc], order: &[usize], seed: &[u8]) -> Result<Vec<u8>> {
    let baseline = doc_frame_at(docs,order,18,true)?;
    let predicted = encode(docs,order,seed)?;
    Ok(if predicted.len() < baseline.len() {predicted} else {baseline})
}

// Price the complete old frame before touching either the tier codes
// or the digest tail. The template is in compression order but digests
// always follow original document order. Refuse to infer identity from
// a retained excerpt, even when it happens to hash to the right value.
pub(super) fn both(docs: &[Doc], order: &[usize], seed: &[u8]) -> Result<(Vec<u8>,Vec<u8>)> {
    let baseline = doc_frame_at(docs,order,18,true)?;
    let mut tiers = vec![0;docs.len()];
    let mut raw = template_plane(docs,order,seed,Some(&mut tiers))?;
    let predicted = frame(&raw,16)?;
    let original = if predicted.len() < baseline.len() {predicted} else {baseline};
    let mut full = docs.iter().filter(|d|d.tier=="full").peekable();
    if full.peek().is_some() && full.all(|d| !d.display.is_empty() && d.quotes.is_empty()
            && crate::draft_words::digest(&d.display)==d.digest) {
        raw.truncate(raw.len()-32*docs.len());
        for (i,d) in docs.iter().enumerate() {
            if d.tier=="full" { raw[tiers[i]]=VERIFIED_FULL; }
            else { raw.extend(d.digest); }
        }
    }
    let alternative = frame(&raw,18)?;
    Ok((original,alternative))
}

pub(super) fn decode(mut r: Input<'_>, n: usize) -> Result<Vec<Doc>> {
    let mut docs = (0..n).map(|_| Doc::default()).collect::<Vec<_>>();
    let mut seen = vec![false;n];
    let mut order = Vec::with_capacity(n);
    for _ in 0..n {
        let i = r.num(n-1)?;
        ensure!(!seen[i],"duplicate template ordinal");
        seen[i] = true;
        order.push(i);
    }
    for &i in &order {
        docs[i].len = r.num(4<<20)? as u32;
        ensure!(docs[i].len > 0,"empty document norm");
    }
    for field in 0..4 {
        let bytes = r.take(8*n)?;
        for (j,&i) in order.iter().enumerate() {
            let bits = u64::from_le_bytes(std::array::from_fn(|b| bytes[b*n+j]));
            if field == 0 { docs[i].timestamp = bits as i64; continue; }
            let value = f64::from_bits(bits);
            ensure!((0.0..=1.0).contains(&value),"invalid rank signal");
            match field {
                1 => docs[i].quality = value,
                2 => docs[i].seo = value,
                _ => docs[i].pagerank = value,
            }
        }
    }
    let mut left = MAX_RAW;
    // Ordinals have been validated. Reuse that allocation for digest tags.
    let mut derive_digest = seen;
    for (j,&i) in order.iter().enumerate() {
        docs[i].lang = r.string(4096)?;
        charge(&mut left,docs[i].lang.len())?;
        let tier = r.byte()?;
        derive_digest[i] = tier==VERIFIED_FULL;
        docs[i].tier = match tier {
            0 => "compact", 1 => "passage", 2 | VERIFIED_FULL => "full", _ => bail!("invalid tier"),
        }.to_owned();
        let last = if j == 0 {""} else {docs[order[j-1]].url.as_str()};
        let url = expand(&mut r,last,65536,&mut left)?;
        docs[i].url = url;
    }
    let count = r.num(WORDS)?;
    let mut words = Vec::with_capacity(count);
    for _ in 0..count {
        let word = std::str::from_utf8(r.blob(QUOTE)?)?;
        ensure!(!word.is_empty(),"empty quotation dictionary entry");
        words.push(word);
    }
    let extent = u32::from_le_bytes(r.take(4)?.try_into()?) as usize;
    let mut layout = Input(r.take(extent)?);
    let mut literals = Input(r.blob(MAX_RAW)?);
    for (j,&i) in order.iter().enumerate() {
        let d = &docs[i];
        let last = j.checked_sub(1).map(|k| &docs[order[k]])
            .filter(|p| p.lang == d.lang && host(&p.url) == host(&d.url));
        let display = expand(&mut layout,last.map_or("",|p| p.display.as_str()),TEXT,&mut left)?;
        let at = layout.num(display.len()+1)?;
        let title = if at > 0 {
            let width = layout.num(TEXT)?;
            charge(&mut left,width)?;
            display.get(at-1..at-1+width).context("invalid title reference")?.to_owned()
        } else {
            expand(&mut layout,last.map_or("",|p| p.title.as_str()),TEXT,&mut left)?
        };
        let d = &mut docs[i];
        d.display = display;
        d.title = title;
        let number = layout.num(1024)?;
        ensure!(!derive_digest[i] || (number==0 && !d.display.is_empty()),
                "incomplete display for derived digest");
        charge(&mut left,12*number)?;
        d.quotes.reserve_exact(number);
        let mut end = 0;
        for _ in 0..number {
            let offset = end + layout.num(TEXT)?;
            ensure!(offset <= TEXT,"invalid quote offset");
            let width = layout.num(QUOTE)?;
            let s = if width > 0 {
                std::str::from_utf8(literals.take(width)?)?
            } else {
                let key = layout.num(words.len())?;
                if key > 0 { words[key-1] }
                else {
                    let start = layout.num(d.title.len())?;
                    let width = layout.num(QUOTE)?;
                    ensure!(width > 0,"empty quote");
                    d.title.get(start..start+width).context("invalid quotation reference")?
                }
            };
            charge(&mut left,s.len())?;
            d.quotes.push((offset,s.to_owned()));
            end = offset+s.len();
        }
    }
    layout.done()?;
    literals.done()?;
    for (doc,derive) in docs.iter_mut().zip(derive_digest) {
        doc.digest = if derive {crate::draft_words::digest(&doc.display)}
                     else {r.take(32)?.try_into()?};
    }
    r.done()?;
    Ok(docs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicts_only_exact_text_and_preserves_binary_metadata() -> Result<()> {
        let docs = (0u32..5).map(|k| Doc {
            url:format!("https://example.test/東京/{k}/index"), len:30+k, tier:"passage".into(),
            lang:"de".into(), display:format!("Willkommen in 東京 {k} — Rathaus"),
            title:if k == 0 {"Willkommen".into()} else {format!("Länger {k} — Rathaus")},
            timestamp:i64::MIN + i64::from(k), quality:f64::from_bits(1), seo:0.25, pagerank:0.999,
            digest:[k as u8;32],quotes:vec![(512,"Rathaus".into()),(611,"monument".into()),
                                            (1024,"هنا".into())],
        }).collect::<Vec<_>>();
        let seed = b"news monument temple";
        assert_eq!(vocabulary(&docs,seed),vec!["monument"]);
        let order = [4,1,3,2,0];
        let encoded = encode(&docs,&order,seed)?;
        let raw = Input(&encoded).frame()?;
        assert_eq!(unpack_docs(&raw,docs.len())?,docs);
        for end in 0..raw.len() { assert!(unpack_docs(&raw[..end],docs.len()).is_err()); }
        let mut duplicate = raw.clone();
        duplicate[3] = duplicate[2];
        assert!(unpack_docs(&duplicate,docs.len()).is_err());
        let chosen = best(&docs,&order,seed)?;
        assert!(chosen.len() <= encoded.len());
        assert!(chosen.len() <= doc_frame_at(&docs,&order,18,true)?.len());
        assert_eq!(unpack_docs(&Input(&chosen).frame()?,docs.len())?,docs);
        let (original,alternate) = both(&docs,&order,seed)?;
        assert_eq!(original,chosen);
        assert_eq!(Input(&alternate).frame()?,raw);
        assert_eq!(unpack_docs(&Input(&alternate).frame()?,docs.len())?,docs);
        Ok(())
    }

    #[test]
    fn verified_full_digests_follow_document_order() -> Result<()> {
        let mut docs = [
            ("full","Café  de\nla place"),
            ("passage","Retained prefix"),
            ("full","أهلاً بالعالم"),
            ("compact",""),
        ].into_iter().map(|(tier,text)|Doc {
            tier:tier.into(),len:7,display:text.into(),
            digest:crate::draft_words::digest(text),..Doc::default()
        }).collect::<Vec<_>>();
        let order = [2,3,1,0];
        let mut tiers = vec![0;docs.len()];
        let legacy = template_plane(&docs,&order,b"",Some(&mut tiers))?;
        assert_eq!(unpack_docs(&legacy,docs.len())?,docs);
        let (original,alternate) = both(&docs,&order,b"")?;
        assert_eq!(original,best(&docs,&order,b"")?);
        let mut raw = Input(&alternate).frame()?;
        assert_eq!(raw.len()+64,legacy.len());
        assert_eq!(tiers.iter().map(|&i|raw[i]).collect::<Vec<_>>(),[VERIFIED_FULL,1,VERIFIED_FULL,0]);
        assert_eq!(unpack_docs(&raw,docs.len())?,docs);
        for end in 0..raw.len() { assert!(unpack_docs(&raw[..end],docs.len()).is_err()); }
        raw.push(0);
        assert!(unpack_docs(&raw,docs.len()).is_err());
        raw.pop();
        raw[tiers[2]]=2;
        assert!(unpack_docs(&raw,docs.len()).is_err());

        // A legacy full row can carry a digest supplied independently.
        // One mismatch keeps every identity explicit in this frame.
        docs[2].digest[0]^=1;
        let (_,alternate) = both(&docs,&order,b"")?;
        let raw = Input(&alternate).frame()?;
        assert_eq!(raw,template_plane(&docs,&order,b"",None)?);
        assert_eq!(unpack_docs(&raw,docs.len())?,docs);
        Ok(())
    }

    #[test]
    fn all_full_body_digest_tail_can_be_empty() -> Result<()> {
        let text="Résumé of the report.";
        let mut docs=[Doc{tier:"full".into(),len:5,display:text.into(),
            digest:crate::draft_words::digest(text),..Doc::default()}];
        let (_,alternate)=both(&docs,&[0],b"")?;
        let raw=Input(&alternate).frame()?;
        assert_eq!(raw.len()+32,template_plane(&docs,&[0],b"",None)?.len());
        assert_eq!(unpack_docs(&raw,1)?,docs);
        assert!(unpack_docs(&raw[..raw.len()-1],1).is_err());
        docs[0].quotes.push((200,"tail".into()));
        let mut tiers=[0];
        let mut legacy=template_plane(&docs,&[0],b"",Some(&mut tiers))?;
        let (_,alternate)=both(&docs,&[0],b"")?;
        assert_eq!(Input(&alternate).frame()?,legacy);
        legacy[tiers[0]]=VERIFIED_FULL;
        legacy.truncate(legacy.len()-32);
        assert!(unpack_docs(&legacy,1).is_err());
        Ok(())
    }

    #[test]
    fn rejects_split_utf8_templates_and_overdrawn_references() {
        let mut left = 64;
        assert!(expand(&mut Input(&[1,0,0]),"école",20,&mut left).is_err());
        assert!(expand(&mut Input(&[4,3,0]),"école",20,&mut left).is_err());
        assert!(expand(&mut Input(&[6,0,0]),"école",20,&mut 5).is_err());
    }
}
