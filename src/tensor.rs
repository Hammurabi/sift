//! Immutable companion to the mutable SQLite index. The vocabulary and
//! grouped document representations are sufficient to rebuild every posting.
//! Search materializes the transposed term lists once per opened snapshot.
//! A separate directory prevents a live delete from leaving a served copy.
use crate::{columns, geometry, store::{self, Document, Store}, tensor_order as body,
            tensor_score as score};
use anyhow::{ensure, Context, Result};
use clap::Subcommand;
use crate::tensor_pairs::Pairs;

#[path = "factors15.rs"]
mod factors;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8] = b"SIFT-TENSOR\x01";
const NAME: &str = "tensor.sft";
const GROUP: usize = 16;
const MAX_INPUT: usize = 256 << 20;
const MAX_FRAME: usize = 192 << 20;
const MAX_ROWS: usize = 250_000;
const MAX_WORDS: usize = 20_000_000;
const MAX_VOCAB: usize = 2_000_000;
const MAX_FILE: usize = 768 << 20;

#[derive(Subcommand)]
pub enum Command {
    /// Build once from a JSONL file or a directory with a complete SIFT store.
    Build {
        source: PathBuf,
        /// Skip this many rows in an existing store, in stable ID order.
        #[arg(long,default_value_t=0)]
        source_offset: u32,
        /// Limit the number of source store rows. Zero takes all remaining.
        #[arg(long,default_value_t=0)]
        source_count: u32,
        /// Low position bits 0..6. Use 255 for codec competition.
        #[arg(long,default_value_t=0)]
        bits: u8,
        /// Maximum hot contributions per word before global allocation.
        #[arg(long,default_value_t=32)]
        keep: usize,
        /// Additional global cap on the number of hot entries. Zero disables it.
        #[arg(long,default_value_t=0)]
        hot_entries: usize,
        /// Budget in bytes for optional conservative ordered-pair masks.
        #[arg(long,default_value_t=0)]
        pair_bytes: usize,
        /// Number of placement proposals. Zero preserves source order.
        #[arg(long,default_value_t=0)]
        steps: usize,
        /// Use log(1 + ratio) in place of SIFT's usual IDF formula.
        #[arg(long)]
        lucene_idf: bool,
        /// Trial a v2 snapshot that regenerates the dictionary and positions on open.
        /// Keep it only if the total bytes, including ordinals and checksums, fall.
        #[arg(long)]
        factor_trial: bool,
    },
    /// Body-only OR retrieval. Use --phrase for exact token adjacency.
    Search {
        query: String,
        #[arg(long,default_value_t=10)]
        limit: usize,
        #[arg(long,conflicts_with="hot_only")]
        phrase: bool,
        /// Skip refinement. Returned scores can omit evidence.
        #[arg(long)]
        hot_only: bool,
        /// Test rounded 2, 4, 6, 8, 12 or 16 bit contributions in hot-only mode.
        #[arg(long,requires="hot_only")]
        score_bits: Option<u8>,
        /// Return the original body of every hit.
        #[arg(long)]
        text: bool,
    },
    /// Compare approximate vs exact lists for UTF-8 queries, one per line.
    Audit {
        queries: PathBuf,
        /// Include ranked ordinals for independent relevance evaluation.
        #[arg(long)]
        include_ids: bool,
        #[arg(long)]
        score_bits: Option<u8>,
    },
    /// Reconstruct and retokenize every document and validate every score.
    Check,
    /// Return a complete paragraph or page by its zero-based input ordinal.
    Read { id: usize },
}

fn put(out:&mut Vec<u8>, mut x:usize) {
    while x >= 128 { out.push((x as u8)|128); x >>= 7; }
    out.push(x as u8);
}
fn frame(out:&mut Vec<u8>, data:&[u8]) {
    put(out, data.len());
    out.extend_from_slice(data);
}

