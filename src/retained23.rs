//! Recover proofs of adjacency from resident version 4 fields. Every anchor
//! is a necessary condition on a *visible* hit. Its selectivity never proves
//! adjacency. Missing positions in a clipped body still count as uncertainty.
use super::{phrase_frequency, seek, Atom, Doc, Rows, Segment, Slice};
use anyhow::{ensure, Result};

/// These keys are private to the query. A colon cannot occur in a unicode61
/// word. In particular a scoped phrase must never borrow a weighted all-field
/// column with the same spelling.
pub(super) fn key(atom: &Atom) -> Option<String> {
    if atom.terms.len() < 2 { return None; }
    match atom.field {
        Some(f @ (1|2)) => Some(format!("^:{f}{}", atom.terms.join(" "))),
        None => Some(format!("^{}", atom.terms.join(" "))),
        _ => None,
    }
}

// KMP is linear even for long, highly overlapping repeated terms. Each
// call starts a separate field or quotation. The prefix table is shared
// by every candidate in one range.
struct Pattern<'a> {
    terms: &'a [String],
    prefix: Vec<usize>,
}

impl<'a> Pattern<'a> {
    fn new(terms: &'a [String]) -> Self {
        let mut prefix = vec![0; terms.len()];
        for i in 1..terms.len() {
            let mut j = prefix[i-1];
            while j > 0 && terms[j] != terms[i] { j = prefix[j-1]; }
            prefix[i] = j + usize::from(terms[i] == terms[j]);
        }
        Self { terms, prefix }
    }

    fn count(&self, text: &str) -> Result<u32> {
        let (mut j, mut count) = (0usize, 0u32);
        let mut accept = |word: &str| {
            // Non-ASCII words passed here have already been normalized.
            while j > 0 && !word.eq_ignore_ascii_case(&self.terms[j]) { j = self.prefix[j-1]; }
            if word.eq_ignore_ascii_case(&self.terms[j]) { j += 1; }
            if j == self.terms.len() {
                count += 1;
                j = self.prefix[j-1];
            }
        };
        if text.is_ascii() {
            for word in text.split(|c: char| !c.is_ascii_alphanumeric()) {
                if !word.is_empty() { accept(&word[..word.len().min(32768)]); }
            }
        } else {
            for word in crate::tokenize::stream_words(text)? { accept(&word); }
        }
        Ok(count)
    }

    fn weight(&self, doc: &Doc, field: Option<u32>, hot: &Segment, ordinal: usize) -> Result<u32> {
        match field {
            Some(1) => Ok(25*self.count(&doc.title)?),
            Some(2) => Ok(2*self.count(&doc.url)?),
            None => {
                let mut n = self.count(&doc.display)?;
                for (offset, quote) in hot.index.quotes.iter(ordinal) {
                    if offset >= doc.display.len() { n += self.count(quote)?; }
                }
                Ok(5*n + 25*self.count(&doc.title)? + 2*self.count(&doc.url)?)
            }
            _ => anyhow::bail!("unsupported retained field"),
        }
    }
}

type List<'a> = &'a [(u32,u32)];

/// Overlap two adjacent pairs at a shared *occurrence* of their middle
/// word. The occurrences supporting a left extension and a right extension
/// are both subsets of the middle word's positions. Their intersection
/// has weight at least left + right - middle by inclusion-exclusion.
/// Iterate that inequality, keeping the minimum pair weight as an upper
/// bound. Each position has the constant weight of its field, so the
/// argument works across title, URL and body and with repeated terms.
#[derive(Default)]
struct Overlap<'a> {
    pairs: Vec<(List<'a>,List<'a>)>,
    middle: Vec<List<'a>>,
}

impl<'a> Overlap<'a> {
    fn prepare(hot: &'a Segment, terms: &[String], axes: &mut Vec<List<'a>>) -> Self {
        let mut plan = Self::default();
        if hot.mixed || hot.uncertain.contains("^") { return plan; }
        let mut possible = true;
        for word in &terms[1..terms.len()-1] {
            match hot.index.columns.get(word) {
                Some(list) if !hot.uncertain.contains(word) => plan.middle.push(list),
                _ => { possible = false; break; }
            }
        }
        // Only a complete column is a necessary condition on every
        // document. A local adjacency contributes positive proofs only.
        for pair in terms.windows(2) {
            let key = format!("^{} {}",pair[0],pair[1]);
            let listed = hot.index.columns.get(&key).unwrap_or_default();
            if !listed.is_empty() && !hot.uncertain.contains(&key) {
                axes.push(listed);
                if possible { plan.pairs.push((listed,&[])); }
            } else if possible {
                // A merge can bring together a measured column in one
                // input and individual positive edges in another. Each
                // surviving row still has its original full-source weight.
                let extra = hot.adjacent(&pair[0],&pair[1]);
                if listed.is_empty() && extra.is_empty() { possible = false; }
                else { plan.pairs.push((listed,extra)); }
            }
        }
        if possible { plan } else { Self::default() }
    }

