//! The writable run and retired slots as an exact, bounded reader-side
//! overlay. Immutable segment membership never depends on either one.
//! Large legacy runs and unusually heavy deletion backlogs use the original
//! streaming evaluator. No query-time writes or WAL checkpoints are needed.
use super::*;

type Frequencies = Vec<(u32,u32)>;
type Key = ([u8;16], i64, i64, usize, usize);

thread_local! {
    static CACHE: RefCell<Option<(Key, Rc<Overlay>)>> = const { RefCell::new(None) };
}

#[derive(Default)]
pub(super) struct Overlay {
    pub tail: Map,
    tail_tokens: u64,
    retired: BTreeMap<i64, Vec<u32>>,
    dead_docs: u64,
    dead_tokens: u64,
    // Scoped to this exact generation. Neither misses nor repeated requests
    // need another scan of the instance vocabulary.
    hot: RefCell<Vec<(Atom, Rc<Frequencies>, usize)>>,
    remaining: usize,
}

impl Overlay {
    pub fn open(db:&Connection)->Result<Option<Rc<Self>>> {
        let (pending,stale):(i64,i64)=db.prepare_cached(
            "SELECT pending,stale FROM packed_state WHERE id=1")?
            .query_row([], |r| Ok((r.get(0)?,r.get(1)?)))?;
        if pending==0 && stale==0 { return Ok(Some(Rc::new(Self::default()))); }
        let budget=crate::memory::map_bytes()/2;
        if !(0..=MAX_DOCS as i64).contains(&pending) || stale<0 ||
           pending as u128*12 + stale as u128*4 > budget as u128 {
            return Ok(None);
        }
        let key=if !db.is_autocommit() && db.prepare_cached(
            "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='sift_mutation'")?.exists([])? {
            db.prepare_cached("SELECT e.store,e.layout,m.corpus FROM sift_epoch e JOIN sift_mutation m
                               ON e.id=m.id WHERE e.id=1")?
                .query_row([],|r| Ok((r.get::<_,Vec<u8>>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?)))
                .optional()?.and_then(|(id,layout,epoch)| Some((<[u8;16]>::try_from(id).ok()?,
                                                layout,epoch,pending as usize,stale as usize)))
        } else {None};
        if let Some(k)=key {
            if let Some(existing)=CACHE.with(|slot| {
                slot.borrow().as_ref().filter(|(epoch,_)|*epoch==k).map(|(_,m)|Rc::clone(m))
            }) { return Ok(Some(existing)); }
        }
        CACHE.with(|slot| *slot.borrow_mut()=None);
        let mut live=Self::default();
        if pending>0 {
            live.tail=tail_window(db,0,i64::MAX,None,u64::MAX)?;
            if live.tail.ids.len()!=pending as usize { return Ok(None); }
            live.tail_tokens=live.tail.total();
        }
        let mut used=live.tail.ids.capacity()*8+live.tail.lengths.capacity()*4;
        if stale>0 {
            let mut q=db.prepare_cached("SELECT DISTINCT seg FROM packed_dead ORDER BY seg")?;
            let mut rows=q.query([])?;
            while let Some(row)=rows.next()? {
                let seg=row.get::<_,i64>(0)?;
                let base=Map::immutable(db,seg,true)?;
                let mut masked=base.as_ref().clone();
                masked.mask_deleted(db,seg)?;
                let mut holes=Vec::new();
                for (i,&n) in masked.lengths.iter().enumerate() {
                    if n==0 {
                        live.dead_docs+=1;
                        live.dead_tokens+=u64::from(base.lengths[i]);
                        holes.push(i as u32);
                    }
                }
                used+=holes.capacity()*4+128;
                if used>budget { return Ok(None); }
                live.retired.insert(seg,holes);
            }
            ensure!(live.dead_docs==stale as u64,"invalid retired count");
        }
        if used>budget {return Ok(None);}
        live.remaining=budget-used;
        let live=Rc::new(live);
        if let Some(k)=key { CACHE.with(|slot| *slot.borrow_mut()=Some((k,Rc::clone(&live)))); }
        Ok(Some(live))
    }

    pub fn totals(&self, sealed:(u64,u64))->Result<(u64,u64)> {
        ensure!(self.dead_docs<=sealed.0 && self.dead_tokens<=sealed.1,"invalid retired totals");
        Ok((sealed.0-self.dead_docs+self.tail.ids.len() as u64,
            sealed.1-self.dead_tokens+self.tail_tokens))
    }

    pub fn dirty(&self, seg:i64)->bool { self.retired.contains_key(&seg) }

    pub fn filter(&self, seg:i64, rows:&mut Frequencies) {
        if let Some(dead)=self.retired.get(&seg) {
            let mut i=0;
            rows.retain(|&(d,_)| {
                while i<dead.len() && dead[i]<d {i+=1;}
                dead.get(i)!=Some(&d)
            });
        }
    }

    pub fn frequencies(&self, db:&Connection, atom:&Atom)->Result<Rc<Frequencies>> {
        let mut hot=self.hot.borrow_mut();
        if let Some(i)=hot.iter().rposition(|(key,_,_)|key==atom) {
            let entry=hot.remove(i);
            let list=Rc::clone(&entry.1);
            hot.push(entry);
            return Ok(list);
        }
        let list=Rc::new(if atom.prefix || atom.terms.len()!=1 {
            self.positional(db,atom)?
        } else {
            self.exact(db,&atom.terms[0],atom.field)?
        });
        let charge=atom.terms.iter().map(|s| s.len()+32).sum::<usize>()+list.capacity()*8+192;
        if charge<=self.remaining {
            let mut used=hot.iter().map(|x|x.2).sum::<usize>()+charge;
            while used>self.remaining || hot.len()>=128 { used-=hot.remove(0).2; }
            hot.push((atom.clone(),Rc::clone(&list),charge));
        }
        Ok(list)
    }

    // A phrase cannot straddle documents. Resolve it in disjoint windows
    // of whole documents, retaining only the resulting frequencies. The
    // shared overlay still has one ordinal space, one DF and one mean length.
    fn positional(&self, db:&Connection, atom:&Atom)->Result<Frequencies> {
        let mut rows=Vec::new();
        let mut start=0;
        let lengths=&self.tail.lengths;
        while start<lengths.len() {
            let mut end=lengths.len();
            if self.tail_tokens>MAX_TOKENS {
                let mut tokens=0;
                end=start;
                while end<lengths.len() && tokens+u64::from(lengths[end])<=MAX_TOKENS {
                    tokens+=u64::from(lengths[end]);
                    end+=1;
                }
                ensure!(end>start,"invalid live document length");
            }
            let ids=&self.tail.ids[start..end];
            let matches=matcher::frequencies(atom,&lengths[start..end],
                &mut |word,prefix| delta(db,ids,word,prefix))?;
            if start==0 && end==lengths.len() {return Ok(matches);}
            rows.extend(matches.into_iter().map(|(d,w)|(start as u32+d,w)));
            start=end;
        }
        Ok(rows)
    }

    fn exact(&self,db:&Connection,word:&str,wanted:Option<u32>)->Result<Frequencies> {
        let mut q=db.prepare_cached("SELECT doc,col FROM occurrences WHERE term=?1")?;
        let mut rows=q.query([word])?;
        let mut scores=vec![0u32;self.tail.ids.len()];
        while let Some(row)=rows.next()? {
            let (field,weight)=match row.get_ref(1)?.as_str()? {
                "body"=>(0,5u32), "title"=>(1,25), "url"=>(2,2), _=>bail!("unknown column")
            };
            if wanted.is_none_or(|f| f==field) {
                let d=self.tail.ordinal(row.get(0)?)?;
                scores[d]=scores[d].checked_add(weight).context("term frequency overflow")?;
            }
        }
        Ok(scores.into_iter().enumerate()
            .filter_map(|(d,w)| (w>0).then_some((d as u32,w))).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_directory_spans_multiple_token_windows() -> Result<()> {
        // Sparse fixture. The unqueried padding tokens are represented by
        // their docsize counts only (2^21 body tokens in each document).
        let db=Connection::open_in_memory()?;
        db.execute_batch("
            CREATE TABLE packed_state(id,pending,stale);
            INSERT INTO packed_state VALUES(1,3,0);
            CREATE TABLE fts_docsize(id INTEGER PRIMARY KEY,sz);
            INSERT INTO fts_docsize VALUES(4,x'818080000101'),(8,x'818080000101'),(25,x'818080000101');
            CREATE TABLE occurrences(term,doc,col,offset);
            INSERT INTO occurrences VALUES
                ('red',4,'body',1),('moon',4,'body',2),
                ('red',8,'body',1),('moon',8,'body',3),
                ('red',25,'body',1),('moon',25,'body',2),('moons',25,'title',0);")?;
        assert_eq!(tail(&db,0,i64::MAX,None)?.ids, [4]);
        let live=Overlay::open(&db)?.expect("multi-window run should stay on the overlay");
        assert_eq!(live.totals((10,100))?, (13,100+3*((1<<21)+2)));
        for (words,prefix,expected) in [
            (vec!["moon"], false, vec![(0,5),(1,5),(2,5)]),
            (vec!["red","moon"], false, vec![(0,5),(2,5)]),
            (vec!["moon"], true, vec![(0,5),(1,5),(2,30)]),
        ] {
            let atom=Atom{terms:words.into_iter().map(String::from).collect(),field:None,prefix};
            let matches=live.frequencies(&db,&atom)?;
            assert_eq!(*matches,expected);
            assert!(Rc::ptr_eq(&matches,&live.frequencies(&db,&atom)?));
        }
        Ok(())
    }
}
