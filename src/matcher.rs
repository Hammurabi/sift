//! Exact phrase and Boolean matching over the dense document ordinals of
//! one segment. Keep positions only for the current phrase. Other terms
//! need a sparse frequency list and one bit per document for qualification.
use crate::posting::Posting;
use anyhow::{ensure, Context, Result};
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Atom {
    pub terms: Vec<String>,
    pub field: Option<u32>,
    pub prefix: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum Expr {
    Atom(usize),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>, Box<Expr>),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub doc: u32,
    /// (atom index, term frequency in fifths) in query order.
    pub frequencies: Vec<(usize, u32)>,
}

#[derive(Debug)]
pub(crate) struct Evaluation {
    pub df: Vec<u32>,
    pub hits: Vec<Match>,
}

const FIELD: u32 = 30;
const WEIGHTS: [u32; 3] = [5, 25, 2];
type Frequencies = Vec<(u32, u32)>;

// Adjacent copies of the same word collapse into a single load. Distinct
// sorted integers span exactly k positions iff all k positions are present.
// Keep overlapping runs, e.g. "a a" occurs twice in "a a a".
fn run_starts(positions: &mut Vec<u32>, k: usize) {
    if k == 1 { return; }
    let mut n = 0;
    for end in k - 1..positions.len() {
        let first = positions[end + 1 - k];
        let last = positions[end];
        if last >> FIELD == first >> FIELD && (last - first) as usize == k - 1 {
            positions[n] = first;
            n += 1;
        }
    }
    positions.truncate(n);
}

// Both document IDs and position lists are sorted. Seek past long gaps in
// logarithmic time and otherwise advance a single monotone merge cursor.
fn seek<'a, T>(rows: &mut &'a [T], key: u32, id: impl Fn(&T) -> u32) -> Option<&'a T> {
    let mut tail = *rows;
    if tail.len() >= 16 && id(&tail[15]) < key {
        tail = &tail[tail.partition_point(|entry| id(entry) < key)..];
    } else {
        while tail.first().is_some_and(|v| id(v) < key) { tail = &tail[1..]; }
    }
    *rows = tail;
    tail.first().filter(|v| id(v) == key)
}

fn intersect(starts: &mut Vec<Posting>, next: &[Posting], offset: u32) {
    let mut pending = next;
    starts.retain_mut(|p| {
        let Some(row) = seek(&mut pending, p.doc, |v| v.doc) else { return false };
        let mut positions = row.positions.as_slice();
        p.positions.retain(|&start| {
            let Some(at) = start.checked_add(offset) else { return false };
            at >> FIELD == start >> FIELD && seek(&mut positions, at, |v| *v).is_some()
        });
        !p.positions.is_empty()
    });
}

// Plan a phrase by actual local document frequency. Posting lists in
// memory are capped by the worker's staging share; if a phrase exceeds it,
// keep the rarest anchor seen so far and stream the remaining checks. The
// transformed anchor stores phrase-start coordinates, never relative fields.
fn anchor(start:&mut Vec<Posting>, offset:u32, lengths:&[u32], field:Option<u32>) {
    start.retain_mut(|p| {
        if lengths[p.doc as usize]==0 { return false; }
        p.positions.retain_mut(|x| {
            let f=*x>>FIELD;
            if field.is_some_and(|wanted|wanted!=f) || (*x & ((1u32<<FIELD)-1))<offset {
                return false;
            }
            *x-=offset;
            true
        });
        !p.positions.is_empty()
    });
}

