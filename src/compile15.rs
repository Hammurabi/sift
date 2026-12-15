//! Single input pass. Accepted, canonical captures leave a private compressed
//! forward tape in an anonymous SQLite file. Replays never build a second
//! positional index. All limits apply to one independently publishable shard.
use crate::{blocks15, champions, ingest, language15, packed, proofs, reference::Corpus,
            store::{self, Document, Store}, tokenize};
use anyhow::{ensure, Context, Result};
use clap::Args;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_KEYS:usize=2_000_000;
const MAX_TOKENS:usize=40_000_000;
const MAX_PAIRS:usize=4_000_000;
const MAX_COLUMN:usize=32<<20;
const FIELD:u32=u32::MAX;
type Row=(u32,u32);

#[derive(Args,Debug)]
pub struct Options {
    #[command(flatten)]
    pub source: ingest::Import,
    /// Number of exact candidate terms before byte allocation.
    #[arg(long,default_value_t=8192)]
    terms:usize,
    /// Number of additional exact, infrequent words to pool in sorted blocks.
    #[arg(long,default_value_t=0)]
    tail_terms:usize,
    /// Also let pure numbers compete for the existing tail budget.
    #[arg(long)]
    numeric_tail:bool,
    /// Retain the tape's eligible text for a later Atlas passages build.
    #[arg(long)]
    atlas_passages:bool,
    /// Pool additional alphabetic non-ASCII terms after global tail selection.
    #[arg(long,default_value_t=0)]
    script_tail:usize,
    /// Cap the combined payload. Zero derives a budget from live document count.
    #[arg(long,default_value_t=0)]
    supplement_bytes:usize,
    /// Upper bound on adjacent phrase payload, shared across the shard.
    #[arg(long,default_value_t=750000)]
    phrase_bytes:usize,
    /// Maximum compressed reference passage bytes, after lexical allocation.
    #[arg(long,default_value_t=3145728)]
    evidence_bytes:usize,
    /// Collect more unigram candidates and score original phrase windows.
    #[arg(long)]
    deep_evidence:bool,
    /// Reserve ordinary word windows before adding deeper evidence.
    #[arg(long,requires="deep_evidence")]
    layered_evidence:bool,
    /// Rebuild the completed SQLite file to remove page fragmentation.
    #[arg(long)]
    vacuum:bool,
    /// Number of popular title and URL operands to keep in each field.
    #[arg(long,default_value_t=256)]
    field_terms:usize,
    /// Use descending global document frequency instead of script quotas.
    #[arg(long)]
    global_vocab:bool,
}

pub(crate) struct Tape {
    db:Connection,
    ids:HashMap<String,u32>,
    string_bytes:usize,
    tokens:usize,
}
impl Tape {
    fn new()->Result<Self> {
        // An empty SQLite path creates a private temporary file automatically
        // unlinked on close. It cannot be reopened as a reference index.
        let db=Connection::open("")?;
        db.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
            PRAGMA cache_size=-8192; PRAGMA max_page_count=262144;
            CREATE TABLE tape(id INTEGER PRIMARY KEY,coords BLOB,excerpt BLOB,signature BLOB);
            BEGIN")?;
        Ok(Self{db,ids:HashMap::new(),string_bytes:0,tokens:0})
    }

    pub(crate) fn push(&mut self,id:u32,d:&Document)->Result<()> {
        ensure!((1..=1_000_000).contains(&id),"split compilation at one million document IDs");
        let mut tape=Vec::new();
        for field in [&d.text,&d.title,&d.url] {
            for word in tokenize::stream_words(field)? {
                self.tokens+=1;
                ensure!(self.tokens<=MAX_TOKENS,"split compilation at 40M tokens");
                // Even an omitted word occupies a position. Never collapse
                // gaps and never allow a phrase to cross a field boundary.
                let code=if word.len()>128 || !word.chars().all(char::is_alphanumeric) {
                    0
                } else if let Some(&v)=self.ids.get(&word) {v} else {
                    self.string_bytes+=word.len();
                    ensure!(self.ids.len()<MAX_KEYS && self.string_bytes<=96<<20,
                            "split compilation at 2M tokens in the vocabulary or 96 MiB of keys");
                    let v=self.ids.len() as u32+1;
                    self.ids.insert(word,v);
                    v
                };
                tape.extend_from_slice(&code.to_le_bytes());
            }
            tape.extend_from_slice(&FIELD.to_le_bytes());
        }
        let mut n=match d.tier.as_str() {
            "compact"=>0,
            "full"=>d.text.len(),
            "passage"=>1536.min(d.text.len()),
            _ if d.text.len()<=1024 || d.quality>=0.8=>d.text.len(),
            _ if d.quality>=0.45=>1536.min(d.text.len()),
            _=>0,
        }.min(16384);
        while !d.text.is_char_boundary(n) {n-=1;}
        let mut excerpt=&d.text[..n];
        if n<d.text.len() {
            excerpt=excerpt.trim_end_matches(|c:char| c.is_alphanumeric() ||
                matches!(c,'\u{0300}'..='\u{036f}'|'\u{064b}'..='\u{065f}'|'\u{0670}'));
        }
        let data=zstd::bulk::compress(&tape,1)?;
        let quote=zstd::bulk::compress(excerpt.as_bytes(),1)?;
        let mut h=blake3::Hasher::new();
        for w in d.text.split_whitespace() {h.update(w.as_bytes()).update(&[0]);}
        self.db.prepare_cached("INSERT OR REPLACE INTO tape VALUES(?,?,?,?)")?
            .execute(params![id,data,quote,h.finalize().as_bytes().as_slice()])?;
        Ok(())
    }

