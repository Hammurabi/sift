//! Live builder for the original Atlas frame protocol. The document plane
//! carries the Passages prefix exactly once, in the display slot. The same
//! bytes provide both literal proofs and a predictor for frequency columns.
//! Stable document IDs belong to the enclosing generation, not this file.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};

const LIMIT: usize = 32_768;
const COMPLETE: &str = ":@complete";
const PARTIAL: &str = ":@partial";
const UNCERTAIN: &str = ":@uncertain:";
const MASK: &str = ":@mask:";
// 360 raw bytes become 480 ASCII bytes, leaving space for the chunk
// number and namespace inside the Atlas 512-byte dictionary key limit.
const MASK_BYTES: usize = 360;

// Missing postings in one projected input must not turn into evidence
// for a NOT expression after compaction. Number the union's ordinary and
// phrase keys in BTreeMap order, independent of the wire permutation.
// Each bit records one key with incomplete coverage. Older draft readers
// understand PARTIAL and conservatively skip an unfamiliar bitmap.
pub(super) fn coverage(columns:&Columns) -> Result<(bool,bool,BTreeSet<String>)> {
    let complete = columns.contains_key(COMPLETE);
    let partial = columns.contains_key(PARTIAL);
    let mut unknown = columns.keys().filter_map(|s|s.strip_prefix(UNCERTAIN))
        .map(str::to_owned).collect::<BTreeSet<_>>();
    let mut bits = Vec::new();
    for (i,key) in columns.keys().filter_map(|s|s.strip_prefix(MASK)).enumerate() {
        let (part,data) = key.split_once(':').context("invalid Atlas coverage marker")?;
        ensure!(partial && part==format!("{i:04x}") && bits.len()==i*MASK_BYTES
            && bits.len()<MAX_KEYS.div_ceil(8), "missing Atlas coverage chunk");
        let block = STANDARD.decode(data)?;
        ensure!((1..=MASK_BYTES).contains(&block.len()),"invalid Atlas coverage block");
        bits.extend(block);
    }
    if bits.is_empty() {return Ok((complete,partial,unknown));}
    let mut n = 0usize;
    for key in columns.keys().filter(|s|!s.starts_with(':')) {
        let byte = *bits.get(n/8).context("truncated Atlas coverage")?;
        if byte & (1 << (n%8)) != 0 {unknown.insert(key.clone());}
        n += 1;
    }
    ensure!(bits.len()==n.div_ceil(8) && (n%8==0 || bits[n/8]>>(n%8)==0),
        "invalid Atlas coverage extent");
    Ok((complete,false,unknown))
}

// Each key accumulates its own proof count in the same pass that adds
// live rows. Counts for words exclude exact runs. A phrase needs a proof
// from every run, since an exact word set says nothing about adjacency.
// This avoids rescanning the entire base dictionary for each tiny edit.
#[derive(Default)]
struct Incremental {
    required: [usize;2],
    terms: BTreeMap<String,(usize,Rows)>,
    live: usize,
}