struct Cursor<'a>(&'a [u8]);
impl<'a> Cursor<'a> {
    fn take(&mut self, n:usize)->Result<&'a [u8]> {
        ensure!(n <= self.0.len(),"truncated tensor frame");
        let (a,b)=self.0.split_at(n);
        self.0=b;
        Ok(a)
    }
    fn num(&mut self, limit:usize)->Result<usize> {
        let mut x=0u64;
        for shift in (0..35).step_by(7) {
            let b=self.take(1)?[0];
            x |= u64::from(b & 127) << shift;
            if b<128 {
                ensure!(x<=limit as u64,"tensor value exceeds bound");
                return Ok(x as usize)
            }
        }
        anyhow::bail!("oversized tensor integer")
    }
    fn frame(&mut self)->Result<&'a [u8]> {
        let n=self.num(MAX_FRAME)?;
        self.take(n)
    }
    fn string(&mut self)->Result<String> {
        Ok(std::str::from_utf8(self.frame()?)?.to_owned())
    }
    fn end(&self)->Result<()> {
        ensure!(self.0.is_empty(),"trailing tensor data");
        Ok(())
    }
}

fn compress(data:&[u8])->Result<Vec<u8>> {
    ensure!(data.len()<=MAX_FRAME,"tensor frame too large");
    let mut out=Vec::new();
    put(&mut out,data.len());
    frame(&mut out,&zstd::bulk::compress(data,6)?);
    Ok(out)
}

fn inflate(cursor:&mut Cursor<'_>)->Result<Vec<u8>> {
    let len=cursor.num(MAX_FRAME)?;
    let raw=zstd::bulk::decompress(cursor.frame()?,len)?;
    ensure!(raw.len()==len,"invalid tensor frame length");
    Ok(raw)
}

#[derive(Default)]
struct Input {
    rows:Vec<Document>,
    urls:HashSet<String>,
    bytes:usize,
}
impl Input {
    fn push(&mut self, mut d:Document)->Result<()> {
        d.url=store::canonical_url(&d.url)?;
        ensure!(self.urls.insert(d.url.clone()),"duplicate canonical URL");
        ensure!(d.title.len()<=8192 && d.text.len()<=2<<20,"tensor field too long");
        self.bytes+=d.title.len()+d.url.len()+d.text.len();
        ensure!(self.bytes<=MAX_INPUT && self.rows.len()<MAX_ROWS,"split this corpus into smaller snapshots");
        self.rows.push(Document{url:d.url,title:d.title,text:d.text,..Default::default()});
        Ok(())
    }
    fn read(source:&Path,offset:u32,count:u32)->Result<Self> {
        let mut data=Self::default();
        if source.is_dir() {
            let store=Store::reader(source)?;
            let tx=store.db.unchecked_transaction()?;
            let mut reader=columns::Reader::default();
            let sql=store::urls::expand(&tx,"SELECT d.id,d.url,d.body,d.title,d.digest FROM docs d ORDER BY d.id LIMIT ?1 OFFSET ?2")?;
            let mut stmt=tx.prepare(&sql)?;
            let limit=if count==0 {-1i64} else {i64::from(count)};
            let mut rows=stmt.query([limit,i64::from(offset)])?;
            while let Some(row)=rows.next()? {
                let url:String=row.get(1)?;
                let (title,text)=reader.decode(&tx,row.get(0)?,row.get_ref(2)?.as_blob()?,
                                               row.get_ref(3)?.as_str()?,&url)?;
                let mut h=blake3::Hasher::new();
                for word in text.split_whitespace() {
                    h.update(word.as_bytes());
                    h.update(&[0]);
                }
                ensure!(row.get_ref(4)?.as_blob()?==h.finalize().as_bytes(),
                        "incomplete source text at document {}. Rebuild from original JSONL",row.get::<_,i64>(0)?);
                data.push(Document {url,title,text,..Default::default()})?;
            }
        } else {
            ensure!(offset==0 && count==0,"source ranges require a SIFT store");
            let mut file=BufReader::new(File::open(source)?);
            let mut buf=Vec::new();
            loop {
                buf.clear();
                if (&mut file).take(16<<20).read_until(b'\n',&mut buf)?==0 {break}
                ensure!(buf.len()<16<<20,"oversized input line");
                if buf.iter().all(u8::is_ascii_whitespace) {continue}
                let doc=serde_json::from_slice(&buf).context("invalid tensor JSONL row")?;
                data.push(doc)?;
            }
        }
        ensure!(!data.rows.is_empty(),"empty tensor corpus");
        Ok(data)
    }
}

