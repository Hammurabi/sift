//! Balanced's live view. In a sealed range the publication is primary data.
//! Only complete source records can be replayed. Titles and URLs survive
//! sealing intact. All reads below share the caller's SQLite snapshot.
use super::{Atom, Evidence, Expr};
use crate::{atlas_file::{Columns, Directory}, atlas_source, live::{Manifest, Part, ROOT, WIDTH}, matcher};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

type Rows = Vec<(u32, u32)>;

fn open_part(root: &Path, p: &Part, keys: &[String], prefixes: &[String])
    -> Result<(Vec<u32>, Columns)>
{
    let dir = Directory::open(&root.join(&p.file))?;
    ensure!(dir.lens().len() == p.ids.len(), "unified length map mismatch");
    let tokens = dir.lens().iter().enumerate().filter(|(i,_)| !p.dead(*i))
        .map(|(_,n)| u64::from(*n)).sum::<u64>();
    ensure!(tokens == p.tokens, "unified token count mismatch");
    let mut cols = if keys.is_empty() { Columns::new() } else { dir.select(keys)? };
    if !prefixes.is_empty() { cols.extend(dir.prefixes(prefixes)?); }
    Ok((dir.lens().to_vec(), cols))
}

// Each ordinal is visited once. A source-only batch has no physical run.
// Replaying a damaged or retired run is bounded by the range width, even
// if neighboring ranges are still being compacted by another process.
fn scan(db: &Connection, keys: &[String], prefixes: &[String],
        mut visit: impl FnMut(&[i64], Option<(Vec<u32>, Columns)>, bool) -> Result<()>) -> Result<()> {
    let _snapshot = if db.is_autocommit() { Some(db.unchecked_transaction()?) } else { None };
    let root = db.path().and_then(|p| Path::new(p).parent()).map(|d| d.join(ROOT))
        .filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()));
    let mut q = db.prepare_cached(if crate::seal19::enabled(db)? {
        // Include orphaned seals so a lost version row cannot hide a range.
        "SELECT v.bucket,p.manifest,v.token IS p.token,s.bucket IS NOT NULL
         FROM atlas_versions v LEFT JOIN atlas_publications p USING(bucket)
         LEFT JOIN atlas_sealed s USING(bucket)
         UNION ALL SELECT s.bucket,NULL,0,1 FROM atlas_sealed s
         LEFT JOIN atlas_versions v USING(bucket) WHERE v.bucket IS NULL ORDER BY 1"
    } else {
        "SELECT v.bucket,p.manifest,v.token IS p.token,0 FROM atlas_versions v
         LEFT JOIN atlas_publications p USING(bucket) ORDER BY v.bucket"
    })?;
    let mut live = db.prepare_cached("SELECT id,body FROM docs WHERE id BETWEEN ? AND ? ORDER BY id")?;
    let mut changed = db.prepare_cached("SELECT id FROM atlas_touches WHERE id BETWEEN ? AND ?")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let bucket: i64 = row.get(0)?;
        let lo = bucket.checked_mul(WIDTH).and_then(|v| v.checked_add(1))
            .context("invalid Atlas range")?;
        let hi = lo.saturating_add(WIDTH-1);
        let current: bool = row.get(2)?;
        let sealed: bool = row.get(3)?;
        let read = || -> Result<_> {
            let dir = root.as_deref().context("missing Atlas directory")?;
            let m: Manifest = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
            m.validate(bucket)?;
            m.measure(dir)?;
            Ok((dir,m))
        };
        let manifest = if sealed {
            Some(read().with_context(|| format!("missing or damaged sealed Atlas range {bucket}"))?)
        } else { read().ok() };
        let mut covered = [false; WIDTH as usize];
        if let Some((dir, m)) = manifest {
            let touched = if current { BTreeSet::new() } else {
                changed.query_map([lo,hi], |r|r.get::<_,i64>(0))?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()?
            };
            for p in &m.parts {
                let valid = |i: usize, id: i64| !p.dead(i) && !touched.contains(&id);
                if !current {
                    for (i,&id) in p.ids.iter().enumerate() {
                        if valid(i,id) { covered[(id-lo) as usize] = true; }
                    }
                }
                match open_part(dir,p,keys,prefixes) {
                    Ok((mut lengths, cols)) => {
                        for (i,&id) in p.ids.iter().enumerate() {
                            if !valid(i,id) { lengths[i] = 0; }
                        }
                        visit(&p.ids, Some((lengths,cols)), sealed)?;
                    }
                    Err(e) if sealed => return Err(e.context(format!("unreadable sealed Atlas run {}",p.file))),
                    Err(_) => {
                        // A reader can lose a generation to retirement after
                        // opening its manifest. Recover only the live IDs.
                        let ids: Vec<_> = p.ids.iter().enumerate()
                            .filter_map(|(i,&id)| valid(i,id).then_some(id)).collect();
                        if !ids.is_empty() { visit(&ids,None,false)?; }
                    }
                }
            }
            if current { continue; }
        }
        let mut ids = Vec::new();
        let mut pending = live.query([lo,hi])?;
        while let Some(r) = pending.next()? {
            let id: i64 = r.get(0)?;
            if !covered[(id-lo) as usize] {
                ensure!(r.get_ref(1)?.as_blob()? != [crate::leaf19::TAG],
                        "sealed document {id} has no live Atlas posting range");
                ids.push(id);
            }
        }
        if !ids.is_empty() { visit(&ids,None,false)?; }
    }
    Ok(())
}