impl Incremental {
    fn add(&mut self, input:Columns, translate:&[Option<usize>], postings:&mut usize)
        -> Result<()> {
        let (all_words,mixed,unknown)=coverage(&input)?;
        let needs_words=!all_words || mixed;
        self.required[0]+=usize::from(needs_words);
        self.required[1]+=1;
        let wildcard=unknown.contains("^");
        for (key,rows) in input {
            if key.starts_with(':') {continue;}
            let phrase=key.starts_with('^');
            let contributes=if phrase {!wildcard} else {needs_words};
            let proves=!mixed && contributes && !unknown.contains(&key);
            // Even when every matching row was withdrawn, the first
            // projected run can prove absence on surviving documents.
            // A new dead-only key in a later run can never catch up.
            let first=proves && self.required[usize::from(phrase)]==1;
            if !first && !rows.iter().any(|&(i,_)|translate[i as usize].is_some())
                && !self.terms.contains_key(&key) {continue;}
            let (proofs,list)=self.terms.entry(key).or_default();
            *proofs+=usize::from(proves);
            for (i,w) in rows {
                if let Some(dst)=translate[i as usize] {
                    if list.is_empty() {
                        self.live+=1;
                        ensure!(self.live<=MAX_KEYS,"split large draft vocabulary");
                    }
                    *postings+=1;
                    ensure!(*postings<=MAX_ROWS,"split large draft posting merge");
                    list.push((dst as u32,w));
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> (Columns,bool) {
        let mut sparse=Vec::new();
        let mut bits=vec![0u8;self.live.div_ceil(8)];
        let mut columns=Columns::new();
        for (key,(proofs,mut rows)) in self.terms {
            if rows.is_empty() {continue;}
            let i=columns.len();
            if proofs!=self.required[usize::from(key.starts_with('^'))] {
                bits[i/8]|=1 << (i%8);
                if sparse.len()<=8 {sparse.push(format!("{UNCERTAIN}{key}"));}
            }
            rows.sort_unstable_by_key(|r|r.0);
            columns.insert(key,rows);
        }
        mark_coverage(&mut columns,sparse,bits);
        (columns,self.required[0]==0)
    }
}

fn mark_coverage(columns:&mut Columns,sparse:Vec<String>,bits:Vec<u8>) {
    if sparse.len()<=8 {
        for flag in sparse {columns.insert(flag,vec![(0,1)]);}
    } else {
        columns.insert(PARTIAL.to_owned(),vec![(0,1)]);
        for (i,chunk) in bits.chunks(MASK_BYTES).enumerate() {
            columns.insert(format!("{MASK}{i:04x}:{}",STANDARD.encode(chunk)),vec![(0,1)]);
        }
    }
}

// Match the automatic source tier used by compile15::Tape. Replaying a
// full capture from a draft should not upgrade its original evidence tier.
pub(crate) fn retained(d: &store::Document) -> (&'static str, &str) {
    let full = d.text.len() <= 1024 || d.quality >= 0.8;
    let mut end = if full {
        d.text.len().min(16_384)
    } else if d.quality >= 0.45 {
        d.text.len().min(1_536)
    } else {
        return ("compact", "");
    };
    if end == d.text.len() {
        return ("full", &d.text);
    }
    while !d.text.is_char_boundary(end) { end -= 1; }
    // A clipped UTF-8 token must never establish a literal match.
    ("passage", d.text[..end].trim_end_matches(boundary))
}

use crate::draft_words::{digest, Capture, Edge};

pub(crate) fn encode_draft(
    docs: &[store::Document], digests: &[[u8;32]], signals: &[(f64,f64)],
) -> Result<Vec<u8>> {
    let (pages,columns,complete,pairs,bridges)=prepare(docs,digests,signals,None)?;
    let dict=doc20::dictionary(&columns,pages.len());
    encode_with(pages,columns,complete,&dict,&pairs,&bridges,None)
}

// Select terms, count frequencies, and choose phrase evidence ONCE. Local
// top-k selection can lose a term just outside a shard's vocabulary even
// when that term is globally important. Partition only after scoring.
pub(crate) fn encode_shards(
    captured: Capture, digests: &[[u8;32]], signals: &[(f64,f64)],
) -> Result<Vec<(usize,Vec<u8>)>> {
    let (docs,leads,projection)=captured.finish(digests)?;
    let (pages,columns,complete,pairs,bridges)=prepare(&docs,digests,signals,Some((&leads,projection)))?;
    drop((docs,leads));
    let n=pages.len();
    let bounds=doc20::boundaries(&pages,&columns);
    let dict=doc20::dictionary(&columns,n);
    let mut input=pages.into_iter();
    let mut output=Vec::with_capacity(bounds.len());
    let mut start=0;
    for end in bounds {
        let local=input.by_ref().take(end-start).collect::<Vec<_>>();
        let mut slice=Columns::new();
        for (key,rows) in &columns {
            let a=rows.partition_point(|r|r.0<start as u32);
            let b=rows.partition_point(|r|r.0<end as u32);
            if a!=b {
                slice.insert(key.clone(),rows[a..b].iter().map(|&(i,w)|(i-start as u32,w)).collect());
            }
        }
        let bytes=encode_with(local,slice,complete,&dict,if pairs.is_empty(){&[]}else{&pairs[start..end]},
            if bridges.is_empty(){&[]}else{&bridges[start..end]},None)?;
        output.push((end-start,bytes));
        start=end;
    }
    Ok(output)
}

// Allocate independent witnesses to the strongest score rows. An exact
// phrase needs one contiguous source interval. Adjacent words in two
// unrelated intervals must never become a synthetic phrase.
fn witnesses<'a>(columns:&'a Columns,lens:&[u32],tokens:u64)->(Vec<&'a str>,Vec<Vec<u32>>) {
    let n=lens.len();
    // A witness refers to the same spelling on many pages. Store one
    // borrowed slice per key and a four-byte reference per occurrence.
    let mut labels=Vec::new();
    let mut needs=vec![Vec::new();n];
    let norm=|i:u32|tokens/n as u64+3*u64::from(lens[i as usize]);
    for (name,list) in columns {
        let term=name.strip_prefix('^').unwrap_or(name);
        let phrase=name.starts_with('^');
        if term.len()<3 || list.len()<if phrase {16} else {32} {continue;}
        let id=labels.len() as u32;
        labels.push(term);
        // Single-word leaders are a poor proxy for the winners of
        // conjunctions. Also preserve occurrences in lower ranked rows.
        let depth=if phrase || list.len()<=n/3 {list.len()} else {512};
        if list.len()<=depth {
            for &(i,_) in list {needs[i as usize].push(id);}
            continue;
        }
        let mut top=list.to_vec();
        if list.len()>depth {
            top.select_nth_unstable_by(depth,|&(a,x),&(b,y)|
                (u64::from(y)*norm(a)).cmp(&(u64::from(x)*norm(b))).then(a.cmp(&b)));
            top.truncate(depth);
        }
        for (i,_) in top {needs[i as usize].push(id);}
    }
    (labels,needs)
}

fn cut<'a>(text:&'a str,cap:usize,needs:&[&str])->(&'a str,Vec<(usize,String)>) {
    if text.len()<=cap {return (text,Vec::new());}
    let mut end=cap;
    while !text.is_char_boundary(end) {end-=1;}
    let prefix=text[..end].trim_end_matches(boundary);
    let mut spans=Vec::new();
    let lower=text.to_ascii_lowercase();
    // Scan the body only once for a large set of whole words. Keep the
    // separate phrase path for adjacent literals and case-sensitive forms.
    // The full token must agree, so a preceding substring cannot mask it.
    let mut pending=std::collections::HashSet::new();
    for &term in needs {
        if needs.len()>=16 && !term.is_empty() && term.chars().all(boundary) {
            pending.insert(term);
            continue;
        }
        // Preserve the case-sensitive phrase evidence as well as a
        // folded spelling when they occur at different positions.
        let phrase=term.contains(' ');
        for source in [lower.as_str(),text].into_iter().take(if phrase {2} else {1}) {
            if let Some((at,_))=source.match_indices(term).find(|(i,_)|
                !text[..*i].chars().next_back().is_some_and(boundary) &&
                !text[*i+term.len()..].chars().next().is_some_and(boundary)) {
                let stop=at+term.len();
                if stop>prefix.len() {spans.push((at,stop));}
            }
        }
    }
    // unicode61 removes many accents that the strict literal matcher
    // must keep. Preserve those original spellings with their byte offsets.
    let mut lo=None;
    for (i,c) in text.char_indices().chain(std::iter::once((text.len(),' '))) {
        if boundary(c) {lo.get_or_insert(i);}
        else if let Some(start)=lo.take() {
            let word=&text[start..i];
            // Remove even a prefix match. Only the first occurrence of
            // each token supplies its independent witness in either path.
            if !pending.is_empty() && pending.remove(&lower[start..i]) && i>prefix.len() {
                spans.push((start,i));
            }
            let long=word.len()>=12 && word.bytes().all(|c|c.is_ascii_alphabetic());
            if i>prefix.len() && (!word.is_ascii() || long && start<640) {
                // Keep one adjacent lexical neighbor when accent folding
                // would otherwise destroy an original literal pair.
                let a=if start>0 && !long && text[..start].ends_with(' ') {
                    text[..start-1].trim_end_matches(boundary).len().max(prefix.len())
                } else {start};
                let b=if text[i..].starts_with(' ') && (!long || text[i+1..].bytes()
                    .take_while(|c|c.is_ascii_alphabetic()).count()>=7) {
                    text.len()-text[i+1..].trim_start_matches(boundary).len()
                } else {i};
                spans.push((a,b));
            }
        }
    }
    spans.sort_unstable();
    let mut joined=Vec::<(usize,usize)>::new();
    for (a,b) in spans {
        if let Some(previous)=joined.last_mut().filter(|x|a<=x.1+2) {
            previous.1=previous.1.max(b);
        } else {joined.push((a,b));}
    }
    if joined.len()>128 {return (text,Vec::new());}
    // Clip only at source boundaries. A quotation can start inside the
    // display and extend past its end. Fold that exact interval into the
    // display once. This recovers adjacency across the cut without ever
    // joining bytes across a gap. Do this while the verified body is
    // available so old readers and snapshots retain the same excerpts.
    let mut prefix=prefix;
    if let Some(&(a,b))=joined.first() {
        if a<prefix.len() && b>prefix.len() {
            prefix=&text[..b];
            // The passage verifier treats the last token at the 1,536
            // byte boundary as potentially clipped. Preserve the explicit
            // quotation for that case to retain the literal proof.
            if b<1533 {joined.remove(0);}
        }
    }
    (prefix,joined.into_iter().map(|(a,b)|(a,text[a..b].to_owned())).collect())
}

fn prepare(
    docs: &[store::Document], digests: &[[u8;32]], signals: &[(f64,f64)],
    captured: Option<(&[Box<[u8]>],crate::draft_words::Projection)>,
) -> Result<(Vec<Doc>,Columns,bool,Vec<Vec<Edge>>,gaps24::Gaps)> {
    ensure!((1..=LIMIT).contains(&docs.len()) && digests.len()==docs.len()
            && signals.len()==docs.len(), "invalid Atlas draft extent");
    let (leads,(lens,columns,salient,pairs))=match captured {
        Some((leads,projection)) => {
            ensure!(leads.len()==docs.len(),"missing streaming draft lead");
            (Some(leads),projection)
        }
        None => (None,crate::draft_words::columns(docs)?),
    };
    ensure!(lens.len()==docs.len(), "missing draft norms");
    let tokens = lens.iter().map(|&len| u64::from(len)).sum::<u64>();
    let (labels,needs)=if salient.is_empty() {(Vec::new(),Vec::new())}
        else {witnesses(&columns,&lens,tokens)};
    let mut terms=Vec::new();
    let mut pages = Vec::with_capacity(docs.len());
    let mut bridges=Vec::new();
    let mut bytes = 0usize;
    for (i,d) in docs.iter().enumerate() {
        let decoded;
        let (mut tier, lead) = if let Some(leads)=leads {
            // Capture verified the full body before discarding its suffix.
            decoded=store::unpack(&leads[i])?;
            (d.tier.as_str(),decoded.as_str())
        } else {
            ensure!(digest(&d.text)==digests[i], "draft body identity mismatch");
            retained(d)
        };
        let (text,quotes)=if let Some(strong)=salient.get(i) {
            let cap=crate::draft_words::display_limit(lead,*strong);
            terms.clear();
            terms.extend(needs[i].iter().map(|&id|labels[id as usize]));
            cut(lead,cap,&terms)
        } else {(lead,Vec::new())};
        if text.len()<lead.len() {tier="passage";}
        bytes+=quotes.iter().map(|(_,q)|q.len()+12).sum::<usize>();
        bytes += d.url.len() + d.title.len() + d.lang.len() + text.len() + 96;
        ensure!(bytes <= MAX_RAW, "split large draft document plane");
        let (seo,pagerank) = signals[i];
        ensure!(lens[i]>0 && [seo,pagerank,d.quality].into_iter()
            .all(|v| (0.0..=1.0).contains(&v)), "invalid draft rank signal");
        pages.push(Doc {
            len:lens[i], url:d.url.clone(), title:d.title.clone(), lang:d.lang.clone(),
            tier:tier.to_owned(), display:text.to_owned(), quotes,
            timestamp:d.timestamp, digest:digests[i], quality:d.quality, seo, pagerank,
        });
        if !pairs.is_empty() {bridges.push(gaps24::capture(pages.last().unwrap(),lead)?);}
    }
    Ok((pages,columns,tokens <= 65_535,pairs,bridges))
}

// Keep the wire format independently readable by Atlas. The row permutation
// affects dictionary locality only. Scores and original ordinals are checked
// after decoding the final frame, before the manifest may reference it.
#[cfg(test)]
fn encode(docs: Vec<Doc>, columns: Columns, complete: bool) -> Result<Vec<u8>> {
    let dict=doc20::dictionary(&columns,docs.len());
    encode_with(docs,columns,complete,&dict,&[],&[],None)
}

fn encode_with(docs: Vec<Doc>, mut columns: Columns, complete: bool,dict:&[u8],
               proposed:&[Vec<Edge>],bridges:&[Vec<u8>],merge:Option<usize>) -> Result<Vec<u8>> {
    ensure!((1..=LIMIT).contains(&docs.len()), "invalid Atlas draft size");
    if complete {
        // Reserved field namespace outside the term alphabet. The claim is
        // about short word coverage only, never phrase or prefix coverage.
        columns.insert(COMPLETE.to_owned(), vec![(0,1)]);
    }
    if columns.is_empty() {
        // A mask may remove the last occurrence of every indexed word.
        columns.insert(PARTIAL.to_owned(), vec![(0,1)]);
    }
    ensure!(columns.len()<=MAX_KEYS &&
        columns.values().map(Vec::len).sum::<usize>()<=MAX_ROWS, "split Atlas draft columns");
    let mut order=(0..docs.len()).collect::<Vec<_>>();
    order.sort_by_cached_key(|&i|{
        let d=&docs[i];
        (d.lang.as_str(),d.url.split('/').nth(2).unwrap_or_default(),d.display.as_str(),i)
    });
    ensure!(order.len()==docs.len() && order.iter().all(|&i| i<docs.len()),
            "invalid draft placement");
    // Physical placement and the posting permutation solve different
    // problems. Small deltas skip the large-run document competition.
    let large=docs.len()>=512;
    let (pages,saved)=if large {
        let (old,new)=doc20::both(&docs,&order,dict)?;
        if new.len()<old.len() {let margin=old.len()-new.len(); (new,margin)} else {(old,0)}
    } else {(doc_frame_at(&docs,&order,5,false)?,0)};
    let (mut scores,_)=pack_ordered(&docs,&columns,if large {15} else {5},large)?;
    let ceiling=scores.len()+saved;
    let (plane,chosen,filled)=order24::encode(&docs,&columns,&mut scores,saved,proposed,
        bridges,merge.is_some())?;
    let mut file = MAGIC.to_vec();
    file.push(Profile::Balanced as u8);
    put(&mut file, docs.len());
    // A compaction may preserve more facts than a fresh projection. Accept
    // such a merge only when it fits in the source files it replaces.
    let baseline=file.len()+pages.len()+ceiling+64;
    let limit=baseline.max(merge.unwrap_or(0));
    ensure!(file.len()+pages.len()+scores.len()+plane.len()+64<=limit,
            "draft frame budget exceeded");
    file.extend(pages);
    file.extend(scores);
    file.extend(plane);
    file.extend_from_slice(fingerprint(&columns).as_bytes());
    let hash = blake3::hash(&file);
    file.extend_from_slice(hash.as_bytes());
    ensure!(file.len() <= MAX_FILE, "oversized Atlas draft");
    let (roundtrip,edges) = Atlas::with_order(&file)?;
    ensure!(edges.rows==chosen && edges.gaps==filled,"adjacency round trip mismatch");
    ensure!(roundtrip.docs == docs && roundtrip.columns == columns,
            "draft round trip mismatch");
    Ok(file)
}

// A merge is a sparse change of coordinates, not another corpus analysis.
// Each surviving posting maps from its file ordinal through its stable ID
// to the rank of that ID in the live union. Holes have no image.
pub(crate) fn merge_drafts(
    parts: &[(PathBuf,Vec<i64>)], dead: &BTreeSet<i64>,
) -> Result<(Vec<i64>,Vec<u8>)> {
    let mut ids = Vec::new();
    for (_,map) in parts {
        ensure!(!map.is_empty() && map.len()<=LIMIT && map[0]>0
                && map.windows(2).all(|p| p[0]<p[1]), "invalid draft ordinal map");
        for &id in map {
            if dead.contains(&id) { continue; }
            ensure!(ids.len()<LIMIT, "split large draft merge");
            ids.push(id);
        }
    }
    if ids.is_empty() { return Ok((ids, Vec::new())); }
    ids.sort_unstable();
    ensure!(ids.windows(2).all(|p|p[0]!=p[1]), "overlapping draft maps");
    let mut docs = (0..ids.len()).map(|_|Doc::default()).collect::<Vec<_>>();
    let mut vocabulary=Incremental::default();
    let mut adjacent=vec![Vec::<Edge>::new();ids.len()];
    let mut bridges=vec![Vec::<u8>::new();ids.len()];
    let mut source_bytes=0usize;
    let mut bytes = 0usize;
    let mut postings = 0usize;
    for (path,map) in parts {
        let translate = map.iter().map(|id| ids.binary_search(id).ok()).collect::<Vec<_>>();
        if translate.iter().all(Option::is_none) { continue; }
        let data=read_file(path,MAX_FILE)?;
        source_bytes=source_bytes.checked_add(data.len()).context("merge source size")?;
        let (input,mut positions) = Atlas::with_order(&data)?;
        drop(data);
        ensure!(input.profile==Profile::Balanced && input.docs.len()==map.len(),
                "unexpected draft merge source");
        for (i,d) in input.docs.into_iter().enumerate() {
            if let Some(dst) = translate[i] {
                bytes += d.url.len() + d.title.len() + d.lang.len() + d.display.len() + 96
                    + d.quotes.iter().map(|(_,q)| q.len()+12).sum::<usize>();
                ensure!(bytes<=MAX_RAW, "split large draft merge");
                docs[dst] = d;
                if !positions.gaps.is_empty() {bridges[dst]=std::mem::take(&mut positions.gaps[i]);}
                if !positions.rows.is_empty() {adjacent[dst]=std::mem::take(&mut positions.rows[i]);}
            }
        }
        vocabulary.add(input.columns,&translate,&mut postings)?;
    }
    let (columns,complete)=vocabulary.finish();
    let dict=doc20::dictionary(&columns,docs.len());
    Ok((ids,encode_with(docs,columns,complete,&dict,&adjacent,&bridges,Some(source_bytes))?))
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn grouped_scores_round_trip_and_reject_bad_stream_extents() -> Result<()> {
        let docs=vec![Doc {len:1,tier:"full".into(),display:"earth".into(),..Doc::default()}];
        let mut columns=Columns::new();
        for i in 0..512u32 {columns.insert(format!("école{i}"),vec![(0,i+1)]);}
        columns.insert("earth".into(),vec![(0,5)]);
        let (encoded,_)=pack_ordered(&docs,&columns,2,true)?;
        let mut raw=Input(&encoded).frame()?;
        assert!(raw.starts_with(&[0,0]));
        assert_eq!(unpack_columns(&raw,&docs)?,columns);
        assert!(unpack_columns(&raw[..raw.len()-1],&docs).is_err());
        raw.push(0);
        assert!(unpack_columns(&raw,&docs).is_err());
        assert!(unpack_columns(&[0,0,0],&docs).is_err());
        Ok(())
    }

    #[test]
    fn grouped_intervals_keep_absolute_offsets_and_read_legacy_frames() -> Result<()> {
        let mut docs=vec![
            Doc {len:22,tier:"passage".into(),display:"sky".into(),
                 quotes:vec![(301,"شمال".into()),(1600,"earth science".into())],
                 ..Doc::default()},
            Doc {len:4,tier:"full".into(),display:"lake".into(),..Doc::default()},
        ];
        for delta in [false,true] {
            let data=doc_frame_at(&docs,&[1,0],1,delta)?;
            let raw=Input(&data).frame()?;
            assert_eq!(unpack_docs(&raw,2)?,docs);
            assert!(unpack_docs(&raw[..raw.len()-1],2).is_err());
        }
        docs[0].quotes[1].0=302;
        assert!(doc_frame_at(&docs,&[0,1],1,true).is_err());
        Ok(())
    }

    #[test]
    fn single_pass_witnesses_match_scalar_cut() {
        let terms=["bridge","tall","lamp","side","TALL","x","lamp post","face","faces",
                   "man","مركز","x1","fig","bear"];
        let repeated=terms.repeat(3);
        for body in ["Bridge tall Bridge x1x1 x1 long side. BEAR bear lamp post مركز.",
                     "lamp post faces lighthouse, façade! fig man. tall—TALL bridge x."] {
            for at in 0..body.len() {
                assert_eq!(cut(body,at,&terms),cut(body,at,&repeated));
            }
        }
    }

    #[test]
    fn new_capture_extends_only_a_verified_overlapping_quote() {
        let body="café north shore through the old harbor";
        let cap="café north ".len();
        let (lead,quotes)=cut(body,cap,&["north shore","harbor"]);
        assert_eq!(lead,"café north shore");
        assert_eq!(quotes,vec![(body.find("harbor").unwrap(),"harbor".to_owned())]);
        let (lead,quotes)=cut(body,cap,&["harbor"]);
        assert_eq!(lead,"café north ");
        assert_eq!(&body[quotes[0].0..],quotes[0].1.as_str());
    }

    #[test]
    fn short_display_preserves_independent_source_intervals() {
        let body="text ahead of the lead. Shore Station with many other words then شمال محطة.";
        let (prefix,quotes)=cut(body,14,&["shore station","شمال","shore","station","tion"]);
        assert_eq!(prefix,"text ahead of ");
        assert_eq!(quotes.len(),2);
        for (at,q) in &quotes {assert_eq!(q,&body[*at..*at+q.len()]);}
        assert_eq!(quotes[0].1,"Shore Station");
        assert_eq!(quotes[1].1,"then شمال محطة");
    }

    fn page(id: i64, word: &str) -> store::Document {
        store::Document {
            url: format!("https://example.test/record/{id}"),
            title: format!("Record {id}"), text: format!("{word} {} tailword", "café ".repeat(512)),
            tier:"full".into(), lang:"en".into(), quality:0.5,
            timestamp:42+id, ..store::Document::default()
        }
    }

    #[test]
    fn compressed_stream_matches_source_tiers_and_rejects_bad_hashes() -> Result<()> {
        let mut docs=[page(1,"orbit"),page(2,"evidence"),page(3,"مدار")];
        docs[1].quality=0.1;
        docs[2].quality=0.9;
        let hashes=docs.iter().map(|d|digest(&d.text)).collect::<Vec<_>>();
        let mut capture=Capture::default();
        assert!(capture.push(docs[0].clone(),[0;32]).is_err());
        for (d,&hash) in docs.iter().zip(&hashes) {capture.push(d.clone(),hash)?;}
        let signals=[(0.2,0.3);3];
        let expected=prepare(&docs,&hashes,&signals,None)?;
        let (meta,leads,index)=capture.finish(&hashes)?;
        assert!(meta.iter().all(|d|d.text.is_empty()));
        let actual=prepare(&meta,&hashes,&signals,Some((&leads,index)))?;
        assert_eq!(expected,actual);
        Ok(())
    }

    #[test]
    fn incremental_proofs_cover_dead_rows_and_respect_legacy_wildcards() -> Result<()> {
        let mut index=Incremental::default();
        let mut count=0;
        let base=Columns::from([
            ("orbit".into(),vec![(0,5)]),
            ("^orbit east".into(),vec![(0,5)]),
            (format!("{UNCERTAIN}^"),vec![(0,1)]),
        ]);
        index.add(base,&[None,Some(0)],&mut count)?;
        let edit=Columns::from([
            ("orbit".into(),vec![(0,25)]),
            ("new".into(),vec![(0,5)]),
            ("^orbit east".into(),vec![(0,5)]),
            (COMPLETE.into(),vec![(0,1)]),
        ]);
        index.add(edit,&[Some(1)],&mut count)?;
        let (columns,complete)=index.finish();
        let (_,blanket,unknown)=coverage(&columns)?;
        assert_eq!(count,3);
        assert!(!complete && !blanket);
        assert!(unknown.contains("new") && unknown.contains("^orbit east"));
        assert!(!unknown.contains("orbit"));
        assert_eq!(columns["orbit"],[(1,25)]);
        Ok(())
    }

    #[test]
    fn auto_prefix_matches_passage_policy_even_for_full_captures() {
        let mut d = page(1,"evidence");
        let (tier,text) = retained(&d);
        assert!(d.text.starts_with(text) && text.len()<=1536);
        assert_eq!(tier, "passage");
        assert!(!text.ends_with(boundary));
        d.quality=0.1;
        assert_eq!(retained(&d), ("compact",""));
        d.quality=0.9;
        assert_eq!(retained(&d), ("full",d.text.as_str()));
        d.text = "عراق ".repeat(5000);
        let (tier,text)=retained(&d);
        assert_eq!(tier, "passage");
        assert!(text.len()<=16384 && text.len()>16360 && d.text.starts_with(text));
        assert!(!text.ends_with(boundary));
        d.text = "short".into();
        d.quality = 0.1;
        assert_eq!(retained(&d), ("full","short"));
    }

    #[test]
    fn archive_rebases_interleaved_and_masked_ordinals_without_retokenizing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut parts = Vec::new();
        for (k,map) in [vec![2,6],vec![3,4]].into_iter().enumerate() {
            let docs = map.iter().map(|&id| page(id,if id==3 {"hidden"} else {"exposed"}))
                .collect::<Vec<_>>();
            let hashes = docs.iter().map(|d| digest(&d.text)).collect::<Vec<_>>();
            let signals = vec![(0.2,0.3);docs.len()];
            let file = encode_draft(&docs,&hashes,&signals)?;
            let index = Atlas::load(&file)?;
            assert_eq!(index.profile,Profile::Balanced);
            assert!(index.columns.contains_key(COMPLETE));
            assert!(index.docs.iter().all(|d| !d.display.contains("tailword")));
            assert!(encode_draft(&docs,&[[0;32];2],&signals).is_err());
            let path = tmp.path().join(format!("{k}.sft"));
            fs::write(&path,file)?;
            parts.push((path,map));
        }
        let (ids,merged)=merge_drafts(&parts,&BTreeSet::from([3]))?;
        assert_eq!(ids,vec![2,4,6]);
        let result=Atlas::load(&merged)?;
        assert_eq!(result.columns["tailword"],vec![(0,5),(1,5),(2,5)]);
        assert!(!result.columns.contains_key("hidden"));
        assert!(result.columns.contains_key(COMPLETE));
        assert_eq!(result.docs[1].timestamp,46);
        assert_eq!(result.docs[2].digest,digest(&page(6,"exposed").text));
        let (empty_ids,empty_file)=merge_drafts(&parts,&BTreeSet::from([2,3,4,6]))?;
        assert!(empty_ids.is_empty() && empty_file.is_empty());
        // Simulate a base that had projected away a body word. Merging
        // in exact rows from a delta cannot certify its absence in the base.
        let mut base = Atlas::load(&fs::read(&parts[0].0)?)?;
        base.columns.remove(COMPLETE);
        base.columns.remove("tailword");
        fs::write(&parts[0].0, encode(base.docs,base.columns,false)?)?;
        let (_,mixed) = merge_drafts(&parts,&BTreeSet::new())?;
        let mixed = Atlas::load(&mixed)?;
        let (complete,blanket,unknown) = coverage(&mixed.columns)?;
        assert!(!complete && !blanket);
        assert!(unknown.contains("tailword"));
        assert!(unknown.iter().any(|k|k.starts_with("^hidden ")));
        assert!(!unknown.contains("exposed"));
        parts[0].1[1]=4;
        assert!(merge_drafts(&parts,&BTreeSet::new()).is_err());
        Ok(())
    }

    #[test]
    fn large_mixed_merges_keep_proven_exclusions_across_compactions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut parts = Vec::new();
        for (first,prefix) in [(1i64,"left"),(3,"right")] {
            let ids = vec![first,first+1];
            let docs = ids.iter().map(|id|Doc {
                url: format!("https://example.test/{id}"), tier:"compact".into(),
                len:2_000, timestamp:*id, ..Doc::default()
            }).collect();
            let mut columns = Columns::new();
            columns.insert("anchor".into(),vec![(0,5),(1,5)]);
            columns.insert("blocked".into(),vec![(0,5)]);
            for i in 0..1_600 {
                columns.insert(format!("{prefix}{i}"),vec![(0,5)]);
            }
            let path = tmp.path().join(prefix);
            fs::write(&path,encode(docs,columns,false)?)?;
            parts.push((path,ids));
        }
        let (ids,data) = merge_drafts(&parts,&BTreeSet::new())?;
        let mut index = Atlas::load(&data)?;
        let (complete,blanket,unknown) = coverage(&index.columns)?;
        assert!(!complete && !blanket);
        assert_eq!(unknown.len(),3_200);
        assert!(unknown.contains("left0") && unknown.contains("right1599"));
        assert!(!unknown.contains("blocked"));
        assert_eq!(index.columns.keys().filter(|k|k.starts_with(MASK)).count(),2);
        index.columns.retain(|k,_| !k.starts_with(":@mask:0000:"));
        assert!(coverage(&index.columns).is_err());
        let path = tmp.path().join("merged");
        fs::write(&path,data)?;
        let segments = [std::sync::Arc::new(Segment::open_draft(&path,ids.clone())?)];
        let query = |q:&str|search_draft(&segments,&[Vec::new()],4,8_000,
            &Search{q:q.into(),lexical:true,..Search::default()});
        let hits = query("anchor -blocked")?;
        assert_eq!(hits["partial"],false);
        assert_eq!(hits["candidates"],2);
        let unsafe_hits = query("anchor -left0")?;
        assert_eq!(unsafe_hits["partial"],true);
        assert_eq!(unsafe_hits["candidates"],0);
        let (ids,data) = merge_drafts(&[(path,ids)],&BTreeSet::from([1]))?;
        assert_eq!(ids,vec![2,3,4]);
        let (_,blanket,unknown) = coverage(&Atlas::load(&data)?.columns)?;
        assert!(!blanket && !unknown.contains("blocked"));
        assert_eq!(unknown.len(),1_600);
        assert!(unknown.contains("right1599"));
        Ok(())
    }
}