// Store one prefix length and a suffix per term. UTF-8 prefixes may end
// midway through a scalar; they are interpreted as bytes until recombined.
fn lexicon(vocab:&[String])->Result<Vec<u8>> {
    let mut stream=Vec::new();
    let mut prev:&[u8]=&[];
    for term in vocab {
        let same=prev.iter().zip(term.as_bytes()).take_while(|(a,b)|a==b).count();
        put(&mut stream,same);
        frame(&mut stream,&term.as_bytes()[same..]);
        prev=term.as_bytes();
    }
    compress(&stream)
}

fn read_vocab(raw:&[u8], count:usize)->Result<Vec<String>> {
    let mut src=Cursor(raw);
    let mut out=Vec::<String>::new();
    let mut bytes=0;
    for _ in 0..count {
        let prev=out.last().map(String::as_bytes).unwrap_or_default();
        let same=src.num(prev.len())?;
        let suffix=src.frame()?;
        bytes+=same+suffix.len();
        ensure!(bytes<=MAX_INPUT*2,"vocabulary too large");
        let word=String::from_utf8([&prev[..same],suffix].concat())?;
        ensure!(!word.is_empty() && word.as_bytes()>prev,"unordered term dictionary");
        out.push(word);
    }
    src.end()?;
    Ok(out)
}

// Compare complete compressed page groups, including the ordinal map.
// A losing layout cannot change externally visible document identity.
fn grouped(rows:&[Vec<u8>], order:&[usize])->Result<Vec<u8>> {
    let moved=order.iter().copied().ne(0..rows.len());
    let mut bytes=vec![moved as u8];
    if moved {
        let mut map=Vec::new();
        for &d in order { put(&mut map,d); }
        bytes.extend(compress(&map)?);
    }
    for ids in order.chunks(GROUP) {
        let mut data=Vec::new();
        for &id in ids { frame(&mut data,&rows[id]); }
        bytes.extend(compress(&data)?);
    }
    Ok(bytes)
}

