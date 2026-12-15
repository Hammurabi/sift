//! Optional distillation of high-impact postings from a complete, matching
//! sealed corpus. Selection uses document frequencies, never benchmark queries.
//! Dirty snapshots bypass the supplement. Delete triggers also erase the data.
use crate::{matcher::{Atom,Expr},packed,store::{self,Store},tensor_score};
use anyhow::{ensure,Result};
use rusqlite::{params,Connection,OptionalExtension,TransactionBehavior};
use serde_json::{json,Value};
use std::collections::{BTreeMap,BTreeSet};
use std::path::Path;

fn fingerprint(db:&Connection)->Result<([u8;32],usize,usize)> {
    ensure!(db.query_row("SELECT pending=0 AND stale=0 FROM packed_state WHERE id=1",[],
        |r|r.get::<_,bool>(0))? && packed::active(db)?,"pack both stores first");
    let sql=store::urls::expand(db,"SELECT d.id,d.url,d.digest,d.body,d.title FROM docs d ORDER BY d.id")?;
    let mut stmt=db.prepare(&sql)?;
    let mut rows=stmt.query([])?;
    let mut digest=blake3::Hasher::new();
    let mut display=crate::columns::Reader::default();
    let (mut n,mut max)=(0,0);
    while let Some(row)=rows.next()? {
        let id:u32=row.get(0)?;
        ensure!(id>0,"invalid document ordinal");
        let url=row.get_ref(1)?.as_str()?;
        let body=row.get_ref(2)?.as_blob()?;
        ensure!(body.len()==32,"missing body fingerprint");
        digest.update(&id.to_le_bytes());
        digest.update(&(url.len() as u64).to_le_bytes());
        digest.update(url.as_bytes());
        digest.update(body);
        let (title,_)=display.decode(db,i64::from(id),row.get_ref(3)?.as_blob()?,
                                      row.get_ref(4)?.as_str()?,url)?;
        digest.update(&(title.len() as u64).to_le_bytes());
        digest.update(title.as_bytes());
        n+=1;
        max=id as usize;
    }
    ensure!(n>0,"empty source");
    Ok((*digest.finalize().as_bytes(),n,max))
}

