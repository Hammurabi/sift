//! The canonical Balanced document is a pair of reversible symbol streams.
//! An ASCII space is always a unicode61 boundary. Splitting there lets us
//! compose token streams exactly, including arbitrary punctuation, whitespace,
//! accents and overlapping phrases. IDs and original spelling share one
//! dictionary across nearby pages, then Zstd factors repeated template runs.
use crate::{matcher::Atom,store::Document,tokenize};
use anyhow::{ensure,Context,Result};
use rusqlite::{params,Connection,OptionalExtension};
use std::cell::{OnceCell,RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::mem::size_of;

pub(crate) const TAG:u8=0xed;
const WIDTH:usize=64;
const TARGET:usize=64<<10;
const MAX_DOC:usize=2<<20;
const MAX_BOOK:usize=MAX_DOC+TARGET+2048;
const MAX_FRAME:usize=5<<20;
const HASH:usize=16;

fn pointer(key:i64)->[u8;9] {
    let mut tag=[TAG;9];
    tag[1..].copy_from_slice(&key.to_le_bytes());
    tag
}
fn key(bytes:&[u8])->Result<i64> {
    ensure!(bytes.len()==9 && bytes[0]==TAG,"invalid document book pointer");
    let id=i64::from_le_bytes(bytes[1..].try_into()?);
    ensure!(id>0,"invalid document book key");
    Ok(id)
}

struct Item {id:i64,title:String,body:String}
#[derive(Default)]
pub(crate) struct Batch {group:i64,rows:Vec<Item>,size:usize}

impl Batch {
    pub fn stage(&mut self,db:&Connection,d:&Document)->Result<[u8;9]> {
        let n=d.title.len()+d.text.len();
        if self.rows.len()>=WIDTH || self.size+n>TARGET {self.finish(db)?;}
        if self.rows.is_empty() {
            db.prepare_cached("INSERT INTO atlas_books(data) VALUES(x'')")?.execute([])?;
            self.group=db.last_insert_rowid();
        }
        Ok(pointer(self.group))
    }
    pub fn add(&mut self,id:i64,d:&Document) {
        self.size+=d.title.len()+d.text.len();
        self.rows.push(Item{id,title:d.title.clone(),body:d.text.clone()});
    }
    pub fn finish(&mut self,db:&Connection)->Result<()> {
        if self.rows.is_empty(){return Ok(());}
        // A later row in this same transaction may have evicted a member.
        let mut stmt=db.prepare_cached(
            "SELECT id FROM docs WHERE id BETWEEN ? AND ? AND body=? ORDER BY id")?;
        let ids=stmt.query_map(params![self.rows[0].id,self.rows.last().unwrap().id,
            &pointer(self.group)[..]],|r|r.get::<_,i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        self.rows.retain(|r|ids.binary_search(&r.id).is_ok());
        replace(db,self.group,&self.rows)?;
        self.rows.clear();
        self.size=0;
        Ok(())
    }
}

fn replace(db:&Connection,key:i64,rows:&[Item])->Result<()> {
    let n=if rows.is_empty() {
        db.prepare_cached("DELETE FROM atlas_books WHERE id=?")?.execute([key])?
    } else {
        db.prepare_cached("UPDATE atlas_books SET data=? WHERE id=?")?.execute(params![encode(rows)?,key])?
    };
    ensure!(n==1,"lost document book");
    Ok(())
}

fn put(out:&mut Vec<u8>,mut x:usize) {
    while x>=128 {out.push(x as u8|128);x>>=7;}
    out.push(x as u8);
}
fn next(input:&mut &[u8],limit:usize)->Result<usize> {
    let mut v=0;
    for shift in [0,7,14,21] {
        let (&b,rest)=input.split_first().context("truncated symbol")?;
        *input=rest;
        v|=((b&127) as usize)<<shift;
        if b&128==0 {ensure!(v<=limit,"symbol out of range");return Ok(v);}
    }
    anyhow::bail!("oversized symbol")
}
fn take<'a>(input:&mut &'a [u8],n:usize)->Result<&'a [u8]> {
    let (a,b)=input.split_at_checked(n).context("truncated document book")?;
    *input=b;
    Ok(a)
}