fn keys(atoms: &[Atom]) -> Result<(Vec<String>,Vec<String>)> {
    let mut exact = BTreeSet::new();
    let mut prefixes = BTreeSet::new();
    for a in atoms {
        ensure!(!a.terms.is_empty(), "empty search atom");
        if !a.prefix {
            if let Some(k) = crate::compile15::key(&a.terms,a.field) {
                exact.insert(k);
                if a.terms.len()==1 { continue; }
            }
        }
        for (i,word) in a.terms.iter().enumerate() {
            if a.prefix && i+1==a.terms.len() { prefixes.insert(word.clone()); }
            else { exact.insert(word.clone()); }
        }
    }
    Ok((exact.into_iter().collect(), prefixes.into_iter().collect()))
}

// Direct lookup for words and complete materialized phrases. An absent
// phrase needs verification only on the intersection of its component
// words. Prefix expansion can sum exact disjoint token occurrences.
fn columns(db: &Connection, atoms: &[Atom], ids: &[i64], lengths: &mut [u32],
           published: Option<&Columns>, sealed: bool) -> Result<Vec<Rows>> {
    let mut lists = vec![Rows::new();atoms.len()];
    let mut inspect = vec![0u64;ids.len()];
    if let Some(cols) = published {
        for (i,a) in atoms.iter().enumerate() {
            // A merged delta may have introduced a new field column that
            // covers only its own rows. Even the ordinary word may have
            // been pruned. Score the complete fields for all live ordinals.
            if sealed && matches!(a.field,Some(1 | 2)) {
                for (bits,&len) in inspect.iter_mut().zip(lengths.iter()) {
                    if len!=0 { *bits |= 1u64<<i; }
                }
                continue;
            }
            if !a.prefix {
                if let Some(name) = crate::compile15::key(&a.terms,a.field) {
                    if let Some(list) = cols.get(&name) {
                        lists[i].extend(list.iter().copied().filter(|&(d,_)| lengths[d as usize]!=0));
                        continue;
                    }
                    if a.terms.len()==1 { continue; }
                }
            }
            let mut candidates = lengths.iter().map(|&n|n>0).collect::<Vec<_>>();
            for (j,word) in a.terms.iter().enumerate() {
                let mut weights = vec![0u32;ids.len()];
                if a.prefix && j+1==a.terms.len() {
                    for (key,list) in cols.range(word.clone()..) {
                        if !key.starts_with(word.as_str()) { break; }
                        for &(d,w) in list {
                            let slot = &mut weights[d as usize];
                            *slot = slot.checked_add(w).context("invalid prefix frequency")?;
                        }
                    }
                    if a.terms.len()==1 && a.field.is_none() {
                        for (d,w) in weights.iter().copied().enumerate() {
                            if w!=0 && candidates[d] { lists[i].push((d as u32,w)); }
                        }
                        candidates.fill(false);
                        break;
                    }
                } else if let Some(list) = cols.get(word) {
                    for &(d,w) in list { weights[d as usize]=w; }
                }
                for (has,w) in candidates.iter_mut().zip(weights) { *has &= w!=0; }
                if !candidates.iter().any(|&v|v) { break; }
            }
            for (d,has) in candidates.into_iter().enumerate() {
                if has { inspect[d] |= 1u64<<i; }
            }
        }
    } else {
        inspect.fill(u64::MAX);
    }
    for (d,&bits) in inspect.iter().enumerate() {
        if bits==0 { continue; }
        let (len,weights) = atlas_source::frequencies(db,ids[d],atoms)?;
        ensure!(len>0 && weights.len()==atoms.len(), "invalid compressed term vector");
        if published.is_none() { lengths[d]=len; }
        for (i,tf) in weights.into_iter().enumerate() {
            if tf!=0 && bits & (1u64<<i)!=0 { lists[i].push((d as u32,tf)); }
        }
    }
    Ok(lists)
}