pub fn build(target:&mut Store,source:&Path,terms:usize,keep:usize,reference_scores:bool,membership_bytes:usize,
             joint_bytes:usize,evidence_bytes:usize,phrase_bytes:usize)->Result<Value> {
    ensure!(phrase_bytes<=64<<20 && joint_bytes<=64<<20 && evidence_bytes<=64<<20 &&
            (reference_scores || (joint_bytes==0 && evidence_bytes==0 && phrase_bytes==0)),
            "joint, phrase and evidence budgets require reference scores and at most 64 MiB each");
    ensure!((1..=16_384).contains(&terms) && (1..=256).contains(&keep),
            "terms must be 1..16384 and keep must be 1..256");
    ensure!(membership_bytes<=64<<20 && (membership_bytes==0 || reference_scores),
            "membership requires reference scores and at most 64 MiB");
    ensure!(target.dir!=source.canonicalize()?,"provide a separate reference store");
    ensure!(!target.pressured()?,"insufficient free space");
    let teacher=Store::reader(source)?;
    let reader=teacher.db.unchecked_transaction()?;
    ensure!(!reader.prepare("SELECT 1 FROM docs WHERE discovery<>0 LIMIT 1")?.exists([])?,
            "reference needs complete positional postings");
    let anchor=fingerprint(&reader)?;
    let budget=target.budget;
    let tx=target.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(fingerprint(&tx)?==anchor,"source and destination ID, URL, title or body digest differs");
    let (_,n,universe)=anchor;
    // Refuse to silently bias high-frequency selection by an incomplete
    // lexicographic scan. This offline compiler has a bounded vocabulary.
    let mut words=packed::vocabulary(&reader,"",2_000_001)?;
    ensure!(words.len()<=2_000_000,"partition this corpus before compiling champions");
    words.retain(|(word,df)|*df>1 && word.len()<=128 && word.chars().all(char::is_alphanumeric));
    words.sort_unstable_by(|a,b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    words.truncate(terms);
    ensure!(!words.is_empty(),"no shared terms");
    reset(&tx)?;
    let mut entries=0;
    let mut payload=0;
    let (mut verified_terms,mut spent)=(0,0usize);
    let gen:i64=tx.query_row("SELECT visible FROM sift_mutation WHERE id=1",[],|row|row.get(0))?;
    {
        let mut insert=tx.prepare("INSERT INTO packed_champions VALUES(?1,?2,?3,?4)")?;
        let model=if reference_scores {
            let model=crate::reference::Corpus::build(&reader,universe)?;
            ensure!(model.total as usize==n,"reference length count mismatch");
            let blob=model.encode()?;
            payload+=blob.len();
            insert.execute(params!["",universe as i64,gen,blob])?;
            Some(model)
        } else {None};
        // A WITHOUT ROWID leaf can spill a single long bitmap onto its own
        // overflow page. Append masks to shared extents, with independent
        // verification and term binding, so a partially full page is shared.
        let mut masks=Vec::new();
        let mut block=0u32;
        for (term,df) in &words {
            let atom=Atom{terms:vec![term.clone()],field:None,prefix:false};
            let probe=membership_bytes>spent+32;
            let hits=packed::search(&reader,&[atom],&Expr::Atom(0),"",&[],if probe {*df as usize} else {keep})?;
            let list=hits.iter().take(keep).map(|&(id,v)|((id-1) as u32,v)).collect::<Vec<_>>();
            let mut blob=match &model {
                Some(m)=>m.encode_term(*df,&list)?,
                None=>tensor_score::encode(universe,&list,keep)?,
            };
            if probe {
                ensure!(hits.len() as u64==*df,"incomplete membership column");
                let extra=crate::reference::membership(universe,&hits)?;
                let charged=32+extra.len();
                if spent+charged<=membership_bytes {
                    if !masks.is_empty() && masks.len()+extra.len()>65536 {
                        insert.execute(params![format!("@{block}"),universe as i64,gen,&masks])?;
                        masks.clear();
                        block+=1;
                    }
                    let mut link=b"RCP1".to_vec();
                    for x in [block,masks.len() as u32,extra.len() as u32] {
                        link.extend_from_slice(&x.to_le_bytes());
                    }
                    let mut h=blake3::Hasher::new();
                    h.update(&link).update(term.as_bytes()).update(&extra);
                    link.extend_from_slice(&h.finalize().as_bytes()[..16]);
                    link.extend(blob);
                    blob=link;
                    masks.extend_from_slice(&extra);
                    spent+=charged;
                    payload+=extra.len();
                    verified_terms+=1;
                }
            }
            entries+=list.len();
            payload+=blob.len();
            insert.execute(params![term,universe as i64,gen,blob])?;
        }
        if !masks.is_empty() {
            insert.execute(params![format!("@{block}"),universe as i64,gen,masks])?;
        }
    }
    let joint=if joint_bytes>0 {
        crate::joint::build(&reader,&tx,&words,gen,universe,joint_bytes)?
    } else {Value::Null};
    let proofs=if evidence_bytes>0 {
        crate::proofs::build(&reader,&tx,&words,gen,universe,evidence_bytes)?
    } else {Value::Null};
    let phrases=if phrase_bytes>0 {
        crate::joint::phrases(&reader,&tx,&words,gen,universe,phrase_bytes)?
    } else {Value::Null};
    for report in [&joint,&proofs,&phrases] {
        payload+=report["payload_bytes"].as_u64().unwrap_or(0) as usize;
    }
    let used=store::used(&tx)?;
    ensure!(used<=budget*9/10,"champions exceed the storage reserve");
    tx.commit()?;
    Ok(json!({"documents":n,"terms":words.len(),"postings":entries,"payload_bytes":payload,
        "joint":joint,"proofs":proofs,"phrases":phrases,"membership_terms":verified_terms,"membership_bytes":spent,"database_used_bytes":used,"reference_scores":reference_scores,"keep":keep,"activate":"SIFT_CHAMPIONS=1"}))
}

type Hits=Vec<(i64,f64)>;

/// Restrict the supplement to positive unqualified single terms and flat
/// disjunctions. No substitutions in a structured, filtered or strict evidence query.
pub(crate) fn lookup(db:&Connection,atoms:&[Atom],expr:&Expr)->Result<Option<Hits>> {
    if std::env::var("SIFT_CHAMPIONS").as_deref()!=Ok("1") {return Ok(None)}
    let allowed=match expr {
        Expr::Atom(0)=>atoms.len()==1,
        Expr::Or(nodes)=>nodes.len()==atoms.len() && nodes.iter().enumerate()
                            .all(|(i,node)|matches!(node,Expr::Atom(t) if *t==i)),
        _=>false,
    };
    if !allowed || atoms.is_empty() || atoms.len()>16 ||
       atoms.iter().any(|a|a.field.is_some() || a.prefix || a.terms.len()!=1) {
        return Ok(None)
    }
    if !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='packed_champions'")?.exists([])? {
        return Ok(None)
    }
    let mut stmt=db.prepare_cached(
        "SELECT c.universe,c.payload FROM packed_champions c JOIN sift_mutation m
            ON m.id=1 AND m.visible=c.generation WHERE c.term=?")?;
    let mut result=BTreeMap::<i64,f64>::new();
    let mut seen=BTreeSet::new();
    for a in atoms {
        if !seen.insert(a.terms[0].as_str()) {return Ok(None)}
        let entry:Option<(u32,Vec<u8>)>=stmt.query_row([&a.terms[0]],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        let Some((universe,data))=entry else {return Ok(None)};
        let rows=tensor_score::search(universe as usize,&[&data],256,true)?;
        for (id,value) in rows.hits {
            *result.entry(i64::from(id)+1).or_default()+=value;
        }
    }
    Ok((!result.is_empty()).then(||result.into_iter().collect()))
}

/// The known single-term contributions are exact. Scale unprotected candidates
/// to the bottom of the protected band, preserving their relative scores.
/// Multi-term totals are lower bounds on contributions and remain approximate.
pub(crate) fn merge(mut hits:Hits,protected:Hits,limit:usize)->Hits {
    let ids:BTreeSet<_>=protected.iter().map(|p|p.0).collect();
    hits.retain(|p|!ids.contains(&p.0));
    let cut=protected.iter().map(|p|p.1).fold(f64::INFINITY,f64::min);
    let peak=hits.iter().map(|p|p.1).fold(0.0,f64::max);
    if peak>=cut && cut>0.0 {
        let cap=f64::from_bits(cut.to_bits()-1);
        for p in &mut hits {p.1=(p.1*(cap/peak)).min(cap);}
    }
    hits.extend(protected);
    hits.sort_unstable_by(|a,b|b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    hits.truncate(limit);
    hits
}

pub(crate) fn reset(tx:&Connection)->Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS packed_champions(
            term TEXT PRIMARY KEY, universe INTEGER NOT NULL, generation INTEGER NOT NULL,
            payload BLOB NOT NULL) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS clear_champions_delete AFTER DELETE ON docs
         WHEN EXISTS(SELECT 1 FROM packed_champions)
         BEGIN DELETE FROM packed_champions; END;
         CREATE TRIGGER IF NOT EXISTS clear_champions_insert AFTER INSERT ON docs
         WHEN EXISTS(SELECT 1 FROM packed_champions)
         BEGIN DELETE FROM packed_champions; END;
         DELETE FROM packed_champions;
         UPDATE sift_mutation SET visible=random() WHERE id=1;")?;
    Ok(())
}