// First occurrences introduce the next symbol. A reference consumes just
// the ordinal, regardless of the byte length of the original spelling.
// A large field uses a final literal to bound adversarial vocabulary size.
fn encode(rows:&[Item])->Result<Vec<u8>> {
    ensure!((1..=WIDTH).contains(&rows.len()),"invalid book size");
    let mut out=vec![1,rows.len() as u8];
    let mut alphabet=HashMap::<&str,usize>::new();
    for row in rows {
        out.extend_from_slice(&row.id.to_le_bytes());
        for text in [&row.title,&row.body] {
            for piece in text.splitn(32768,' ') {
                if let Some(&symbol)=alphabet.get(piece) {
                    put(&mut out,symbol);
                } else {
                    alphabet.insert(piece,alphabet.len()+2);
                    put(&mut out,1);
                    put(&mut out,piece.len());
                    out.extend_from_slice(piece.as_bytes());
                }
            }
            put(&mut out,0);
        }
    }
    ensure!(out.len()<=MAX_FRAME,"book exceeds limit");
    let mut packed=zstd::bulk::compress(&out,5)?;
    let hash=blake3::hash(&packed);
    packed.extend_from_slice(&hash.as_bytes()[..HASH]);
    Ok(packed)
}

struct Symbol { raw:String, words:OnceCell<Vec<String>> }
struct Record {id:i64, fields:[Vec<u32>;2]}
#[derive(Default)]
struct Book {dict:Vec<Symbol>,rows:Vec<Record>}

fn decode(data:&[u8])->Result<Book> {
    let (frame,tag)=data.split_at(data.len().checked_sub(HASH).context("short document book")?);
    ensure!(blake3::hash(frame).as_bytes()[..HASH]==*tag,"book checksum mismatch");
    ensure!(zstd::zstd_safe::find_frame_compressed_size(frame).ok()==Some(frame.len()),"invalid book size");
    let n=zstd::zstd_safe::get_frame_content_size(frame).ok().flatten().context("missing book length")?;
    ensure!((2..=MAX_FRAME as u64).contains(&n),"book length out of range");
    let raw=zstd::bulk::decompress(frame,n as usize)?;
    let mut input=raw.as_slice();
    ensure!(next(&mut input,1)?==1,"unknown document book");
    let count=next(&mut input,WIDTH)?;
    ensure!(count>0,"empty document book");
    let mut book=Book::default();
    let mut prior=0;
    let mut total=0;
    for _ in 0..count {
        let id=i64::from_le_bytes(take(&mut input,8)?.try_into()?);
        ensure!(id>prior,"nonmonotone record ids");
        prior=id;
        let mut fields=[Vec::new(),Vec::new()];
        for (f,codes) in fields.iter_mut().enumerate() {
            let mut size=0;
            loop {
                let v=next(&mut input,book.dict.len()+1)?;
                if v==0 {break;}
                let i=if v==1 {
                    let len=next(&mut input,MAX_DOC)?;
                    let literal=std::str::from_utf8(take(&mut input,len)?)?;
                    book.dict.push(Symbol{raw:literal.to_owned(),words:OnceCell::new()});
                    book.dict.len()-1
                } else {v-2};
                size+=book.dict[i].raw.len()+usize::from(!codes.is_empty());
                ensure!(codes.len()<32768 && size<=if f==0 {1024} else {MAX_DOC},"invalid book field");
                codes.push(i as u32);
            }
            total+=size;
            ensure!(!codes.is_empty() && total<=MAX_BOOK,"invalid document book extent");
        }
        book.rows.push(Record{id,fields});
    }
    ensure!(input.is_empty(),"trailing book bytes");
    Ok(book)
}

impl Book {
    fn record(&self,id:i64)->Result<&Record> {
        let i=self.rows.binary_search_by_key(&id,|r|r.id).ok().context("missing book member")?;
        Ok(&self.rows[i])
    }
    fn text(&self,codes:&[u32])->String {
        let mut out=String::new();
        for (i,&c) in codes.iter().enumerate() {
            if i>0 {out.push(' ');}
            out.push_str(&self.dict[c as usize].raw);
        }
        out
    }
    fn words<'a>(&'a self,codes:&[u32])->Result<Vec<&'a str>> {
        let mut result=Vec::new();
        for &c in codes {
            let entry=&self.dict[c as usize];
            if entry.words.get().is_none() {
                let _=entry.words.set(tokenize::stream_words(&entry.raw)?);
            }
            result.extend(entry.words.get().unwrap().iter().map(String::as_str));
        }
        Ok(result)
    }
    fn fields(&self,id:i64)->Result<(String,String)> {
        let r=self.record(id)?;
        Ok((self.text(&r.fields[0]),self.text(&r.fields[1])))
    }
}