pub(super) fn visit_matches(db:&Connection, atoms:&[Atom], expr:&Expr,
        mut visit:impl FnMut(Evidence)->Result<()>) -> Result<(u64,u64,Vec<u64>)> {
    ensure!(atoms.len()<=64, "too many search atoms");
    let (keys,prefixes) = keys(atoms)?;
    let (mut docs,mut tokens) = (0u64,0u64);
    let mut df = vec![0u64;atoms.len()];
    scan(db,&keys,&prefixes,|ids,run,sealed| {
        let (mut lengths,cols) = match run {
            Some((lens,cols)) => (lens,Some(cols)),
            None => (vec![0;ids.len()],None),
        };
        let mut lists = columns(db,atoms,ids,&mut lengths,cols.as_ref(),sealed)?;
        let found = matcher::evaluate_with(atoms,expr,&lengths,
            |_,_| anyhow::bail!("unexpected unified position lookup"),
            |a| {
                let i = atoms.iter().position(|v|v==a).context("missing query atom")?;
                Ok(Some(std::mem::take(&mut lists[i])))
            })?;
        for len in &lengths {
            docs += u64::from(*len!=0);
            tokens += u64::from(*len);
        }
        for (acc,n) in df.iter_mut().zip(found.df) { *acc+=u64::from(n); }
        for hit in found.hits {
            let d=hit.doc as usize;
            visit(Evidence{id:ids[d],len:lengths[d],freq:hit.frequencies})?;
        }
        Ok(())
    })?;
    Ok((docs,tokens,df))
}

pub(super) fn vocabulary(db:&Connection,prefix:&str,cap:usize)->Result<Vec<(String,u64)>> {
    let mut terms=BTreeMap::<String,u64>::new();
    let mut add=|word:String,n:u64| {
        if n>0 {
            *terms.entry(word).or_default()+=n;
            if terms.len()>cap {terms.pop_last();}
        }
    };
    scan(db,&[],&[prefix.to_owned()],|ids,run,_| {
        if let Some((lens,cols))=run {
            for (word,rows) in cols {
                add(word,rows.into_iter().filter(|&(d,_)|lens[d as usize]!=0).count() as u64);
            }
        } else {
            for &id in ids {
                let d=atlas_source::load(db,id)?;
                let mut seen=BTreeSet::new();
                for text in [&d.text,&d.title,&d.url] {
                    for word in crate::tokenize::stream_words(text)? {
                        if word.starts_with(prefix) {seen.insert(word);}
                    }
                }
                for word in seen {add(word,1);}
            }
        }
        Ok(())
    })?;
    Ok(terms.into_iter().collect())
}