    fn bounds(&mut self, doc: u32) -> Option<(u32,u32)> {
        if self.pairs.is_empty() { return None; }
        let mut lower = 0i64;
        let mut upper = u32::MAX;
        for (primary,extra) in &mut self.pairs {
            let w = seek(primary,doc).or_else(||seek(extra,doc))?;
            lower += i64::from(w);
            upper = upper.min(w);
        }
        for word in &mut self.middle {
            lower -= i64::from(seek(word,doc)?);
            if lower <= 0 { return None; }
        }
        (lower <= i64::from(upper)).then_some((lower as u32,upper))
    }
}

/// Return all provable rows, including known full-source weights. The second
/// result is true if the snapshot did not certify complete coverage.
pub(super) fn resolve(seg: Slice<'_>, atom: &Atom, known: Option<&[(u32,u32)]>)
    -> Result<(Rows, bool)>
{
    let Slice::Hot(hot,_,_) = seg else { anyhow::bail!("missing retained phrase source"); };
    let terms = &atom.terms;
    ensure!(terms.len() >= 2 && !atom.prefix, "invalid retained phrase");
    // Previously measured phrase lists reaching this branch are explicitly
    // mixed. Keep the writer's uncertainty flag binding for NOT operands.
    let mut partial = known.is_some();
    let known = known.unwrap_or_default();
    let mut axes = Vec::with_capacity(terms.len());
    let mut overlap = if atom.field.is_none() && terms.len() > 2 {
        Overlap::prepare(hot,terms,&mut axes)
    } else { Overlap::default() };
    let mut adjacent = if atom.field.is_none() && terms.len() == 2 {
        hot.adjacent(&terms[0],&terms[1])
    } else { &[] };
    let hash = Segment::pair_hash(&terms[0],&terms[1]);
    for (i,word) in terms.iter().enumerate() {
        if i != 0 && word == &terms[i-1] { continue; }
        if let Some(f) = atom.field {
            if let Some(evidence) = &hot.evidence {
                let Some(rows) = evidence.get(&format!(":{f}{word}")) else {
                    return Ok((Vec::new(),false));
                };
                axes.push(rows);
            }
            continue;
        }
        if let Some(rows) = hot.index.columns.get(word) {
            // A mixed unigram can shadow a retained occurrence from
            // another input. Such a column cannot filter candidates.
            if !hot.mixed && !hot.uncertain.contains(word) { axes.push(rows); }
        } else if hot.certifies_absent(word) {
            return Ok((known.to_vec(),partial));
        } else if word.len()<=128 && !hot.exact_words {
            // A hidden proof need not have an exposed endpoint. Do not
            // filter its row using an index of visible occurrences only.
            if !overlap.pairs.is_empty() || !adjacent.is_empty() { continue; }
            if let Some(evidence) = &hot.evidence {
                partial = true;
                let Some(rows) = evidence.get(word) else {
                    return Ok((known.to_vec(),true));
                };
                axes.push(rows);
            }
        }
    }
    axes.sort_unstable_by_key(|r| r.len());
    axes.dedup_by(|a,b| std::ptr::eq(*a,*b));
    let mut available = known;
    let mut out = Rows::new();
    let mut pattern = None;
    let mut needle = String::new();
    let mut probe = |doc: u32, others: &mut [&[(u32,u32)]]| -> Result<()> {
        if seg.hidden(doc) || seek(&mut available,doc).is_some() { return Ok(()); }
        if !others.iter_mut().all(|list| seek(list,doc).is_some()) { return Ok(()); }
        if !adjacent.is_empty() {
            if let Some(weight) = seek(&mut adjacent,doc) {
                out.push((doc,weight));
                return Ok(());
            }
        }
        let mut proven = 0;
        if !overlap.pairs.is_empty() {
            if let Some((lower,upper)) = overlap.bounds(doc) {
                if lower == upper {
                    out.push((doc,lower));
                    return Ok(());
                }
                proven = lower;
            }
        }
        let d = &hot.index.docs[doc as usize];
        if atom.field.is_none() && d.tier != "full" { partial = true; }
        // This negative filter covers retained text only. A positive
        // bit can never establish adjacency, even on an unclipped page.
        let freq = if !hot.may_have(doc as usize,hash) {
            0
        } else if atom.field.is_none() && terms.len()<=3 {
            if needle.is_empty() { needle = format!("\0{}\0",terms.join("\0")); }
            phrase_frequency(None,seg,doc,&needle,terms)?
        } else {
            pattern.get_or_insert_with(|| Pattern::new(terms))
                .weight(d,atom.field,hot,doc as usize)?
        };
        // The visible occurrences may already account for the entire
        // lower bound. Adding the two counts would double-count them.
        if proven > freq { partial = true; }
        let freq = freq.max(proven);
        if freq != 0 { out.push((doc,freq)); }
        Ok(())
    };
    if let [a,b] = axes.as_slice() {
        let mut result: Result<()> = Ok(());
        super::intersect(a,b,|doc,_,_| {
            result = probe(doc,&mut []);
            result.is_ok()
        });
        result?;
    } else if let Some((first, rest)) = axes.split_first_mut() {
        for &(doc,_) in first.iter() { probe(doc,rest)?; }
    } else {
        // Every possible anchor was incomplete. A full pass over this
        // immutable range cannot cross into a different generation.
        for doc in 0..hot.len() as u32 { probe(doc,&mut [])?; }
    }
    if !known.is_empty() {
        out.extend_from_slice(known);
        out.sort_unstable_by_key(|v| v.0);
    }
    Ok((out,partial))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{Atlas, Columns, Profile, Search, search_draft};
    use std::sync::Arc;

    fn segment(docs: Vec<Doc>, columns: Columns) -> Result<Segment> {
        let n=docs.len();
        let atlas=Atlas { docs, columns, profile:Profile::Balanced, lens:vec![120;n], avg:120.0 };
        let mut hot=Segment::new(atlas, (1..=n as i64).collect())?;
        hot.draft=true;
        Ok(hot)
    }

    fn search(h:Segment, text:&str)->Result<serde_json::Value> {
        let docs=h.len() as u64;
        search_draft(&[Arc::new(h)], &[Vec::new()], docs, docs*120,
            &Search{q:text.into(),lexical:true,..Search::default()})
    }

    fn page(body:&str)->Doc {
        Doc{display:body.into(),tier:"full".into(),len:120,timestamp:123,
            quality:0.5,url:"https://site.test/a".into(),..Doc::default()}
    }

    fn phrase(words: &str) -> Atom {
        Atom { terms: words.split_whitespace().map(str::to_owned).collect(),
            field:None, prefix:false }
    }

    #[test]
    fn hidden_edges_precede_visible_filter_and_respect_scope() -> Result<()> {
        let mut d=page("unrelated");
        d.tier="passage".into();
        let columns=Columns::from([
            ("alpha".into(),vec![(0,10)]),("beta".into(),vec![(0,5)]),
            ("gamma".into(),vec![(0,5)]),
        ]);
        let order=super::super::super::order24::Order {
            rows:vec![vec![(0,1,5),(1,2,5)]],..Default::default()
        };
        let pairs=super::super::adjacent::Pairs::build(&columns,1,order)?;
        let mut h=segment(vec![d],columns)?;
        h.pairs=pairs;
        let seg=Slice::Hot(&h,&[],true);
        let mut q=phrase("alpha beta");
        assert!(!h.may_have(0,Segment::pair_hash("alpha","beta")));
        assert_eq!(resolve(seg,&q,None)?,(vec![(0,5)],false));
        assert!(resolve(Slice::Hot(&h,&[1],true),&q,None)?.0.is_empty());
        // A previously known full-source posting takes precedence.
        assert_eq!(resolve(seg,&q,Some(&[(0,5)]))?,(vec![(0,5)],true));
        q.field=Some(1);
        assert_eq!(resolve(seg,&q,None)?,(vec![],false));
        assert_eq!(resolve(seg,&phrase("alpha beta gamma"),None)?,(vec![(0,5)],false));
        assert!(resolve(seg,&phrase("gamma beta"),None)?.0.is_empty());
        Ok(())
    }

    #[test]
    fn middle_occurrences_must_overlap_and_visible_hits_count_once() -> Result<()> {
        // Row 0 has separate pairs at different occurrences of beta.
        // Row 1 has a visible triple and two extra pairs. The lower
        // bound of 5 might be the very same visible triple.
        let mut docs=vec![page("unrelated"),page("alpha beta gamma"),page("unrelated")];
        for d in &mut docs { d.tier="passage".into(); }
        let edges=vec![(0,5),(1,10),(2,10)];
        let columns=Columns::from([
            ("^alpha beta".into(),edges.clone()),("^beta gamma".into(),edges.clone()),
            ("alpha".into(),edges.clone()),("beta".into(),vec![(0,10),(1,15),(2,15)]),
            ("gamma".into(),edges),
        ]);
        let mut h=segment(docs,columns)?;
        let q=phrase("alpha beta gamma");
        assert_eq!(resolve(Slice::Hot(&h,&[],true),&q,None)?,(vec![(1,5),(2,5)],true));
        // An incomplete middle count is not a valid upper bound.
        h.uncertain.insert("beta".into());
        assert_eq!(resolve(Slice::Hot(&h,&[],true),&q,None)?,(vec![(1,5)],true));
        Ok(())
    }

    #[test]
    fn verify_every_internal_overlap_on_a_long_quote() -> Result<()> {
        let mut d=page("unrelated");
        d.tier="passage".into();
        let weights=vec![(0,10)]; // two occurrences in the hidden suffix
        let mut columns=Columns::new();
        for word in ["alpha","beta","gamma","delta","epsilon",
                     "^alpha beta","^beta gamma","^gamma delta","^delta epsilon"] {
            columns.insert(word.to_owned(),weights.clone());
        }
        let h=segment(vec![d],columns)?;
        assert_eq!(resolve(Slice::Hot(&h,&[],true),&phrase("alpha beta gamma delta epsilon"),None)?,
            (weights,false));
        Ok(())
    }

    #[test]
    fn verify_beyond_4096_and_respect_omitted_suffixes()->Result<()> {
        let n=4100;
        let mut docs=(0..n).map(|_|page("north ice shore")).collect::<Vec<_>>();
        docs[117].tier="passage".into();
        docs[n-1]=page("north shore");
        let all=(0..n as u32).map(|d|(d,5)).collect::<Rows>();
        let columns=Columns::from([("north".into(),all.clone()),("shore".into(),all)]);
        let result=search(segment(docs,columns)?,r#""north shore""#)?;
        assert_eq!(result["partial"],true);
        assert_eq!(result["candidates"],1);
        assert_eq!(result["results"][0]["id"],4100);
        Ok(())
    }

    #[test]
    fn mixed_unigram_cannot_hide_a_visible_hit_or_cross_a_gap()->Result<()> {
        let mut docs=vec![page("shore and north"),page("north shore"),page("north")];
        docs[2].quotes.push((19,"shore".into()));
        docs[2].tier="passage".into();
        let mut h=segment(docs,Columns::from([
            ("north".into(),vec![(0,5)]),("shore".into(),vec![(0,5),(1,5),(2,5)])]))?;
        h.uncertain.insert("north".into());
        let result=search(h,r#""north shore""#)?;
        assert_eq!(result["partial"],true);
        assert_eq!(result["candidates"],1);
        assert_eq!(result["results"][0]["id"],2);
        Ok(())
    }

    #[test]
    fn field_phrases_and_large_overlaps_use_independent_sequences()->Result<()> {
        let mut d=page("alpha beta gamma delta");
        d.title="CAFÉ—crème. Echo echo echo".into();
        d.url="https://site.test/north/shore".into();
        d.tier="passage".into();
        let h=segment(vec![d],Columns::new())?;
        let n=|q:&str|->Result<serde_json::Value> {
            let req=Search{q:q.into(),lexical:true,..Search::default()};
            super::super::search_views(None,&[Slice::Hot(&h,&[],true)],1,120,&req)?
                .ok_or_else(||anyhow::anyhow!("unsupported query"))
        };
        let found=n(r#"intitle:"cafe creme echo echo""#)?;
        assert_eq!(found["partial"],false);
        assert_eq!(found["candidates"],1);
        assert_eq!(n(r#"intitle:"delta cafe""#)?["candidates"],0);
        assert_eq!(n(r#"inurl:"north shore""#)?["candidates"],1);
        assert_eq!(n(r#""alpha beta gamma delta""#)?["candidates"],1);
        let terms=vec!["echo".to_owned();64];
        let pattern=Pattern::new(&terms);
        assert_eq!(pattern.count(&"echo ".repeat(69))?,6);
        Ok(())
    }
}
