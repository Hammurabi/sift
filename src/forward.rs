//! Sparse forward tapes for high-frequency terms. Only a selected term's
//! body offsets move to the tape. Its ordinary posting still contains the
//! real ID, field frequencies, title and URL coordinates. Equal 32 KiB
//! symbol sequences across segments share one immutable frame.
use super::{Builder, Corpus, Tape};
use crate::{lexicon, posting};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};

const PART: usize = 32768;
const LIMIT: usize = 262144;
// The legacy decoder reserves this escape. Split streams use 03 ff 07.
const TAG: &[u8] = &[3,255,15];
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS packed_forward(
    hash BLOB PRIMARY KEY CHECK(length(hash)=32), frame BLOB NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS packed_parts(
    seg INTEGER NOT NULL REFERENCES packed_segments(seg) ON DELETE CASCADE,
    part INTEGER NOT NULL, hash BLOB NOT NULL REFERENCES packed_forward(hash),
    PRIMARY KEY(seg,part)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS packed_by_hash ON packed_parts(hash);
CREATE TRIGGER IF NOT EXISTS packed_drop_part AFTER DELETE ON packed_parts BEGIN
    DELETE FROM packed_forward WHERE hash=OLD.hash AND NOT EXISTS(
      SELECT 1 FROM packed_parts WHERE hash=OLD.hash);
END;";

struct Frames {
    pieces: Vec<(blake3::Hash,Vec<u8>)>,
    tag: [u8;16],
}

impl Frames {
    fn new(symbols:&[u8])->Result<Self> {
        let mut pieces=Vec::new();
        for bytes in symbols.chunks(PART) {
            let frame=zstd::bulk::compress(bytes,5)?;
            pieces.push((blake3::hash(&frame),frame));
        }
        Ok(Self{pieces,tag:blake3::hash(symbols).as_bytes()[..16].try_into()?})
    }

    fn publish(&self, db:&Connection, seg:i64)->Result<()> {
        ensure!(!db.is_autocommit(),"forward publication requires a transaction");
        db.execute_batch(SCHEMA)?;
        for (i,(digest,frame)) in self.pieces.iter().enumerate() {
            let key=digest.as_bytes().as_slice();
            db.execute("INSERT OR IGNORE INTO packed_forward(hash,frame) VALUES(?,?)",
                       params![key,frame])?;
            ensure!(db.prepare_cached("SELECT 1 FROM packed_forward WHERE hash=? AND frame=?")?
                .exists(params![key,frame])?,"forward frame collision or corruption");
            db.execute("INSERT INTO packed_parts VALUES(?,?,?)",params![seg,i as i64,key])?;
        }
        Ok(())
    }
}

pub(super) fn available(db:&Connection)->Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='packed_forward'")?
       .exists([])?)
}