    pub(crate) fn passage(&self,id:u32)->Result<String> {
        let data:Vec<u8>=self.db.prepare_cached("SELECT excerpt FROM tape WHERE id=?")?
            .query_row([id],|r|r.get(0))?;
        Ok(String::from_utf8(zstd::bulk::decompress(&data,16384)?)?)
    }

    fn visit(&self,db:&Connection,mut f:impl FnMut(u32,f64,&[u32])->Result<()>)->Result<()> {
        let mut query=db.prepare("SELECT id,quality,digest FROM docs ORDER BY id")?;
        let mut rows=query.query([])?;
        let mut get=self.db.prepare("SELECT coords,signature FROM tape WHERE id=?")?;
        while let Some(row)=rows.next()? {
            let id:u32=row.get(0)?;
            let mut r=get.query([id])?;
            let src=r.next()?.context("incomplete forward tape")?;
            ensure!(src.get_ref(1)?.as_blob()?==row.get_ref(2)?.as_blob()?,"document changed during compilation");
            let raw=zstd::bulk::decompress(src.get_ref(0)?.as_blob()?,8<<20)?;
            ensure!(raw.len()%4==0,"bad token frame");
            let tokens=raw.chunks_exact(4).map(|p|u32::from_le_bytes(p.try_into().unwrap())).collect::<Vec<_>>();
            ensure!(tokens.last()==Some(&FIELD) && tokens.iter().filter(|&&t|t==FIELD).count()==3,
                    "invalid field separators");
            f(id,row.get(1)?,&tokens)?;
        }
        Ok(())
    }
}

fn digest(gen:i64,max:u32,key:&str,data:&[u8])->[u8;16] {
    let mut h=blake3::Hasher::new();
    h.update(b"sift:column:15").update(&gen.to_le_bytes()).update(&max.to_le_bytes());
    h.update(&(key.len() as u32).to_le_bytes()).update(key.as_bytes()).update(data);
    h.finalize().as_bytes()[..16].try_into().unwrap()
}

fn page(i:u32)->String {format!("@c{i}")}

// SQLite WITHOUT ROWID reserves only a fraction of a page for an inline
// payload. Share overflow pages between unrelated large columns.
struct Writer<'a> {
    db:&'a Connection,
    gen:i64,
    max:u32,
    block:u32,
    group:Vec<u8>,
    remaining:usize,
}
impl Writer<'_> {
    fn put(&self,key:&str,data:&[u8])->Result<()> {
        self.db.prepare_cached("INSERT INTO packed_champions VALUES(?,?,?,?)")?
            .execute(params![key,self.max,self.gen,data])?;
        Ok(())
    }
    fn flush(&mut self)->Result<()> {
        if !self.group.is_empty() {
            self.put(&page(self.block),&self.group)?;
            self.group.clear();
            self.block+=1;
        }
        Ok(())
    }
    fn add(&mut self,key:&str,data:&[u8],cap:usize)->Result<bool> {
        let shared=key.len()+data.len()>860;
        let cost=key.len()+data.len()+17+if shared {12} else {0};
        if cost>self.remaining.min(cap) {return Ok(false);}
        let mut value=vec![u8::from(shared)];
        value.extend_from_slice(&digest(self.gen,self.max,key,data));
        if shared {
            if self.group.len()+data.len()>65536 {self.flush()?;}
            for v in [self.block,self.group.len() as u32,data.len() as u32] {
                value.extend_from_slice(&v.to_le_bytes());
            }
            self.group.extend_from_slice(data);
        } else {value.extend_from_slice(data);}
        self.put(key,&value)?;
        self.remaining-=cost;
        Ok(true)
    }
}