pub(crate) fn frequencies(atom: &Atom, lengths: &[u32],
               loader: &mut impl FnMut(&str, bool) -> Result<Vec<Posting>>) -> Result<Frequencies> {
    ensure!(atom.field.is_none_or(|f| f < 3), "invalid search field");
    let mut starts = Vec::new();
    let mut buffered=Vec::new();
    let mut bytes=0usize;
    let budget=crate::memory::scoring_bytes().min(2<<20);
    let mut streaming=false;
    let mut i = 0;
    while i < atom.terms.len() {
        let prefix = atom.prefix && i + 1 == atom.terms.len();
        let mut end = i + 1;
        while end < atom.terms.len() && !(atom.prefix && end + 1 == atom.terms.len())
            && atom.terms[i] == atom.terms[end] { end += 1; }
        let mut rows = loader(&atom.terms[i], prefix)?;
        ensure!(rows.last().is_none_or(|p| (p.doc as usize) < lengths.len()),
                "posting outside document directory");
        if rows.is_empty() { return Ok(Vec::new()); }
        if end > i + 1 {
            for p in &mut rows { run_starts(&mut p.positions, end - i); }
        }
        if i==0 && end==atom.terms.len() {
            starts=rows;
            break;
        }
        if streaming {
            intersect(&mut starts, &rows, u32::try_from(i)?);
        } else {
            bytes+=rows.capacity()*std::mem::size_of::<Posting>()+
                rows.iter().map(|p|4*p.positions.capacity()).sum::<usize>();
            buffered.push((u32::try_from(i)?,rows));
            if bytes<budget && end<atom.terms.len() { i=end; continue; }
            buffered.sort_unstable_by_key(|(offset,rows)|(rows.len(),*offset));
            let mut entries=buffered.drain(..);
            let (offset,rows)=entries.next().unwrap();
            starts=rows;
            anchor(&mut starts,offset,lengths,atom.field);
            for (offset,rows) in entries {
                if starts.is_empty() {break;}
                intersect(&mut starts,&rows,offset);
            }
            streaming=true;
        }
        if starts.is_empty() { break; }
        i = end;
    }
    let mut result = Vec::with_capacity(starts.len());
    for row in starts {
        if lengths[row.doc as usize] == 0 { continue; }
        let mut weight = 0u64;
        for p in row.positions {
            let f = p >> FIELD;
            if atom.field.is_none_or(|wanted| f == wanted) {
                weight += u64::from(*WEIGHTS.get(f as usize).context("invalid posting field")?);
            }
        }
        if weight != 0 { result.push((row.doc, weight.try_into()?)); }
    }
    Ok(result)
}

// Each branch returns its matching document set and the positive atoms
// that may score on those documents. Restrict credits before OR unions:
// a partial match for (a AND b) must not boost a document matching just c.
struct Selection {
    docs: Vec<u64>,
    credit: Vec<(usize, Vec<u64>)>,
}

fn select(expr: &Expr, terms: &[Rc<Frequencies>], words: usize, score: bool) -> Result<Selection> {
    let mut out = match expr {
        Expr::Atom(i) => {
            let mut docs = vec![0; words];
            for &(doc, _) in terms.get(*i).context("unknown query atom")?.iter() {
                docs[doc as usize / 64] |= 1u64 << (doc % 64);
            }
            let credit = if score { vec![(*i, docs.clone())] } else { vec![] };
            return Ok(Selection { docs, credit });
        }
        Expr::Not(left, right) => {
            let mut a = select(left, terms, words, score)?;
            let b = select(right, terms, words, false)?;
            for (dst, mask) in a.docs.iter_mut().zip(b.docs) { *dst &= !mask; }
            a
        }
        Expr::And(parts) | Expr::Or(parts) => {
            let (first, rest) = parts.split_first().context("empty Boolean group")?;
            let mut a = select(first, terms, words, score)?;
            let union = matches!(expr, Expr::Or(_));
            for child in rest {
                let b = select(child, terms, words, score)?;
                for (dst, mask) in a.docs.iter_mut().zip(b.docs) {
                    if union { *dst |= mask; } else { *dst &= mask; }
                }
                a.credit.extend(b.credit);
            }
            if union { return Ok(a); }
            a
        }
    };
    for (_, allowed) in &mut out.credit {
        for (dst, &mask) in allowed.iter_mut().zip(&out.docs) { *dst &= mask; }
    }
    Ok(out)
}

#[cfg(test)]
fn evaluate(atoms: &[Atom], expr: &Expr, lengths: &[u32],
            loader: impl FnMut(&str, bool) -> Result<Vec<Posting>>) -> Result<Evaluation> {
    evaluate_with(atoms, expr, lengths, loader, |_| Ok(None))
}