fn read(db:&Connection,k:i64)->Result<Vec<u8>> {
    Ok(db.prepare_cached("SELECT data FROM atlas_books WHERE id=?")?.query_row([k],|r|r.get(0))?)
}

#[derive(Default)]
pub(crate) struct Reader { key:i64, book:Book, refs:usize }
impl Reader {
    pub fn get(&mut self,db:&Connection,id:i64,tag:&[u8])->Result<(String,String)> {
        let k=key(tag)?;
        if self.key!=k {
            self.book=decode(&read(db,k)?)?;
            self.key=k;
        }
        self.refs+=1;
        self.book.fields(id)
    }
    pub fn verify(&self,db:&Connection)->Result<()> {
        if !crate::atlas_feed::unified(db)? {return Ok(());}
        let mut stmt=db.prepare("SELECT data FROM atlas_books")?;
        let mut rows=stmt.query([])?;
        let mut count=0;
        while let Some(row)=rows.next()? {count+=decode(row.get_ref(0)?.as_blob()?)?.rows.len();}
        ensure!(count==self.refs,"unreferenced document book entries");
        Ok(())
    }
}

// Remove a published range atomically. Only books straddling a boundary
// can have members outside the range, and those must survive intact.
pub(crate) fn retire(db:&Connection,ids:&[i64])->Result<()> {
    let mut keys=std::collections::BTreeSet::new();
    let mut q=db.prepare_cached("SELECT body FROM docs WHERE id=?")?;
    for &id in ids {
        let p:Vec<u8>=q.query_row([id],|row|row.get(0))?;
        keys.insert(key(&p)?);
    }
    let mut count=0;
    for k in keys {
        let book=decode(&read(db,k)?)?;
        let keep=book.rows.iter().filter(|r|ids.binary_search(&r.id).is_err())
            .map(|r|Item{id:r.id,title:book.text(&r.fields[0]),body:book.text(&r.fields[1])})
            .collect::<Vec<_>>();
        count+=book.rows.len()-keep.len();
        replace(db,k,&keep)?;
    }
    ensure!(count==ids.len(),"missing input during publication");
    Ok(())
}

