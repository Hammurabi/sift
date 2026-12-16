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
            if let Some(evidence) = &hot.evidence {
                partial = true;
                let Some(rows) = evidence.get(word) else {
                    return Ok((known.to_vec(),true));
                };
                axes.push(rows);
            }
        }
    }
    // A complete subphrase column is an additional necessary condition.
    // These can be much rarer than every individual component of a quote.
    if atom.field.is_none() && terms.len()>2 && !hot.mixed && !hot.uncertain.contains("^") {
        for pair in terms.windows(2) {
            let key = format!("^{} {}", pair[0],pair[1]);
            if !hot.uncertain.contains(&key) {
                if let Some(rows) = hot.index.columns.get(&key) { axes.push(rows); }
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
        let d = &hot.index.docs[doc as usize];
        if atom.field.is_none() && d.tier != "full" { partial = true; }
        let freq = if atom.field.is_none() && terms.len()<=3 {
            if needle.is_empty() { needle = format!("\0{}\0",terms.join("\0")); }
            phrase_frequency(None,seg,doc,&needle,terms)?
        } else {
            pattern.get_or_insert_with(|| Pattern::new(terms))
                .weight(d,atom.field,hot,doc as usize)?
        };
        if freq != 0 { out.push((doc,freq)); }
        Ok(())
    };
    if let Some((first, rest)) = axes.split_first_mut() {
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