// Pool infrequent operands in sorted blocks. A seek on the block minimum
// identifies the only possible block. The literal UTF-8 bytes must match.
// No fingerprints, document sampling or approximate membership are involved.
const TAIL_RAW: usize = 1 << 20;
fn tail_block(words:&[(String,u64)],columns:&[Vec<Row>],model:&Corpus)->Result<Vec<u8>> {
    let mut raw=Vec::new();
    for ((word,df),rows) in words.iter().zip(columns) {
        ensure!(rows.len() as u64==*df && *df<=512 && word.len()<=128,
                "invalid rare operand");
        let bytes=encoded(rows,model)?;
        raw.push(word.len() as u8);
        raw.extend_from_slice(word.as_bytes());
        raw.extend_from_slice(&u16::try_from(bytes.len())?.to_le_bytes());
        raw.extend_from_slice(&bytes);
    }
    ensure!(raw.len()<=TAIL_RAW,"oversized rare term block");
    Ok(zstd::bulk::compress(&raw,6)?)
}

fn tail_read(db:&Connection,max:u32,gen:i64,word:&str)->Result<Option<Vec<u8>>> {
    if word.is_empty() || word.len()>128 || !word.chars().all(char::is_alphanumeric) {
        return Ok(None);
    }
    let start:Option<String>=db.prepare_cached(
        "SELECT term FROM packed_champions WHERE term>='~' AND term<=?
         AND generation=? AND universe=? ORDER BY term DESC LIMIT 1")?
        .query_row(params![format!("~{word}"),gen,max],|r|r.get(0)).optional()?;
    let Some(key)=start else {return Ok(None)};
    let bytes=stored_column(db,max,gen,&key)?.context("missing rare term block")?;
    let data=zstd::bulk::decompress(&bytes,TAIL_RAW)?;
    let mut input=data.as_slice();
    while let Some((&n,rest))=input.split_first() {
        let n=n as usize;
        ensure!((1..=128).contains(&n) && rest.len()>=n+2,"truncated rare key");
        let m=u16::from_le_bytes(rest[n..n+2].try_into()?) as usize;
        ensure!(m>=9 && rest.len()>=n+2+m,"truncated rare operand");
        match rest[..n].cmp(word.as_bytes()) {
            std::cmp::Ordering::Equal=>return Ok(Some(rest[n+2..n+2+m].to_vec())),
            std::cmp::Ordering::Greater=>return Ok(None),
            std::cmp::Ordering::Less=>input=&rest[n+2+m..],
        }
    }
    Ok(None)
}

pub(crate) fn column(db:&Connection,max:u32,gen:i64,key:&str)->Result<Option<Vec<u8>>> {
    if let Some(data)=stored_column(db,max,gen,key)? {return Ok(Some(data));}
    tail_read(db,max,gen,key)
}

// Expansion may use rare terms as exact matches without enumerating every
// rare alternative for each spelling request.
pub(crate) fn rare_exact(db:&Connection,word:&str)->Result<bool> {
    let epoch=db.prepare_cached(
        "SELECT universe,generation FROM packed_champions JOIN sift_mutation m
            ON m.id=1 AND m.visible=generation WHERE term=''")?
        .query_row([],|r| Ok((r.get::<_,u32>(0)?,r.get::<_,i64>(1)?))).optional()?;
    if let Some((max,gen))=epoch {return Ok(tail_read(db,max,gen,word)?.is_some());}
    Ok(false)
}

pub(crate) fn stored_column(db:&Connection,max:u32,gen:i64,key:&str)->Result<Option<Vec<u8>>> {
    let mut stmt=db.prepare_cached(
        "SELECT payload FROM packed_champions WHERE term=? AND generation=? AND universe=?")?;
    let Some(value)=stmt.query_row(params![key,gen,max],|r|r.get::<_,Vec<u8>>(0)).optional()?
        else {return Ok(None)};
    ensure!(value.len()>=17,"truncated compact column");
    let data=match value[0] {
        0=>value[17..].to_vec(),
        1 if value.len()==29=>{
            let u=|i:usize|u32::from_le_bytes(value[i..i+4].try_into().unwrap());
            let start=u(21) as usize;
            let len=u(25) as usize;
            ensure!(len<=MAX_COLUMN,"oversized frequency column");
            let block=stmt.query_row(params![page(u(17)),gen,max],|r|r.get::<_,Vec<u8>>(0))?;
            ensure!(start<=block.len() && len<=block.len()-start,"invalid column link");
            block[start..start+len].to_vec()
        }
        _=>anyhow::bail!("invalid compact column"),
    };
    ensure!(digest(gen,max,key,&data)==value[1..17],"compact column checksum mismatch");
    Ok(Some(data))
}

pub(crate) fn key(terms:&[String],field:Option<u32>)->Option<String> {
    match (terms,field) {
        ([a],None)=>Some(a.clone()),
        ([a],Some(f @ (1|2)))=>Some(format!(":{f}{a}")),
        ([a,b],None)=>Some(format!("^{a} {b}")),
        ([a,b,c],None)=>Some(format!("^{a} {b} {c}")),
        _=>None,
    }
}

// One sparse coordinate per document and term, composed of weighted field
// components. Ordered pairs/triples are contracted separately in field order.
type Gram=[u16;3];
fn coordinates(tokens:&[u32],map:&[u32],mut term:impl FnMut(u32,usize),
               mut phrase:impl FnMut(Gram,usize)) {
    let (mut field,mut a,mut b)=(0,0,0);
    for &word in tokens {
        if word==FIELD {field+=1;a=0;b=0;continue;}
        let c=map[word as usize];
        if c!=0 {
            term(c,field);
            if c>u16::MAX as u32 {a=0;b=0;continue;}
            let c=c as u16;
            if b!=0 {
                phrase([b,c,0],field);
                if a!=0 {phrase([a,b,c],field);}
            }
        }
        a=b;b=c as u16;
    }
}

// Sparse selectors for adjacency. Only repeated keys need counters. Colliding
// first observations may nominate an extra key, but never a posting. The
// second pass uses exact keys and counts before any phrase can be published.
struct Census {
    seen:Vec<u64>,
    counts:HashMap<Gram,(u32,u32)>,
}
impl Census {
    fn record(&mut self,gram:Gram,doc:u32) {
        let [a,b,c]=gram;
        let x=(u64::from(a)<<32)|(u64::from(b)<<16)|u64::from(c);
        let x=x.wrapping_mul(0x9e3779b97f4a7c15);
        let i=(x>>38) as usize;
        let bit=1u64<<(i%64);
        let cell=&mut self.seen[i/64];
        if *cell&bit==0 {*cell|=bit;return;}
        if self.counts.len()>=MAX_PAIRS && !self.counts.contains_key(&gram) {return;}
        let (last,df)=self.counts.entry(gram).or_default();
        if *last!=doc {*last=doc;*df+=1;}
    }
    fn winners(self)->HashMap<Gram,Vec<Row>> {
        let mut v=self.counts.into_iter().map(|(key,(_,n))|(std::cmp::Reverse(n),key))
            .collect::<Vec<_>>();
        if v.len()>32768 {v.select_nth_unstable(32768);v.truncate(32768);}
        v.into_iter().map(|(_,key)|(key,Vec::new())).collect()
    }
}

fn append(rows:&mut Vec<Row>,doc:u32,weight:u32) {
    if let Some((_,w))=rows.last_mut().filter(|(d,_)|*d==doc) {*w+=weight;}
    else {rows.push((doc,weight));}
}

fn encoded(rows:&[Row],model:&Corpus)->Result<Vec<u8>> {
    let output=blocks15::encode(rows,model)?;
    ensure!(blocks15::df(&output)?==rows.len() as u64 && blocks15::decode(&output,model)?==rows,
            "inexact column encoding");
    Ok(output)
}

// Optional staging data, priced separately from the scoring supplement.
// The tape already checked document signatures during the column passes.
fn save_passages(db:&Connection,tape:&Tape,gen:i64)->Result<usize> {
    db.execute_batch("CREATE TABLE atlas_passages(
        id INTEGER PRIMARY KEY, generation INTEGER NOT NULL, payload BLOB NOT NULL,
        tag BLOB NOT NULL)")?;
    let mut ids=db.prepare("SELECT id,digest FROM docs ORDER BY id")?;
    let mut get=tape.db.prepare("SELECT excerpt,signature FROM tape WHERE id=?")?;
    let mut add=db.prepare("INSERT INTO atlas_passages VALUES(?,?,?,?)")?;
    let mut entries=ids.query([])?;
    let mut total=0usize;
    while let Some(row)=entries.next()? {
        let id:i64=row.get(0)?;
        let digest=row.get_ref(1)?.as_blob()?;
        let mut rows=get.query([id])?;
        let entry=rows.next()?.context("missing tape document")?;
        ensure!(entry.get_ref(1)?.as_blob()?==digest,"passage identity mismatch");
        let data=entry.get_ref(0)?.as_blob()?;
        let tag=passage_tag(id,gen,digest,data);
        add.execute(params![id,gen,data,tag.as_bytes().as_slice()])?;
        total+=data.len()+32;
    }
    Ok(total)
}

pub(crate) fn passage_tag(id:i64,gen:i64,digest:&[u8],data:&[u8])->blake3::Hash {
    let mut h=blake3::Hasher::new();
    h.update(&id.to_le_bytes()).update(&gen.to_le_bytes()).update(digest).update(data).finalize()
}

// A hash collision can only lower the minimum, making absence harder
// to prove. Never use a missing dictionary key by itself as a negative.
pub(crate) const GAP_CELLS:usize=4096;
pub(crate) fn gap_cell(term:&str)->usize {
    let digest=blake3::hash(term.as_bytes());
    let b=digest.as_bytes();
    usize::from(u16::from_le_bytes([b[0],b[1]])) % GAP_CELLS
}

fn publish(db:&Connection,tape:&mut Tape,opts:&Options,mut gaps:Option<&mut Vec<u8>>)->Result<Value> {
    let max:u32=db.query_row("SELECT coalesce(max(id),0) FROM docs",[],|r|r.get(0))?;
    ensure!((1..=1_000_000).contains(&max),"empty input or excessive document ID");
    let mut lens=vec![0u32;max as usize+1];
    let mut quality=vec![0.0;max as usize+1];
    let mut stats=vec![(0u32,0u32);tape.ids.len()+1];
    tape.visit(db,|id,q,tokens|{
        lens[id as usize]=(tokens.len()-3) as u32;
        quality[id as usize]=q;
        for &t in tokens {
            if t==FIELD || t==0 {continue;}
            let (last,count)=&mut stats[t as usize];
            if *last!=id {*last=id;*count+=1;}
        }
        Ok(())
    })?;
    let model=Corpus::new(lens,quality)?;
    let mut words=tape.ids.iter().filter_map(|(w,&code)| {
        let count=stats[code as usize].1;
        (count>0).then(|| (w.clone(),u64::from(count)))
    }).collect::<Vec<_>>();
    if opts.global_vocab {
        words.sort_unstable_by(|a,b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        words.truncate(opts.terms);
    } else {
        language15::select_for(db,&mut words,opts.terms)?;
    }
    ensure!(!words.is_empty(),"no indexable tokens");
    let mut map=vec![0u32;tape.ids.len()+1];
    for (i,(w,_)) in words.iter().enumerate() {map[tape.ids[w] as usize]=i as u32+1;}
    let mut tail=Vec::new();
    if opts.tail_terms>0 {
        // The extra vocabulary uses independent exact IDs. Give higher DF
        // terms priority and break ties with the actual UTF-8 bytes.
        let mut candidates=tape.ids.iter().filter_map(|(word,&code)| {
            let df=stats[code as usize].1;
            (map[code as usize]==0 && (1..=512).contains(&df) &&
             (word.chars().any(char::is_alphabetic) ||
              (opts.numeric_tail && word.chars().all(char::is_numeric))))
                .then_some((std::cmp::Reverse(df),word,code))
        }).collect::<Vec<_>>();
        if candidates.len()>opts.tail_terms {
            candidates.select_nth_unstable(opts.tail_terms);
            candidates.truncate(opts.tail_terms);
        }
        candidates.sort_unstable_by(|a,b|a.1.cmp(b.1));
        for (std::cmp::Reverse(df),word,code) in candidates {
            map[code as usize]=u32::try_from(words.len()+tail.len()+1)?;
            tail.push((word.to_owned(),u64::from(df)));
        }
    }
    let base_tail=tail.len();
    if opts.script_tail>0 {
        // Keep the ordinary candidates intact. Remaining whole alphabetic
        // terms with non-ASCII letters compete by DF, then character count.
        let mut more=tape.ids.iter().filter_map(|(word,&code)| {
            let df=stats[code as usize].1;
            (map[code as usize]==0 && (1..=512).contains(&df) && !word.is_ascii() &&
             word.chars().all(char::is_alphabetic)).then(||
                (std::cmp::Reverse(df),word.chars().count(),word))
        }).collect::<Vec<_>>();
        if more.len()>opts.script_tail {
            more.select_nth_unstable(opts.script_tail);
            more.truncate(opts.script_tail);
        }
        for (std::cmp::Reverse(df),_,word) in more {tail.push((word.to_owned(),u64::from(df)));}
        tail.sort_unstable_by(|a,b|a.0.cmp(&b.0));
        for (i,(word,_)) in tail.iter().enumerate() {
            map[tape.ids[word] as usize]=u32::try_from(words.len()+i+1)?;
        }
    }
    let script_candidates=tail.len()-base_tail;
    if let Some(table)=gaps.as_deref_mut() {
        table.clear();
        table.resize(GAP_CELLS,129);
        for (word,&code) in &tape.ids {
            if map[code as usize]==0 && word.chars().all(char::is_alphabetic) {
                let cell=gap_cell(word);
                table[cell]=table[cell].min(word.len() as u8);
            }
        }
    }
    drop(stats);
    let mut rare=vec![Vec::<Row>::new();tail.len()];
    let vocabulary=tape.ids.len();
    drop(std::mem::take(&mut tape.ids));

    let mut columns=vec![Vec::<Row>::new();words.len()];
    let mut fields=vec![[Vec::<Row>::new(),Vec::new()];words.len()];
    let mut census=Census{seen:vec![0;1<<20],counts:HashMap::new()};
    let weights=[5u32,25,2];
    tape.visit(db,|id,_,tokens| {
        coordinates(tokens,&map,|code,f| {
            let i=code as usize-1;
            if i>=words.len() {append(&mut rare[i-words.len()],id-1,weights[f]);return;}
            append(&mut columns[i],id-1,weights[f]);
            if f>0 && opts.field_terms>0 {append(&mut fields[i][f-1],id-1,weights[f]);}
        },|gram,_| if opts.phrase_bytes>0 && gram.iter().all(|&x|x as usize<=words.len()) {
            census.record(gram,id)
        });
        Ok(())
    })?;
    let mut pairs=census.winners();
    if !pairs.is_empty() {
        tape.visit(db,|id,_,tokens|{
            coordinates(tokens,&map,|_,_|{},|g,f|{
                if let Some(rows)=pairs.get_mut(&g) {append(rows,id-1,weights[f]);}
            });
            Ok(())
        })?;
    }
    let mut grams=pairs.into_iter().filter(|(_,r)|r.len()>1).collect::<Vec<_>>();
    grams.sort_unstable_by(|(a,x),(b,y)| y.len().cmp(&x.len()).then(a.cmp(b)));
    champions::reset(db)?;
    let gen:i64=db.query_row("SELECT visible FROM sift_mutation WHERE id=1",[],|r|r.get(0))?;
    let mut root=b"SD15".to_vec();
    root.extend(model.encode()?);
    let budget=if opts.supplement_bytes==0 {
        (model.total as usize*560).clamp(256<<10,128<<20)
    } else {opts.supplement_bytes};
    ensure!(root.len()<budget,"increase supplement budget to fit document norms");
    let mut sink=Writer{db,gen,max,group:Vec::new(),block:0,remaining:budget-root.len()};
    sink.put("",&root)?;

    // Charge measured bytes, including names and links. At tight budgets use
    // diminishing returns per byte, reserving room for adjacency and evidence.
    let mut costed=Vec::new();
    let mut potential=0;
    for (i,rows) in columns.iter().enumerate() {
        ensure!(rows.len() as u64==words[i].1,"incorrect document frequency");
        let data=encoded(rows,&model)?;
        let cost=data.len()+words[i].0.len()+17;
        let weight=if words[i].0.is_ascii(){1.0}else{1.35};
        let utility=weight*(rows.len() as f64).sqrt()/cost as f64;
        potential+=cost;
        costed.push((utility,i,data));
    }
    let reserve=(opts.phrase_bytes.min(budget/16)+opts.evidence_bytes.min(budget/10))
        .min(sink.remaining/3);
    if potential>sink.remaining.saturating_sub(reserve) {
        costed.sort_unstable_by(|a,b|b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    }
    let mut phrase_names=Vec::new();
    let mut phrase_docs=BTreeMap::<u32,Vec<usize>>::new();
    let mut core=BTreeMap::<u32,BTreeMap<&str,u64>>::new();
    let mut wants=BTreeMap::<u32,BTreeMap<&str,u64>>::new();
    let (mut included,mut postings)=(0usize,0usize);
    for (_,i,data) in costed {
        let (word,df)=&words[i];
        if !sink.add(word,&data,sink.remaining.saturating_sub(reserve))? {continue;}
        included+=1;
        let rows=&columns[i];
        postings+=rows.len();
        if opts.evidence_bytes>0 {
            let mut candidates=rows.iter().map(|&(d,w)| {
                let norm=1.2*(0.25+0.75*model.lens[d as usize+1] as f64/model.avg);
                (d+1,packed::saturation(w,norm))
            }).collect::<Vec<_>>();
            let cmp=|a:&(u32,f64),b:&(u32,f64)|b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
            let depth=if opts.deep_evidence {80} else {28};
            if candidates.len()>depth {candidates.select_nth_unstable_by(depth,cmp);candidates.truncate(depth);}
            candidates.sort_unstable_by(cmp);
            for (rank,(id,_)) in candidates.into_iter().enumerate() {
                let value=1024*(1+u64::from(df.ilog2()))/(rank as u64+3);
                if opts.layered_evidence && rank<28 {
                    core.entry(id).or_default().insert(word,value);
                }
                wants.entry(id).or_default().insert(word,value);
            }
        }
    }
    ensure!(included>0,"budget too small for a single term");
    drop(columns);
    let term_bytes=budget-sink.remaining-root.len();
    let before=sink.remaining;
    let mut phrases=0usize;
    let cap=opts.phrase_bytes.min(before/2);
    for (g,rows) in grams {
        let remaining=cap-(before-sink.remaining);
        if remaining<30 {break;}
        let parts=g.iter().filter(|&&id|id!=0).map(|&id|words[id as usize-1].0.clone()).collect::<Vec<_>>();
        let name=key(&parts,None).context("invalid phrase")?;
        let data=encoded(&rows,&model)?;
        if sink.add(&name,&data,remaining)? {
            phrases+=1;
            if opts.deep_evidence && opts.evidence_bytes>0 && phrase_names.len()<4096 {
                let idx=phrase_names.len();
                phrase_names.push(parts.join(" "));
                // Phrases have fewer literal body matches than postings.
                // Keep a deeper list and verify the actual spelling later.
                let mut ranked=rows.iter().map(|&(d,w)| {
                    let norm=1.2*(0.25+0.75*model.lens[d as usize+1] as f64/model.avg);
                    (d+1,packed::saturation(w,norm))
                }).collect::<Vec<_>>();
                let cmp=|a:&(u32,f64),b:&(u32,f64)|b.1.total_cmp(&a.1).then(a.0.cmp(&b.0));
                if ranked.len()>512 {ranked.select_nth_unstable_by(512,cmp);ranked.truncate(512);}
                for (id,_) in ranked {
                    wants.entry(id).or_default();
                    phrase_docs.entry(id).or_default().push(idx);
                }
            }
        }
    }
    let phrase_bytes=before-sink.remaining;
    let before=sink.remaining;
    let mut field_count=0usize;
    for f in 0..2 {
        let mut order=(0..words.len()).filter(|&i|!fields[i][f].is_empty()).collect::<Vec<_>>();
        order.sort_unstable_by_key(|&i|(std::cmp::Reverse(fields[i][f].len()),i));
        for &i in order.iter().take(opts.field_terms) {
            let name=format!(":{}{}",f+1,words[i].0);
            let data=encoded(&fields[i][f],&model)?;
            if sink.add(&name,&data,(before/3).saturating_sub(before-sink.remaining))? {field_count+=1;}
        }
    }
    drop(fields);
    let field_bytes=before-sink.remaining;
    let before=sink.remaining;
    let (mut tail_terms,mut tail_postings)=(0,0);
    // Keep an evidence reservation. Each pooled block is independently
    // decodable and charged with its complete directory and checksum cost.
    let reserve=opts.evidence_bytes.min(budget/10);
    for (keys,lists) in tail.chunks(96).zip(rare.chunks(96)) {
        let data=tail_block(keys,lists,&model)?;
        let key=format!("~{}",keys[0].0);
        if sink.add(&key,&data,sink.remaining.saturating_sub(reserve))? {
            tail_terms+=keys.len();
            tail_postings+=lists.iter().map(Vec::len).sum::<usize>();
        }
    }
    // A selected but unwritten key is also a gap. Disable this proof
    // altogether when either posting budget was exhausted.
    if included!=words.len() || tail_terms!=tail.len() {
        if let Some(table)=gaps {table.clear();}
    }
    drop(rare);
    let tail_bytes=before-sink.remaining;
    sink.flush()?;
    let evidence=proofs::from_tape(db,tape,wants,opts.layered_evidence.then_some(core),&phrase_names,&phrase_docs,gen,max as usize,
        sink.remaining.min(opts.evidence_bytes))?;
    let passage_stage=if opts.atlas_passages {save_passages(db,tape,gen)?} else {0};
    let quote_bytes=evidence["payload_bytes"].as_u64().unwrap_or(0) as usize;
    let payload=budget-sink.remaining+quote_bytes;
    ensure!(payload<=budget,"exceeded supplement cap");
    let tape_bytes:i64=tape.db.query_row("SELECT page_size*page_count FROM pragma_page_size(),pragma_page_count()",[],|r|r.get(0))?;
    Ok(json!({"documents":model.total,"universe":max,"tokens":tape.tokens,
        "vocabulary":vocabulary,"selected":words.len(),"terms":included,
        "script_tail_candidates":script_candidates,"layered_evidence":opts.layered_evidence,
        "passage_stage_payload_bytes":passage_stage,"numeric_tail":opts.numeric_tail,"tail_bytes":tail_bytes,"tail_terms":tail_terms,"tail_postings":tail_postings,
        "postings":postings,"term_bytes":term_bytes,"phrases":phrases,"phrase_bytes":phrase_bytes,
        "fields":field_count,"field_bytes":field_bytes,"evidence":evidence,"metadata_bytes":root.len(),
        "payload_bytes":payload,"budget_bytes":budget,"temporary_tape_bytes":tape_bytes,
        "deep_evidence":opts.deep_evidence,"script_quotas":!opts.global_vocab,"reference_store":false}))
}

// Write into an owned, previously absent sibling. Only publish after the
// complete import, column validation, store integrity checks and WAL flush.
struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {if !self.0.as_os_str().is_empty() {let _=fs::remove_dir_all(&self.0);}}
}

pub fn run(dir:&Path,budget:Option<u64>,options:&Options)->Result<Value> {
    run_with_gaps(dir,budget,options,None)
}

pub(crate) fn run_with_gaps(dir:&Path,budget:Option<u64>,options:&Options,
                            gaps:Option<&mut Vec<u8>>)->Result<Value> {
    ensure!((1..=16384).contains(&options.terms) && options.field_terms<=16384,
            "choose 1..16384 words and at most 16384 operands per field");
    ensure!(options.script_tail<=131072,"script tail exceeds 131072 additional words");
    ensure!(options.tail_terms<=65535-options.terms,"head plus tail exceeds 65535 terms");
    ensure!(options.supplement_bytes<=128<<20 && options.phrase_bytes<=64<<20 &&
            options.evidence_bytes<=64<<20,"supplement must fit 128 MiB, each sub-budget 64 MiB");
    ensure!(!options.source.discard_wet,"compile always preserves the input");
    ensure!(!dir.try_exists()?,"compile requires a new output directory");
    let name=dir.file_name().context("missing output name")?.to_string_lossy();
    let parent=dir.parent().context("invalid output directory")?;
    fs::create_dir_all(parent)?;
    let path=parent.join(format!(".{name}.compile-{}",std::process::id()));
    fs::create_dir(&path)?;
    let stage=Stage(path);
    let mut store=Store::open(&stage.0,budget)?;
    store.tape=Some(Tape::new()?);
    let mut report=ingest::import(&mut store,&options.source)?;
    ensure!(matches!(report["stop"].as_str(),Some("complete"|"limit")) &&
            report["full"].as_u64().unwrap_or(0)==0,"incomplete import");
    let mut tape=store.tape.take().context("missing compiler tape")?;
    tape.db.execute_batch("COMMIT")?;
    store.pack()?;
    let tx=store.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut compiled=publish(&tx,&mut tape,options,gaps)?;
    let before=store::used(&tx)?;
    tx.commit()?;
    drop(tape);
    if options.vacuum {store.db.execute_batch("VACUUM")?;}
    let live=store::used(&store.db)?;
    ensure!(live<=store.budget*9/10,"compiled output exceeds the storage reserve");
    compiled["before_vacuum_bytes"]=json!(before);
    store.check()?;
    store.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    compiled["live_bytes"]=json!(live);
    report["compiler"]=compiled;
    drop(store);
    ensure!(!dir.try_exists()?,"output appeared during compilation");
    fs::rename(&stage.0,dir)?;
    // The staging path no longer exists after successful publication.
    let mut stage=stage;
    stage.0.clear();
    Ok(report)
}