pub(super) fn lengths(db:&Connection,max:usize)->Result<Vec<u32>> {
    let mut out=vec![0;max+1];
    scan(db,&[],&[],|ids,run,_| {
        for (i,&id) in ids.iter().enumerate() {
            let n=if let Some((lens,_))=&run {lens[i]}
                else { atlas_source::frequencies(db,id,&[])?.0 };
            if n>0 {
                let slot=out.get_mut(usize::try_from(id)?).context("missing original ID")?;
                ensure!(*slot==0,"duplicate original ID");
                *slot=n;
            }
        }
        Ok(())
    })?;
    Ok(out)
}

// One deterministic publication lets the test exercise the real index and
// source-only recovery without launching the background worker binary.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{atlas_feed, atlas_file, atlas_terms, packed, store::{Store,Document}};

    type Hit = (i64,u32,Vec<(usize,u32)>);
    fn matches(db:&Connection) -> Result<Vec<Hit>> {
        let atoms = [
            Atom {terms:vec!["wind".into()],field:None,prefix:true},
            Atom {terms:vec!["sol".into()],field:Some(1),prefix:true},
            Atom {terms:vec!["windmill".into(),"unique0".into()],field:None,prefix:false},
            Atom {terms:vec!["wind".into(),"wind".into()],field:None,prefix:false},
            Atom {terms:vec!["windmill".into(),"uniq".into()],field:None,prefix:true},
        ];
        let expr=Expr::Or((0..atoms.len()).map(Expr::Atom).collect());
        let mut out=Vec::new();
        visit_matches(db,&atoms,&expr,|v| {out.push((v.id,v.len,v.freq));Ok(())})?;
        out.sort();
        Ok(out)
    }

    #[test]
    fn sealed_fields_survive_pruning_but_publication_loss_fails_closed() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut s=Store::open(dir.path(),None)?;
        atlas_feed::init(&s.db,true)?;
        s.db.execute_batch(atlas_feed::PROJECTION)?;
        let docs=(0..2).map(|i|Document {
            url:format!("https://example.test/entry{i}"),title:"Solar notes".into(),
            text:format!("{} unique{i}","wind ".repeat(80)),
            lang:"en".into(),tier:"full".into(),timestamp:100,quality:0.8,..Document::default()
        }).collect::<Vec<_>>();
        s.put_direct_batch(docs.clone())?;
        let (lens,_)=atlas_terms::build(&docs)?;
        // Simulate a delta supplying one field posting for the second
        // page. Other field columns and their ordinary words are absent.
        let cols=Columns::from([(":1solar".to_owned(),vec![(1,25)])]);
        let file=format!("gen-{}/0000/atlas.sft","b".repeat(32));
        let path=dir.path().join(ROOT).join(&file);
        std::fs::create_dir_all(path.parent().unwrap())?;
        atlas_file::write_compact(&path,&lens,&cols)?;
        let info=path.metadata()?;
        let mut m=Manifest {
            token:"b".repeat(32),watermark:2,layers:1,
            parts:vec![Part {file,ids:vec![1,2],bytes:info.len(),
                tokens:lens.iter().map(|&v|u64::from(v)).sum(),
                modified_ns:info.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_nanos().try_into()?,
                ..Part::default()}],..Manifest::default()
        };
        m.recount();
        crate::leaf19::stage(dir.path(),&[1,2],&docs,&[vec![],vec![]])?;
        crate::seal19::install(&s.db,0,dir.path(),&m)?;
        s.db.execute("INSERT INTO atlas_publications(bucket,token,manifest)
            SELECT bucket,token,? FROM atlas_versions WHERE bucket=0",[serde_json::to_string(&m)?])?;
        let atoms=[
            Atom{terms:vec!["solar".into()],field:Some(1),prefix:false},
            Atom{terms:vec!["entry0".into()],field:Some(2),prefix:false},
            Atom{terms:vec!["solar".into(),"not".into()],field:Some(1),prefix:true},
        ];
        let mut hits=Vec::new();
        let expr=Expr::Or((0..atoms.len()).map(Expr::Atom).collect());
        visit_matches(&s.db,&atoms,&expr,|v| {hits.push((v.id,v.len,v.freq));Ok(())})?;
        assert_eq!(hits,vec![(1,lens[0],vec![(0,25),(1,2),(2,25)]),
                             (2,lens[1],vec![(0,25),(2,25)])]);
        s.db.execute("UPDATE atlas_versions SET token=randomblob(16)",[])?;
        s.db.execute("INSERT INTO atlas_touches VALUES(1)",[])?;
        assert!(lengths(&s.db,2).is_err());
        s.db.execute("DELETE FROM atlas_touches",[])?;
        assert_eq!(lengths(&s.db,2)?,vec![0,lens[0],lens[1]]);
        std::fs::remove_file(path)?;
        assert!(lengths(&s.db,2).is_err());
        s.db.execute("DELETE FROM atlas_publications",[])?;
        assert!(lengths(&s.db,2).is_err());
        Ok(())
    }

    #[test]
    fn exact_before_and_after_publication_replacement_withdrawal_and_loss() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut s=Store::open(dir.path(),None)?;
        atlas_feed::init(&s.db,true)?;
        let docs=(0..20).map(|i|Document {
            url:format!("https://example.test/entry{i}"), title:"Solar notes".into(),
            text:format!("wind wind wind windmill unique{i} café الطاقة"),
            lang:"en".into(),tier:"full".into(),timestamp:100,quality:0.8,..Document::default()
        }).collect::<Vec<_>>();
        s.put_direct_batch(docs.clone())?;
        assert!(atlas_feed::unified(&s.db)?);
        packed::check(&s.db)?;
        let before=matches(&s.db)?;
        assert_eq!(before.len(),20);
        assert_eq!(before[0].2,vec![(0,20),(1,25),(2,5),(3,10),(4,5)]);
        let vocabulary=vec![("wind".to_owned(),20),("windmill".to_owned(),20)];
        assert_eq!(packed::vocabulary(&s.db,"wind",16)?,vocabulary);
        let (lens,cols)=atlas_terms::build(&docs)?;
        let file=format!("gen-{}/0000/atlas.sft","a".repeat(32));
        let root=dir.path().join(ROOT);
        let path=root.join(&file);
        std::fs::create_dir_all(path.parent().unwrap())?;
        atlas_file::write(&path,&lens,&cols)?;
        let info=path.metadata()?;
        let mut m=Manifest {
            token:"a".repeat(32),watermark:20,layers:1,
            parts:vec![Part {file,ids:(1..=20).collect(),bytes:info.len(),
                tokens:lens.iter().map(|&v|u64::from(v)).sum(),
                modified_ns:info.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_nanos().try_into()?,
                ..Part::default()}],..Manifest::default()
        };
        m.recount();
        m.validate(0)?;
        m.measure(&root)?;
        s.db.execute("INSERT INTO atlas_publications(bucket,token,manifest)
            SELECT bucket,token,? FROM atlas_versions WHERE bucket=0",[serde_json::to_string(&m)?])?;
        assert_eq!(matches(&s.db)?,before);
        assert_eq!(packed::vocabulary(&s.db,"wind",16)?,vocabulary);
        assert!(s.remove(&docs[3].url)?);
        let mut d=docs[0].clone();
        d.text="other content".into();
        d.title="New title".into();
        d.timestamp+=1;
        s.put(d)?;
        let expected=before.into_iter().filter(|v|v.0!=1&&v.0!=4).collect::<Vec<_>>();
        assert_eq!(matches(&s.db)?,expected);
        std::fs::remove_file(path)?;
        assert_eq!(matches(&s.db)?,expected);
        Ok(())
    }
}