pub(crate) fn evaluate_with(atoms: &[Atom], expr: &Expr, lengths: &[u32],
                       mut loader: impl FnMut(&str, bool) -> Result<Vec<Posting>>,
                       mut fast: impl FnMut(&Atom) -> Result<Option<Frequencies>>) -> Result<Evaluation> {
    let mut load = |atom: &Atom| -> Result<Frequencies> {
        if let Some(rows) = fast(atom)? { return Ok(rows); }
        frequencies(atom, lengths, &mut loader)
    };
    ensure!(atoms.len() <= 64, "too many search atoms");
    if atoms.len() == 1 && matches!(expr, Expr::Atom(0)) {
        let rows = load(&atoms[0])?;
        let df = vec![rows.len() as u32];
        let hits = rows.into_iter().map(|(doc, tf)| Match {
            doc, frequencies: vec![(0, tf)],
        }).collect();
        return Ok(Evaluation { df, hits });
    }

    let mut terms: Vec<Rc<Frequencies>> = Vec::with_capacity(atoms.len());
    for (i, atom) in atoms.iter().enumerate() {
        let rows = if let Some(j) = atoms[..i].iter().position(|a| a == atom) {
            terms[j].clone()
        } else {
            Rc::new(load(atom)?)
        };
        terms.push(rows);
    }
    let df = terms.iter().map(|r| r.len() as u32).collect();
    let mut result = select(expr, &terms, lengths.len().div_ceil(64), true)?;
    // Prefix population counts map an ordinal to the compact result slot
    // without a full array of document offsets or a per-hit hash table.
    let mut ranks = Vec::with_capacity(result.docs.len());
    let count: usize = result.docs.iter().map(|w| w.count_ones() as usize).sum();
    if count == 0 { return Ok(Evaluation { df, hits: vec![] }); }
    let capacity = result.credit.len().min(4);
    let mut hits = Vec::with_capacity(count);
    for (i, &word) in result.docs.iter().enumerate() {
        ranks.push(hits.len());
        let mut bits = word;
        while bits != 0 {
            let doc = (i as u32) * 64 + bits.trailing_zeros();
            hits.push(Match { doc, frequencies: Vec::with_capacity(capacity) });
            bits &= bits - 1;
        }
    }
    result.credit.sort_unstable_by_key(|(i, _)| *i);
    for (i, allowed) in result.credit {
        for &(doc, tf) in terms[i].iter() {
            let word = doc as usize / 64;
            let bit = 1u64 << (doc % 64);
            if allowed[word] & bit == 0 { continue; }
            let rank = ranks[word] + (result.docs[word] & (bit - 1)).count_ones() as usize;
            let list = &mut hits[rank].frequencies;
            if list.last().is_none_or(|&(j, _)| j != i) { list.push((i, tf)); }
        }
    }
    Ok(Evaluation { df, hits })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(text: &str, field: Option<u32>, prefix: bool) -> Atom {
        Atom { terms: text.split_whitespace().map(String::from).collect(), field, prefix }
    }

    fn row(doc: u32, positions: &[u32]) -> Posting {
        Posting { doc, positions: positions.to_vec() }
    }

    fn hit(doc: u32, frequencies: &[(usize, u32)]) -> Match {
        Match { doc, frequencies: frequencies.to_vec() }
    }

    #[test]
    fn field_weights_prefix_and_ordinal_boundaries() -> Result<()> {
        let title = 1u32 << FIELD;
        let url = 2u32 << FIELD;
        let atoms = [atom("الطاقة شم", None, true), atom("الطاقة شم", Some(1), true)];
        let expr = Expr::Or(vec![Expr::Atom(1), Expr::Atom(0)]);
        let out = evaluate(&atoms, &expr, &[5, 0, 4], |s, prefix| {
            Ok(match (s, prefix) {
                ("الطاقة", false) => vec![
                    row(0, &[2, 8, title, title + 2, url + 3]), row(1, &[1]),
                    row(2, &[title - 1, url - 1]),
                ],
                ("شم", true) => vec![
                    row(0, &[3, 12, title + 1, title + 3, url + 4]), row(1, &[2]),
                    row(2, &[title, url]),
                ],
                _ => panic!("unexpected loader arguments"),
            })
        })?;
        assert_eq!(out.df, [1, 1]);
        assert_eq!(out.hits, [hit(0, &[(0, 57), (1, 50)])]);
        Ok(())
    }

    #[test]
    fn repeated_terms_use_one_load_and_count_overlapping_phrases() -> Result<()> {
        let a = atom("雨 雨 雨", None, false);
        let mut loads = 0;
        let out = evaluate(&[a.clone(), a], &Expr::And(vec![Expr::Atom(0), Expr::Atom(1)]),
                           &[100, 7, 0], |name, prefix| {
            loads += 1;
            assert_eq!((name, prefix), ("雨", false));
            Ok(vec![row(0, &[0, 1, 2, 3, 5, 6, 7]), row(1, &[0, 1, 3]), row(2, &[0, 1, 2])])
        })?;
        assert_eq!(loads, 1);
        assert_eq!(out.df, [1, 1]);
        assert_eq!(out.hits, [hit(0, &[(0, 15), (1, 15)])]);

        let mixed = [atom("a b b b", None, true)];
        let out = evaluate(&mixed, &Expr::Atom(0), &[30], |word, prefix| {
            Ok(vec![match (word, prefix) {
                ("a", false) => row(0, &[4, 10]),
                ("b", false) => row(0, &[5, 6, 11]),
                ("b", true) => row(0, &[5, 6, 7, 11, 13]),
                _ => panic!("unexpected loader arguments"),
            }])
        })?;
        assert_eq!(out.hits, [hit(0, &[(0, 5)])]);
        Ok(())
    }

    #[test]
    fn union_scores_only_successful_branches_and_never_exclusions() -> Result<()> {
        use Expr::{And, Atom as A, Not, Or};
        let terms = ["a", "b", "c", "d", "e"].map(|word| atom(word, None, false));
        let expr = Or(vec![
            Not(Box::new(And(vec![A(0), A(1)])), Box::new(Or(vec![A(3), A(4)]))),
            A(2),
        ]);
        let mut lengths = vec![5; 65_536];
        lengths[128] = 0;
        let out = evaluate(&terms, &expr, &lengths, |s, _| {
            let ids: &[u32] = match s {
                "a" => &[0, 63, 64, 65, 127, 128, 65535],
                "b" => &[0, 64, 65, 127, 128, 65535],
                "c" => &[63, 64, 65, 128],
                "d" => &[65],
                "e" => &[127],
                _ => unreachable!(),
            };
            Ok(ids.iter().map(|&id| row(id, &[1])).collect())
        })?;
        assert_eq!(out.df, [6, 5, 3, 1, 1]);
        assert_eq!(out.hits, [
            hit(0, &[(0, 5), (1, 5)]), hit(63, &[(2, 5)]),
            hit(64, &[(0, 5), (1, 5), (2, 5)]), hit(65, &[(2, 5)]),
            hit(65535, &[(0, 5), (1, 5)]),
        ]);
        Ok(())
    }

    #[test]
    fn middle_anchor_never_crosses_field_boundaries() -> Result<()> {
        let title=1u32<<FIELD;
        let phrase=atom("common middle end",None,false);
        let result=evaluate(&[phrase],&Expr::Atom(0),&[20,20,20],|word,_| {
            if word=="middle" {return Ok(vec![row(1,&[0,3,title,title+4])]);}
            let locations=if word=="common" {[2,title-1,title+3]} else {[4,title+1,title+5]};
            Ok((0..3).map(|i|row(i,&locations)).collect())
        })?;
        assert_eq!(result.hits,[hit(1,&[(0,30)])]);
        Ok(())
    }

    #[test]
    fn sparse_merge_jumps_over_dense_lists() -> Result<()> {
        let out = evaluate(&[atom("sparse dense", None, false)], &Expr::Atom(0),
                           &[128; 260], |s, _| {
            if s == "sparse" { return Ok(vec![row(190, &[80, 90]), row(257, &[15])]); }
            Ok((0..256).map(|doc| Posting { doc, positions: (0..90).collect() }).collect())
        })?;
        assert_eq!(out.df, [1]);
        assert_eq!(out.hits, [hit(190, &[(0, 5)])]);
        Ok(())
    }
}
