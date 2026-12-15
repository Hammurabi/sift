//! Live builder for the original Atlas frame protocol. The document plane
//! carries the Passages prefix exactly once, in the display slot. The same
//! bytes provide both literal proofs and a predictor for frequency columns.
//! Stable document IDs belong to the enclosing generation, not this file.
use super::*;

const LIMIT: usize = 32_768;
const COMPLETE: &str = ":@complete";
const PARTIAL: &str = ":@partial";
const UNCERTAIN: &str = ":@uncertain:";

// Match the automatic source tier used by compile15::Tape. Replaying a
// full capture from a draft should not upgrade its original evidence tier.
fn retained(d: &store::Document) -> (&'static str, &str) {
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

fn digest(text: &str) -> [u8;32] {
    let mut hash = blake3::Hasher::new();
    for word in text.split_whitespace() {
        hash.update(word.as_bytes());
        hash.update(&[0]);
    }
    *hash.finalize().as_bytes()
}

pub(crate) fn encode_draft(
    docs: &[store::Document], digests: &[[u8;32]], signals: &[(f64,f64)],
) -> Result<Vec<u8>> {
    ensure!((1..=LIMIT).contains(&docs.len()) && digests.len()==docs.len()
            && signals.len()==docs.len(), "invalid Atlas draft extent");
    let (lens, columns) = crate::draft_words::columns(docs)?;
    ensure!(lens.len()==docs.len(), "missing draft norms");
    let tokens = lens.iter().map(|&len| u64::from(len)).sum::<u64>();
    let mut pages = Vec::with_capacity(docs.len());
    let mut bytes = 0usize;
    for (i,d) in docs.iter().enumerate() {
        let (tier, text) = retained(d);
        bytes += d.url.len() + d.title.len() + d.lang.len() + text.len() + 96;
        ensure!(bytes <= MAX_RAW, "split large draft document plane");
        ensure!(digest(&d.text)==digests[i], "draft body identity mismatch");
        let (seo,pagerank) = signals[i];
        ensure!(lens[i]>0 && [seo,pagerank,d.quality].into_iter()
            .all(|v| (0.0..=1.0).contains(&v)), "invalid draft rank signal");
        pages.push(Doc {
            len:lens[i], url:d.url.clone(), title:d.title.clone(), lang:d.lang.clone(),
            tier:tier.to_owned(), display:text.to_owned(), quotes:Vec::new(),
            timestamp:d.timestamp, digest:digests[i], quality:d.quality, seo, pagerank,
        });
    }
    encode(pages, columns, tokens <= 65_535)
}

// Keep the wire format independently readable by Atlas. The row permutation
// affects dictionary locality only. Scores and original ordinals are checked
// after decoding the final frame, before the manifest may reference it.
fn encode(docs: Vec<Doc>, mut columns: Columns, complete: bool) -> Result<Vec<u8>> {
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
    let order = plan_layout(&docs, &columns);
    ensure!(order.len()==docs.len() && order.iter().all(|&i| i<docs.len()),
            "invalid draft placement");
    let direct = (0..docs.len()).collect::<Vec<_>>();
    // Compare complete byte prices for ordinary and geometric order. Use
    // stronger entropy coding for archived cohorts than for tiny live edits.
    let large = docs.len() >= 512;
    let mut pages = doc_frame(&docs, &direct)?;
    let mut geometric = false;
    if order != direct {
        let trial = doc_frame(&docs, &order)?;
        geometric = trial.len() < pages.len();
        if geometric { pages = trial; }
    }
    if large {
        let trial = doc_frame_at(&docs, if geometric {&order} else {&direct}, 19)?;
        if trial.len() < pages.len() { pages = trial; }
    }
    let (scores,_) = pack_columns_at(&docs, &columns, if large {17} else {9})?;
    let mut file = MAGIC.to_vec();
    file.push(Profile::Balanced as u8);
    put(&mut file, docs.len());
    file.extend(pages);
    file.extend(scores);
    file.extend_from_slice(fingerprint(&columns).as_bytes());
    let hash = blake3::hash(&file);
    file.extend_from_slice(hash.as_bytes());
    ensure!(file.len() <= MAX_FILE, "oversized Atlas draft");
    let roundtrip = Atlas::load(&file)?;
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
    let mut columns = Columns::new();
    let mut complete = true;
    let mut contributors = 0usize;
    let mut uncertain_phrases = false;
    let mut mixed = false;
    let mut common: Option<BTreeSet<String>> = None;
    let mut bytes = 0usize;
    let mut postings = 0usize;
    for (path,map) in parts {
        let translate = map.iter().map(|id| ids.binary_search(id).ok()).collect::<Vec<_>>();
        if translate.iter().all(Option::is_none) { continue; }
        let mut input = Atlas::load(&read_file(path,MAX_FILE)?)?;
        ensure!(input.profile==Profile::Balanced && input.docs.len()==map.len(),
                "unexpected draft merge source");
        contributors += 1;
        let all_words = input.columns.remove(COMPLETE).is_some();
        complete &= all_words;
        mixed |= input.columns.remove(PARTIAL).is_some();
        uncertain_phrases |= input.columns.contains_key(":@uncertain:^");
        // A word introduced by a small, exact delta cannot certify absence
        // on a larger projected base. Only words covered by every incomplete
        // input retain this property through the change of coordinates.
        if !all_words && !mixed {
            let unknown = input.columns.keys().filter_map(|s|s.strip_prefix(UNCERTAIN))
                .collect::<BTreeSet<_>>();
            if let Some(keys) = &mut common {
                keys.retain(|k| input.columns.contains_key(k) && !unknown.contains(k.as_str()));
            } else {
                common = Some(input.columns.keys()
                    .filter(|s| !s.starts_with([':', '^']) && !unknown.contains(s.as_str()))
                    .cloned().collect());
            }
        }
        for (i,d) in input.docs.into_iter().enumerate() {
            if let Some(dst) = translate[i] {
                bytes += d.url.len() + d.title.len() + d.lang.len() + d.display.len() + 96
                    + d.quotes.iter().map(|(_,q)| q.len()+12).sum::<usize>();
                ensure!(bytes<=MAX_RAW, "split large draft merge");
                docs[dst] = d;
            }
        }
        for (key,rows) in input.columns {
            if key.starts_with(':') {continue;}
            let list = columns.entry(key).or_default();
            for (i,w) in rows {
                if let Some(dst) = translate[i as usize] {
                    postings += 1;
                    ensure!(postings<=MAX_ROWS, "split large draft posting merge");
                    list.push((dst as u32,w));
                }
            }
        }
        columns.retain(|_,list| !list.is_empty());
        ensure!(columns.len()<=MAX_KEYS, "split large draft vocabulary");
    }
    for list in columns.values_mut() { list.sort_unstable_by_key(|r| r.0); }
    if let Some(keys) = common {
        let unknown = columns.keys().filter(|s| !s.starts_with('^') && !keys.contains(*s))
            .take(1025).map(|key| format!("{UNCERTAIN}{key}")).collect::<Vec<_>>();
        mixed |= unknown.len() > 1024;
        if !mixed {
            for flag in unknown {columns.insert(flag,vec![(0,1)]);}
        }
    }
    if mixed {
        columns.insert(PARTIAL.to_owned(),vec![(0,1)]);
    } else if contributors > 1 || uncertain_phrases {
        columns.insert(":@uncertain:^".to_owned(),vec![(0,1)]);
    }
    Ok((ids,encode(docs,columns,complete)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(id: i64, word: &str) -> store::Document {
        store::Document {
            url: format!("https://example.test/record/{id}"),
            title: format!("Record {id}"), text: format!("{word} {} tailword", "café ".repeat(512)),
            tier:"full".into(), lang:"en".into(), quality:0.5,
            timestamp:42+id, ..store::Document::default()
        }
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
        assert!(!mixed.columns.contains_key(COMPLETE));
        assert!(mixed.columns.contains_key(":@uncertain:tailword"));
        assert!(mixed.columns.contains_key(":@uncertain:^"));
        assert!(!mixed.columns.contains_key(":@uncertain:exposed"));
        parts[0].1[1]=4;
        assert!(merge_drafts(&parts,&BTreeSet::new()).is_err());
        Ok(())
    }
}