pub(crate) fn forget(db:&Connection,url:&str)->Result<()> {
    let row:Option<(i64,Vec<u8>)>=db.prepare_cached(
        concat!("SELECT id,body FROM docs WHERE ", crate::store::urls::predicate!("?1"),
                " AND substr(body,1,1)=x'ed'"))?
        .query_row([url],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    if let Some((id,tag))=row {
        let k=key(&tag)?;
        let data=read(db,k)?;
        if data.is_empty() {return Ok(());} // current uncommitted batch
        let book=decode(&data)?;
        book.record(id)?;
        let rows=book.rows.iter().filter(|r|r.id!=id).map(|r|Item{
            id:r.id,title:book.text(&r.fields[0]),body:book.text(&r.fields[1])
        }).collect::<Vec<_>>();
        replace(db,k,&rows)?;
    }
    Ok(())
}

// Compare the entire frame on cache hits, even across databases, rollbacks,
// and edits to one member. Charge the decoded grammar, including an allowance
// for tokenizing each literal. Oversized books remain transient.
struct Entry { frame:Box<[u8]>, book:Rc<Book>, cost:usize }
thread_local! {
    static HOT:RefCell<std::collections::VecDeque<Entry>> = const {RefCell::new(std::collections::VecDeque::new())};
}

fn cached(db:&Connection,tag:&[u8])->Result<Rc<Book>> {
    let mut stmt=db.prepare_cached("SELECT data FROM atlas_books WHERE id=?")?;
    let mut rows=stmt.query([key(tag)?])?;
    let data=rows.next()?.context("missing document book")?.get_ref(0)?.as_blob()?;
    HOT.with(|slot| {
        let mut hot=slot.borrow_mut();
        if let Some(i)=hot.iter().position(|e|e.frame.as_ref()==data) {
            let item=hot.remove(i).unwrap();
            let hit=item.book.clone();
            hot.push_front(item);
            return Ok(hit);
        }
        let book=Rc::new(decode(data)?);
        let budget=crate::memory::display_cache();
        if budget>0 && data.len()<=TARGET {
            let mut cost=data.len()+256+book.dict.capacity()*size_of::<Symbol>()
                +book.rows.capacity()*size_of::<Record>();
            for r in &book.rows {
                for f in &r.fields {cost+=f.capacity()*4+32;}
            }
            for sym in &book.dict {
                // ASCII word starts plus non-ASCII bytes bound token count.
                let mut ascii=false;
                let mut count=0;
                for b in sym.raw.bytes() {
                    let word=b.is_ascii_alphanumeric();
                    count+=usize::from(!b.is_ascii() || (word && !ascii));
                    ascii=word;
                }
                cost+=160+sym.raw.capacity()*4+count*96;
                if cost>budget {break;}
            }
            if cost<=budget {
                let mut bytes=hot.iter().map(|e|e.cost).sum::<usize>()+cost;
                while bytes>budget || hot.len()>=64 {bytes-=hot.pop_back().unwrap().cost;}
                hot.push_front(Entry{frame:data.into(),book:book.clone(),cost});
            }
        }
        Ok(book)
    })
}

pub(crate) fn display(db:&Connection,id:i64,tag:&[u8])->Result<(String,String)> {
    cached(db,tag)?.fields(id)
}

pub(crate) fn normalized(db:&Connection,id:i64,tag:&[u8],url:&str)->Result<[String;3]> {
    let book=cached(db,tag)?;
    let r=book.record(id)?;
    let mut fields=["\0".to_owned(),"\0".to_owned(),"\0".to_owned()];
    for (out,codes) in fields.iter_mut().zip(r.fields.iter().rev()) {
        for word in book.words(codes)? {out.push_str(word);out.push('\0');}
    }
    for word in tokenize::stream_words(url)? {fields[2].push_str(&word);fields[2].push('\0');}
    Ok(fields)
}

pub(crate) fn score(words:&[&str],field:u32,atoms:&[Atom],counts:&mut [u32]) {
    for (atom,count) in atoms.iter().zip(counts) {
        if atom.field.is_some_and(|f|f!=field) || atom.terms.is_empty() {continue;}
        let n=atom.terms.len();
        let hits=words.windows(n).filter(|window|window.iter().zip(&atom.terms).enumerate()
            .all(|(i,(&word,t))|if atom.prefix && i+1==n {word.starts_with(t.as_str())} else {word==t.as_str()})).count();
        *count+=hits as u32*[5,25,2][field as usize];
    }
}

// Evaluate phrases and prefixes on symbols directly, without reconstructing
// a document or storing a parallel list of positions. Flatten only references
// to normalized dictionary entries, never the source text.
pub(crate) fn frequencies(db:&Connection,id:i64,tag:&[u8],url:&str,atoms:&[Atom])->Result<(u32,Vec<u32>)> {
    let book=cached(db,tag)?;
    let r=book.record(id)?;
    let mut counts=vec![0;atoms.len()];
    let mut len=0;
    for (f,codes) in r.fields.iter().enumerate() {
        let words=book.words(codes)?;
        len+=words.len();
        score(&words,1-f as u32,atoms,&mut counts);
    }
    let url=tokenize::stream_words(url)?;
    len+=url.len();
    score(&url.iter().map(String::as_str).collect::<Vec<_>>(),2,atoms,&mut counts);
    Ok((len as u32,counts))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lossless_cross_document_codes_and_corruption()->Result<()> {
        let raw="   Café café CAFÉ\nموسيقى  العربية \0 上海 abc éȩ  ";
        let rows=(1..=64).map(|id|Item{id,title:format!("Title {id}"),body:format!("{raw}{id}")}).collect::<Vec<_>>();
        let mut frame=encode(&rows)?;
        let b=decode(&frame)?;
        assert!(b.dict.len()<rows.len()*4);
        for r in &rows {
            let (title,body)=b.fields(r.id)?;
            assert_eq!(title,r.title);
            assert_eq!(body,r.body);
            let tokens=b.words(&b.record(r.id)?.fields[1])?;
            assert_eq!(tokens,tokenize::stream_words(&r.body)?);
            let mut counts=vec![0;1];
            score(&tokens,0,&[Atom{terms:vec!["cafe".into(),"cafe".into()],field:None,prefix:false}],&mut counts);
            assert_eq!(counts,[10]);
        }
        frame[2]^=1;
        assert!(decode(&frame).is_err());
        Ok(())
    }
}