fn build(dir:&Path, source:&Path,offset:u32,count:u32,bits:u8, keep:usize,budget:usize,pair_bytes:usize,steps:usize,lucene:bool,factor_trial:bool)->Result<Value> {
    ensure!(bits<=6 || bits==255,"bits must be 0..6 or 255");
    ensure!((1..=5000).contains(&keep) && budget<=MAX_WORDS && steps<=32_768,
            "keep must be 1..5000, hot entries <=20M, steps <=32768");
    ensure!(!dir.join("sift.sqlite3").exists() && !dir.join(NAME).exists(),
            "choose a separate new tensor directory");
    ensure!(pair_bytes<=2_621_440,"pair filter budget exceeds 2.5 MiB");
    let input=Input::read(source,offset,count)?;
    let n=input.rows.len();
    let mut dict=HashMap::<String,u32>::new();
    let mut rows=Vec::with_capacity(n);
    let mut tokens=0;
    for doc in &input.rows {
        let mut row=Vec::new();
        for word in body::words(&doc.text) {
            let next=dict.len() as u32;
            row.push(*dict.entry(word).or_insert(next));
        }
        tokens+=row.len();
        ensure!(tokens<=MAX_WORDS && dict.len()<=MAX_VOCAB,"split this tensor corpus");
        rows.push(row);
    }
    let mut vocab:Vec<_>=dict.keys().cloned().collect();
    vocab.sort_unstable();
    let mut remap=vec![0;vocab.len()];
    for (i,key) in vocab.iter().enumerate() {remap[dict[key] as usize]=i as u32;}
    drop(dict);
    let mut modes=[0usize;8];
    let mut row_modes=Vec::with_capacity(n);
    let mut encoded=Vec::new();
    for (ids,d) in rows.iter_mut().zip(&input.rows) {
        for t in ids.iter_mut() { *t=remap[*t as usize]; }
        let blob=body::encode(&d.text,ids,bits)?;
        ensure!(body::decode(&blob,&vocab)?==d.text,"display roundtrip failed");
        *modes.get_mut(*blob.first().context("missing mode")? as usize).context("invalid mode")?+=1;
        row_modes.push(blob[0]);
        let mut row=Vec::new();
        frame(&mut row,d.url.as_bytes());
        frame(&mut row,d.title.as_bytes());
        frame(&mut row,&blob);
        encoded.push(row);
    }
    let mut bytes=MAGIC.to_vec();
    for value in [n,vocab.len(),keep,budget,lucene as usize] {put(&mut bytes,value);}
    let header=bytes.len();
    let lex=lexicon(&vocab)?;
    bytes.extend_from_slice(&lex);
    let identity:Vec<_>=(0..n).collect();
    let mut selected=grouped(&encoded,&identity)?;
    let original=selected.len();
    let mut proposed=None;
    let mut clustered=None;
    let mut method="source";
    let mut order_used=None;
    if steps>0 && n>GROUP {
        let order=geometry::order_for_blocks(&rows,steps,GROUP);
        let mut validate=order.clone();
        validate.sort_unstable();
        ensure!(validate==identity,"invalid geometry permutation");
        let alt=grouped(&encoded,&order)?;
        proposed=Some(alt.len());
        if alt.len()<selected.len() {selected=alt;method="geometry";order_used=Some(order);}
        let order=geometry::clustered(&rows,GROUP);
        let mut validate=order.clone();
        validate.sort_unstable();
        ensure!(validate==identity,"invalid clustered permutation");
        let alt=grouped(&encoded,&order)?;
        clustered=Some(alt.len());
        if alt.len()<selected.len() {selected=alt;method="clustered";order_used=Some(order);}
    }
    bytes.extend_from_slice(&selected);
    if pair_bytes>0 {
        let mut pairs=Pairs::new();
        for (d,row) in rows.iter().enumerate() {pairs.observe(d as u32,row);}
        pairs.finish(pair_bytes);
        let filter=pairs.save();
        if !filter.is_empty() {
            bytes.extend_from_slice(b"PAIR");
            frame(&mut bytes,&filter);
        }
    }
    drop(rows);
    let legacy_bytes=bytes.len()+32;
    let mut factor_trial_bytes=None;
    let mut factor_selected=false;
    let (mut factor_reused_bytes,mut shared_groups)=(0,0);
    if factor_trial {
        let order=order_used.as_deref().unwrap_or(&identity);
        let (trial,reused,groups)=factors::encode(&input,order,&row_modes,&vocab,&encoded)?;
        factor_reused_bytes=reused;
        shared_groups=groups;
        let size=legacy_bytes-lex.len()-selected.len()+trial.len();
        factor_trial_bytes=Some(size);
        if size<legacy_bytes {
            let trailer=bytes.split_off(header+lex.len()+selected.len());
            bytes.truncate(header);
            bytes[..MAGIC.len()].copy_from_slice(factors::MAGIC);
            bytes.extend(trial);
            bytes.extend(trailer);
            ensure!(bytes.len()+32==size,"factor trial size mismatch");
            factor_selected=true;
        }
    }
    drop(selected);
    drop(encoded);
    drop(vocab);
    bytes.extend_from_slice(blake3::hash(&bytes).as_bytes());
    ensure!(bytes.len()<=MAX_FILE,"snapshot too large");
    let ix=Snapshot::parse(&bytes)?;
    let stats=ix.stats();
    for (id,doc) in input.rows.iter().enumerate() {
        let row=&ix.rows[id];
        ensure!(row.url==doc.url && row.title==doc.title && body::decode(&row.blob,&ix.vocab)?==doc.text,
                "immutable snapshot verification failed");
    }
    fs::create_dir_all(dir)?;
    let temp=dir.join(format!(".tensor-{}-{}.tmp",std::process::id(),store::now()));
    let mut file=OpenOptions::new().write(true).create_new(true).open(&temp)?;
    let publish=(|| -> Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        // Link rather than overwrite if a concurrent builder won the race.
        fs::hard_link(&temp,dir.join(NAME))?;
        Ok(())
    })();
    let _=fs::remove_file(temp);
    publish?;
    Ok(json!({"snapshot":stats,"bytes":bytes.len(),"bytes_per_document":bytes.len() as f64/n as f64,
           "source_bytes":input.bytes,"lexicon_bytes":lex.len(),"position_codecs":modes,
           "source_order_bytes":original,"proposed_order_bytes":proposed,
           "clustered_order_bytes":clustered,"layout_method":method,
           "geometry_selected":method=="geometry","verified_bodies":n,"legacy_bytes":legacy_bytes,
           "factor_selected":factor_selected,"factor_trial_bytes":factor_trial_bytes,
           "factor_layout_method":if factor_trial {Some(method)} else {None},
           "factor_reused_bytes":factor_reused_bytes,"factor_shared_groups":shared_groups,
           "factor_saved_bytes":legacy_bytes-bytes.len(),"stored_lexicon_bytes":if factor_selected {0} else {lex.len()}}))
}