pub(crate) fn stats(db:&Connection)->Result<(i64,i64,i64)> {
    if !available(db)? {return Ok((0,0,0));}
    Ok(db.query_row("SELECT coalesce(sum(length(frame)),0),count(*),
        (SELECT count(*) FROM packed_parts) FROM packed_forward", [],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?)
}

pub(crate) fn check(db:&Connection)->Result<()> {
    if available(db)? {
        ensure!(!db.prepare("SELECT 1 FROM packed_forward f WHERE NOT EXISTS
            (SELECT 1 FROM packed_parts p WHERE p.hash=f.hash)")?.exists([])?,
            "orphan forward frame");
        ensure!(!db.prepare("SELECT 1 FROM packed_parts p LEFT JOIN packed_forward f USING(hash)
             LEFT JOIN packed_segments s USING(seg) WHERE f.hash IS NULL OR s.seg IS NULL")?
             .exists([])?,"dangling forward reference");
    }
    Ok(())
}

impl Builder<'_> {
    pub(super) fn forward(&mut self, corpus:&Corpus, tape:&Tape, buffered:&mut bool)->Result<bool> {
        let size=corpus.tokens.len()+self.lengths.len();
        if !(4096..=LIMIT).contains(&size) || size*16 > self.staging_limit ||
            tape.0.len()>self.staging_limit/3 {return Ok(false);}
        let mut candidates=Vec::new();
        tape.visit(|id,_,_,bytes| {
            if bytes.len()>=512 {candidates.push((bytes.len(),id));}
            Ok(())
        })?;
        if candidates.is_empty() { return Ok(false); }
        candidates.sort_unstable_by(|a,b|b.cmp(a));
        let mut codes=vec![0u8;corpus.term as usize+1];
        for (i,&(_,id)) in candidates.iter().take(254).enumerate() {codes[id]=i as u8+1;}
        let mut symbols=Vec::with_capacity(size);
        let mut covered=0;
        for pair in corpus.base.windows(2) {
            for &term in &corpus.tokens[pair[0]..pair[1]] {
                let symbol=codes[term as usize];
                covered+=usize::from(symbol!=0);
                symbols.push(symbol);
            }
            symbols.push(255);
        }
        if covered<2048 || covered*4<size {return Ok(false);}
        let frames=Frames::new(&symbols)?;
        let installed=available(self.db)?;
        let mut extra=if installed {0usize} else {3*4096};
        for (index,(hash,frame)) in frames.pieces.iter().enumerate() {
            extra+=128;
            if frames.pieces[..index].iter().any(|(key,_)|key==hash) {continue;}
            if installed && self.db.prepare_cached("SELECT 1 FROM packed_forward WHERE hash=?")?
                .exists([hash.as_bytes().as_slice()])? {continue;}
            extra+=frame.len()+64;
        }
        if !*buffered {
            self.index.buffer();
            tape.visit(|_,term,df,bytes|self.index.push(term,df,bytes))?;
            *buffered=true;
        }
        let baseline=self.index.footprint()?;
        if extra>=baseline {return Ok(false);}
        let mut trial=lexicon::Builder::new(self.db,self.seg)?;
        trial.buffer();
        tape.visit(|id,term,df,bytes| {
            if codes[id]==0 {return trial.push(term,df,bytes);}
            let mut rows=posting::decode(bytes,self.lengths.len())?;
            for row in &mut rows {
                for (i,off) in row.positions.iter_mut().enumerate() {
                    if *off>>30!=0 {break;}
                    *off=i as u32;
                }
            }
            let mut packed=TAG.to_vec();
            packed.push(codes[id]);
            packed.extend_from_slice(&frames.tag);
            packed.extend_from_slice(&posting::encode(&rows)?);
            trial.push(term,df,&packed)
        })?;
        // Pay a margin for the extra phrase verification work and for
        // references, even when a frame is already stored.
        if trial.footprint()?+extra+baseline/16>=baseline {return Ok(false);}
        frames.publish(self.db,self.seg)?;
        self.index=trial;
        Ok(true)
    }
}

pub(super) struct Index {
    tag:[u8;16],
    rows:Vec<Vec<(u32,u32)>>,
}

impl Index {
    fn load(db:&Connection,seg:i64,docs:usize)->Result<Self> {
        let mut q=db.prepare_cached("SELECT p.part,p.hash,f.frame FROM packed_parts p
            JOIN packed_forward f USING(hash) WHERE seg=? ORDER BY part")?;
        let mut cursor=q.query([seg])?;
        let mut raw=Vec::new();
        while let Some(row)=cursor.next()? {
            let bytes=row.get_ref(2)?.as_blob()?;
            ensure!(raw.len()<LIMIT && raw.len()%PART==0 &&
                row.get::<_,i64>(0)?==(raw.len()/PART) as i64 &&
                bytes.len()<=PART+512 && blake3::hash(bytes).as_bytes().as_slice()==row.get_ref(1)?.as_blob()?,
                "invalid forward frame");
            let part=zstd::bulk::decompress(bytes,PART)?;
            ensure!(!part.is_empty(),"empty forward frame");
            raw.extend_from_slice(&part);
        }
        let mut rows=vec![Vec::new();255];
        let (mut doc,mut pos)=(0u32,0u32);
        for &sym in &raw {
            ensure!((doc as usize)<docs,"too many forward documents");
            if sym==255 {doc+=1; pos=0; continue;}
            if sym!=0 {rows[sym as usize].push((doc,pos));}
            pos+=1;
        }
        ensure!(doc as usize==docs && pos==0,"forward document count mismatch");
        Ok(Self{tag:blake3::hash(&raw).as_bytes()[..16].try_into()?,rows})
    }
}

pub(super) fn marked(bytes:&[u8])->bool {bytes.starts_with(TAG)}
pub(super) fn frequencies(bytes:&[u8])->Result<&[u8]> {
    if !marked(bytes) {return Ok(bytes);}
    ensure!(bytes.len()>20 && (1..=254).contains(&bytes[3]),"invalid forward reference");
    Ok(&bytes[20..])
}

impl super::Reader {
    pub(super) fn forward_positions(&self,db:&Connection,data:&[u8])->Result<Vec<posting::Posting>> {
        let mut posts=posting::decode(frequencies(data)?,self.docs)?;
        if self.forward.get().is_none() {
            let _=self.forward.set(Index::load(db,self.seg,self.docs)?);
        }
        let index=self.forward.get().context("missing forward tape")?;
        ensure!(data[4..20]==index.tag,"mismatched forward tape");
        let mut coords=index.rows[data[3] as usize].iter();
        for post in &mut posts {
            for (i,off) in post.positions.iter_mut().enumerate() {
                if *off>>30!=0 {break;}
                let &(doc,p)=coords.next().context("missing forward position")?;
                ensure!(doc==post.doc && *off==i as u32,"forward coordinate mismatch");
                *off=p;
            }
        }
        ensure!(coords.next().is_none(),"extra forward positions");
        Ok(posts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sharing::Reader;

    #[test]
    fn exact_trial_reuses_an_existing_tape_and_recovers_positions()->Result<()> {
        let db=Connection::open_in_memory()?;
        db.execute_batch("PRAGMA foreign_keys=ON;
            CREATE TABLE packed_segments(seg INTEGER PRIMARY KEY);
            CREATE TABLE packed_blocks(seg INTEGER,last TEXT,data BLOB,PRIMARY KEY(seg,last));
            CREATE TABLE packed_offsets(seg INTEGER,last TEXT,data BLOB,PRIMARY KEY(seg,last));
            INSERT INTO packed_segments VALUES(1),(2);")?;
        let mut x=983u32;
        let mut symbols=Vec::new();
        let mut posts=Vec::new();
        for doc in 0..128 {
            let mut positions=Vec::new();
            for p in 0..1024 {
                x^=x<<13; x^=x>>17; x^=x<<5;
                symbols.push((x&1) as u8);
                if x&1!=0 {positions.push(p);}
            }
            symbols.push(255);
            posts.push(posting::Posting{doc,positions});
        }
        let tx=db.unchecked_transaction()?;
        Frames::new(&symbols)?.publish(&tx,1)?;
        let lengths=[1024;128];
        let mut builder=Builder::new(&tx,2,&lengths)?;
        let mut corpus=Corpus::new(&lengths);
        corpus.record(&posts)?;
        let mut tape=Tape::default();
        tape.push("marker",128,&posting::encode(&posts)?);
        let mut buffered=false;
        assert!(builder.forward(&corpus,&tape,&mut buffered)?);
        builder.index.finish()?;
        let (_,frames,refs)=stats(&tx)?;
        assert!(frames>0 && refs==2*frames);
        let reader=Reader::new(2,128);
        let mut seen=false;
        lexicon::lookup(&tx,2,"marker",false,|_,df,data| {
            assert!(marked(data));
            assert_eq!(df,128);
            assert_eq!(reader.positions(&tx,data)?,posts);
            seen=true;
            Ok(false)
        })?;
        assert!(seen);
        Ok(())
    }

    #[test]
    fn shared_frames_survive_reference_deletion_and_detect_corruption()->Result<()> {
        let db=Connection::open_in_memory()?;
        db.execute_batch("PRAGMA foreign_keys=ON;
            CREATE TABLE packed_segments(seg INTEGER PRIMARY KEY);
            INSERT INTO packed_segments VALUES(1),(2),(3);")?;
        assert_eq!(stats(&db)?,(0,0,0));
        let raw=[0,5,0,5,255,0,5,255];
        let frame=Frames::new(&raw)?;
        let tx=db.unchecked_transaction()?;
        frame.publish(&tx,1)?;
        frame.publish(&tx,2)?;
        tx.commit()?;
        let tx=db.unchecked_transaction()?;
        frame.publish(&tx,3)?;
        tx.rollback()?;
        let (cost,count,refs)=stats(&db)?;
        assert!(cost>0);
        assert_eq!((count,refs),(1,2));
        let mut data=TAG.to_vec();
        data.push(5);
        data.extend_from_slice(&frame.tag);
        let mut posts=vec![
            posting::Posting{doc:0,positions:vec![0,1,(1<<30)+7]},
            posting::Posting{doc:1,positions:vec![0,(2<<30)+14]},
        ];
        data.extend_from_slice(&posting::encode(&posts)?);
        posts[0].positions[..2].copy_from_slice(&[1,3]);
        posts[1].positions[0]=1;
        db.execute("DELETE FROM packed_segments WHERE seg=1",[])?;
        assert_eq!(stats(&db)?,(cost,1,1));
        check(&db)?;
        assert_eq!(Reader::new(2,2).positions(&db,&data)?,posts);
        db.execute("UPDATE packed_forward SET frame=zeroblob(length(frame))",[])?;
        let reader=Reader::new(2,2);
        assert!(reader.positions(&db,&data).is_err());
        assert_eq!(reader.frequencies(&db,&data,None)?,vec![(0,35),(1,7)]);
        db.execute("DELETE FROM packed_segments WHERE seg=2",[])?;
        assert_eq!(stats(&db)?,(0,0,0));
        Ok(())
    }
}