struct Page {
    url:String,
    title:String,
    blob:Vec<u8>,
}
/// Immutable snapshot that can be shared across local searches. Opening reads
/// the complete file and materializes posting data. Reuse this handle.
pub struct Snapshot {
    vocab:Vec<String>,
    rows:Vec<Page>,
    lists:Vec<Vec<u8>>,
    lengths:Vec<usize>,
    dfs:Vec<usize>,
    keep:usize,
    hot:usize,
    lucene:bool,
    pairs:Pairs,
    generation:String,
}

fn contribution(n:usize,df:usize,avg:f64,len:usize,tf:u32,lucene:bool)->f64 {
    let r=((n-df) as f64+0.5)/(df as f64+0.5);
    let idf=if lucene {r.ln_1p()} else if r>1.0 {r.ln()} else {1e-6};
    let penalty=1.2*(0.25+0.75*len as f64/avg);
    idf*(2.2*tf as f64/(tf as f64+penalty))
}

// Maximize the sum of retained nonnegative contributions subject to both
// per-list and global entry caps. Deterministic ties prefer smaller term IDs.
// A count budget is intentionally separate from measured serialized bytes.
fn allocate(postings:&mut [Vec<(u32,f64)>], keep:usize, limit:usize)->Vec<usize> {
    let mut quotas:Vec<_>=postings.iter().map(|list|list.len().min(keep)).collect();
    if limit==0 || quotas.iter().sum::<usize>()<=limit {return quotas}
    let mut candidates=Vec::new();
    for (t,list) in postings.iter_mut().enumerate() {
        list.sort_unstable_by(|a,b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        candidates.extend(list.iter().take(keep).map(|p|(p.1,t)));
    }
    candidates.select_nth_unstable_by(limit,|a,b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    quotas.fill(0);
    for (_,t) in &candidates[..limit] {quotas[*t]+=1;}
    quotas
}

impl Snapshot {
    fn legacy(cursor:&mut Cursor<'_>,n:usize,terms:usize)->Result<(Vec<String>,Vec<Page>)> {
        let vocab=read_vocab(&inflate(cursor)?,terms)?;
        let mut ids:Vec<_>=(0..n).collect();
        if cursor.num(1)?!=0 {
            let raw=inflate(cursor)?;
            let mut perm=Cursor(&raw);
            let mut used=vec![false;n];
            for id in &mut ids {
                *id=perm.num(n-1)?;
                ensure!(!used[*id],"duplicate ordinal");
                used[*id]=true;
            }
            perm.end()?;
        }
        let mut rows:Vec<Option<Page>>=(0..n).map(|_|None).collect();
        let mut decompressed=0;
        for group in ids.chunks(GROUP) {
            let raw=inflate(cursor)?;
            decompressed+=raw.len();
            ensure!(decompressed<=MAX_FILE,"oversized tensor payload");
            let mut docs=Cursor(&raw);
            for &d in group {
                let mut src=Cursor(docs.frame()?);
                let page=Page{url:src.string()?,title:src.string()?,blob:src.frame()?.to_owned()};
                src.end()?;
                rows[d]=Some(page);
            }
            docs.end()?;
        }
        let rows=rows.into_iter().collect::<Option<Vec<_>>>().context("missing ordinal")?;
        Ok((vocab,rows))
    }

    fn parse(bytes:&[u8])->Result<Self> {
        ensure!((MAGIC.len()+32..=MAX_FILE).contains(&bytes.len()),"invalid tensor file size");
        let (payload,checksum)=bytes.split_at(bytes.len()-32);
        let hash=blake3::hash(payload);
        ensure!(hash.as_bytes()==checksum,"snapshot checksum mismatch");
        let mut cursor=Cursor(payload);
        let magic=cursor.take(MAGIC.len())?;
        ensure!(magic==MAGIC || magic==factors::MAGIC,"unknown tensor version");
        let n=cursor.num(MAX_ROWS)?;
        let terms=cursor.num(MAX_VOCAB)?;
        let keep=cursor.num(5000)?;
        let budget=cursor.num(MAX_WORDS)?;
        let lucene=cursor.num(1)?!=0;
        ensure!(n!=0 && keep!=0,"empty tensor header");
        let (vocab,rows)=if magic==factors::MAGIC {
            factors::read(&mut cursor,n,terms)?
        } else {
            Self::legacy(&mut cursor,n,terms)?
        };
        let mut lengths=vec![0;n];
        let mut postings=vec![Vec::<(u32,f64)>::new();terms];
        let mut total=0usize;
        for (d,page) in rows.iter().enumerate() {
            for (id,tf) in body::counts(&page.blob)? {
                let list=postings.get_mut(id as usize).context("out-of-range term")?;
                list.push((d as u32,tf as f64));
                lengths[d]+=tf as usize;
                total+=tf as usize;
                ensure!(total<=MAX_WORDS,"tensor token count exceeded");
            }
        }
        let pairs=if cursor.0.is_empty() {Pairs::new()} else {
            ensure!(cursor.take(4)?==b"PAIR","unknown tensor extension");
            Pairs::load(cursor.frame()?)?
        };
        cursor.end()?;
        let avg=total as f64/n as f64;
        let dfs:Vec<_>=postings.iter().map(Vec::len).collect();
        for list in &mut postings {
            let df=list.len();
            ensure!(df>0,"empty term posting");
            for (id,value) in list {
                *value=contribution(n,df,avg,lengths[*id as usize],*value as u32,lucene);
            }
        }
        let quotas=allocate(&mut postings,keep,budget);
        let lists=postings.into_iter().zip(&quotas).map(|(list,&count)|
            score::encode(n,&list,count)).collect::<Result<Vec<_>>>()?;
        Ok(Self{vocab,rows,lengths,dfs,pairs,keep,hot:quotas.iter().sum(),lists,lucene,
                generation:hash.to_hex().to_string()})
    }
    /// Verify the outer checksum and construct a queryable snapshot.
    pub fn open(dir:&Path)->Result<Self> {
        let file=File::open(dir.join(NAME))?;
        ensure!(file.metadata()?.len()<=MAX_FILE as u64,"oversized tensor file");
        let mut bytes=Vec::new();
        file.take(MAX_FILE as u64+1).read_to_end(&mut bytes)?;
        Self::parse(&bytes)
    }
    /// Report counts and encoded score payload in memory.
    pub fn stats(&self)->Value {
        json!({"documents":self.rows.len(),"terms":self.vocab.len(),"tokens":self.lengths.iter().sum::<usize>(),
               "pair_bytes":self.pairs.bytes(),"postings":self.dfs.iter().sum::<usize>(),"hot_postings":self.hot,"keep":self.keep,
               "lucene_idf":self.lucene,"resident_score_bytes":self.lists.iter().map(Vec::len).sum::<usize>(),
               "generation":self.generation})
    }
    /// Look up a zero-based ordinal. Set text to include the original body.
    pub fn row(&self,id:usize,text:bool)->Result<Value> {
        let row=self.rows.get(id).context("document outside index")?;
        let mut data=json!({"id":id,"url":row.url,"title":row.title,"length":self.lengths[id]});
        if text {data["text"]=json!(body::decode(&row.blob,&self.vocab)?);}
        Ok(data)
    }
    fn terms(&self,q:&str,phrase:bool)->Result<Vec<u32>> {
        ensure!(q.len()<=4096,"query too long");
        let words=body::words(q);
        ensure!(!words.is_empty() && words.len()<=64,"expected 1..64 query tokens");
        let mut ids=Vec::new();
        for term in words {
            match self.vocab.binary_search(&term) {
                Ok(t)=>ids.push(t as u32),
                Err(_) if phrase=>return Ok(Vec::new()),
                _=>{}
            }
        }
        Ok(ids)
    }
    fn rank(&self,ids:&[u32],k:usize,exact:bool,bits:Option<u8>)->Result<score::Outcome> {
        let unique:BTreeSet<_>=ids.iter().copied().collect();
        let terms:Vec<_>=unique.iter().map(|&id| self.lists[id as usize].as_slice()).collect();
        if let Some(b)=bits {
            ensure!(!exact,"score rounding requires approximate retrieval");
            return score::search_quantized(self.rows.len(),&terms,k,b)
        }
        score::search(self.rows.len(),&terms,k,exact)
    }
    /// Search the body. Set hot to skip exact score refinement. Score rounding requires hot mode.
    pub fn search(&self,q:&str,k:usize,phrase:bool,hot:bool,bits:Option<u8>,text:bool)->Result<Value> {
        ensure!((1..=1000).contains(&k) && (!hot || !phrase),"invalid retrieval options");
        let ids=self.terms(q,phrase)?;
        let outcome=self.rank(&ids,if phrase {self.rows.len()} else {k},!hot,bits)?;
        let mut results=Vec::new();
        let mut returned=0usize;
        let mut rejected=0;
        for (d,s) in outcome.hits {
            let i=d as usize;
            if phrase && !self.pairs.possible(d,&ids) {rejected+=1; continue}
            if phrase && !body::phrase(&self.rows[i].blob,&ids)? {continue}
            let mut row=self.row(i,text)?;
            returned+=row["text"].as_str().map_or(0,str::len);
            ensure!(returned<=32<<20,"reduce result count or omit --text");
            row["score"]=json!(s);
            results.push(row);
            if results.len()==k {break}
        }
        Ok(json!({"results":results,"pair_rejections":rejected,"exact":!hot,
                  "hot_membership_certified":if phrase {None} else {Some(outcome.certified)},
                  "cold_scores_decoded":outcome.restored,"generation":self.generation}))
    }
    /// Reconstruct each page and independently verify term counts, pair filters and score order.
    pub fn check(&self)->Result<Value> {
        let mut lists=vec![Vec::new();self.vocab.len()];
        let n=self.rows.len();
        let avg=self.lengths.iter().sum::<usize>() as f64/n as f64;
        for (d,page) in self.rows.iter().enumerate() {
            let text=body::decode(&page.blob,&self.vocab)?;
            let mut bag=BTreeMap::<u32,u32>::new();
            let mut last=None;
            for w in body::words(&text) {
                let id=self.vocab.binary_search(&w).map_err(|_|anyhow::anyhow!("unknown decoded term"))?;
                if let Some(previous)=last {
                    ensure!(self.pairs.possible(d as u32,&[previous,id as u32]),"false pair rejection");
                }
                last=Some(id as u32);
                *bag.entry(id as u32).or_default()+=1;
            }
            ensure!(body::counts(&page.blob)?==bag.iter().map(|(&t,&c)|(t,c)).collect::<Vec<_>>(),
                    "frequency mismatch");
            for (t,tf) in bag {
                let id=t as usize;
                lists[id].push((d as u32,contribution(n,self.dfs[id],avg,self.lengths[d],tf,self.lucene)));
            }
        }
        for (i,mut list) in lists.into_iter().enumerate() {
            list.sort_unstable_by(|a,b|b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            ensure!(self.rank(&[i as u32],n,true,None)?.hits==list,"score mismatch at term {}",i);
        }
        Ok(json!({"integrity":"ok","snapshot":self.stats()}))
    }

    fn audit(&self,path:&Path,bits:Option<u8>,include:bool)->Result<Value> {
        let file=File::open(path)?;
        ensure!(file.metadata()?.len()<=8<<20,"query file too large");
        let depths=[10,25,50,100,500,1000];
        let mut common=[0usize;6];
        let mut refs=0;
        let mut certified=0;
        let mut exact_orders=0;
        let mut cold=0;
        let mut count=0;
        let mut total_terms=0;
        let mut sample=Vec::new();
        let mut ranked=Vec::new();
        for line in BufReader::new(file).lines() {
            let q=line?;
            if q.trim().is_empty(){continue}
            let ids=self.terms(&q,false)?;
            let reference=self.rank(&ids,10,true,None)?;
            let hot=self.rank(&ids,1000,false,bits)?;
            let first=self.rank(&ids,10,false,bits)?;
            let ten:Vec<_>=reference.hits.iter().map(|p|p.0).collect();
            let matches=depths.map(|r|hot.hits.iter().take(r).filter(|p|ten.contains(&p.0)).count());
            for (all,m) in common.iter_mut().zip(matches) {*all+=m;}
            refs+=ten.len();
            certified+=usize::from(first.certified);
            exact_orders+=usize::from(first.hits.iter().map(|p|p.0).eq(ten.iter().copied()));
            cold+=reference.restored;
            total_terms+=ids.into_iter().collect::<BTreeSet<_>>().iter().map(|&i|self.dfs[i as usize]).sum::<usize>();
            if first.certified {ensure!(matches[0]==ten.len(),"false certificate");}
            if count<100 {
                sample.push(json!({"row":count,"reference":ten.len(),"shared":matches,
                    "certified":first.certified,"cold_scores_decoded":reference.restored}));
            }
            if include {
                ensure!(count<50_000,"too many queries for --include-ids");
                ranked.push((ten,first.hits.iter().map(|p|p.0).collect::<Vec<_>>()));
            }
            count+=1;
        }
        ensure!(count>0,"empty query file");
        Ok(json!({"queries":count,"reference_hits":refs,"depths":depths,"hot_shared":common,
            "ordered_top10_equal":exact_orders,"certified_sets":certified,"score_bits":bits,
            "exact_cold_scores_decoded":cold,"full_query_postings":total_terms,
            "snapshot":self.stats(),"first_100":sample,"ranked_ids":ranked}))
    }
}

pub fn run(dir:&Path,command:&Command)->Result<Value> {
    match command {
        Command::Build{source,source_offset,source_count,bits,keep,hot_entries,pair_bytes,steps,lucene_idf,factor_trial}=>
            build(dir,source,*source_offset,*source_count,*bits,*keep,*hot_entries,*pair_bytes,*steps,*lucene_idf,*factor_trial),
        Command::Read{id}=>Snapshot::open(dir)?.row(*id,true),
        Command::Check=>Snapshot::open(dir)?.check(),
        Command::Search{query,limit,phrase,hot_only,score_bits,text}=>
            Snapshot::open(dir)?.search(query,*limit,*phrase,*hot_only,*score_bits,*text),
        Command::Audit{queries,score_bits,include_ids}=>Snapshot::open(dir)?.audit(queries,*score_bits,*include_ids),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lexical_prefixes_and_budget_ties() -> Result<()> {
        let terms = vec!["a".to_string(),"ب".to_string(),"ت".to_string(),"雪".to_string()];
        let data = lexicon(&terms)?;
        let mut src = Cursor(&data);
        assert_eq!(read_vocab(&inflate(&mut src)?, terms.len())?,terms);
        src.end()?;
        let mut postings=vec![vec![(0,1.0),(1,3.0)],vec![(0,3.0),(1,2.0)]];
        assert_eq!(allocate(&mut postings,2,1),[1,0]);
        assert_eq!(allocate(&mut postings,2,3),[1,2]);
        assert_eq!(allocate(&mut postings,1,0),[1,1]);
        Ok(())
    }

    #[test]
    fn invalid_lengths_rejected_before_decode() {
        assert!(Cursor(&[0x80;5]).num(100).is_err());
        assert!(Cursor(&[7,1,2,3]).frame().is_err());
        assert!(read_vocab(&[1,1,65],1).is_err());
        assert!(Snapshot::parse(&[0;32]).is_err());
    }
}
