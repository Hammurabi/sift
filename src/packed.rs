//! Immutable, positional inverted segments backed by the same WAL as documents.
//! No content is reconstructed from snippets. The authoritative input for a
//! rollover is FTS5's term/column/token-offset stream. All readers see either
//! that stream or its compact replacement, never a half-published generation.
use crate::{lexicon, routing, sharing, matcher::{self, Atom, Expr}, posting::{self, Posting}};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, params_from_iter, types::Value as Sql, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{cell::RefCell, cmp::Ordering, collections::{BTreeMap, BinaryHeap}, rc::Rc, time::Instant};

#[path = "unified.rs"]
mod unified;
#[path = "pruning.rs"]
mod pruning;
#[path = "bigrams.rs"]
mod bigrams;
pub(crate) use bigrams::frequent_pairs;
#[path = "overlay.rs"]
mod overlay;
use overlay::Overlay;

const MAX_DOCS: usize = 65_536;
const MAX_TOKENS: u64 = 4 * 1024 * 1024;
const AUTO_DOCS: i64 = 16_384;
const AUTO_ESTIMATE: i64 = 32 * 1024 * 1024;
const CHECKSUM: usize = 16;

pub(crate) fn active(db: &Connection) -> Result<bool> {
    // v1/v2 and standalone FTS fixtures have no segment tables.
    if !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name='packed_segments' AND type='table'")?.exists([])? {
        return Ok(false);
    }
    Ok(db.prepare_cached("SELECT 1 FROM packed_segments LIMIT 1")?.exists([])?
        || crate::atlas_feed::unified(db)?)
}

pub(crate) fn stats(db: &Connection) -> Result<Value> {
    if !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name='packed_state'")?.exists([])? {
        return Ok(json!({"format":"fts5"}));
    }
    let (pending,stale): (i64,i64) = db.prepare_cached(
        "SELECT pending,stale FROM packed_state WHERE id=1")?.query_row([], |r| Ok((r.get(0)?,r.get(1)?)))?;
    let (segments,slots,blocks,bytes):(i64,i64,i64,i64) = db.prepare_cached(
        "SELECT count(*),coalesce(sum(slots),0),coalesce(sum(blocks),0),coalesce(sum(bytes),0)
         FROM packed_segments")?.query_row([],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    let mut out=json!({"format":"positional-v1","segments":segments,"packed_documents":slots-stale,
        "pending_documents":pending,"stale_documents":stale,"blocks":blocks,
        "packed_payload_bytes":bytes});
    if db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name='packed_cost' AND type='table'")?.exists([])? {
        let [built,filters,shared,chunks,placements,reused]:[i64;6]=db.prepare_cached(
            "SELECT count(*),coalesce(sum(filters),0),coalesce(sum(shared),0),coalesce(sum(chunks),0),
             coalesce(sum(placements),0),coalesce(sum(reused),0) FROM packed_cost")?
            .query_row([], |r|Ok([r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?]))?;
        let current=db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name='sift_epoch'")?.exists([])?;
        out["format"]=json!(if current {"positional-v3"} else {"positional-v2"});
        out["legacy_segments"]=json!(segments-built);
        out["routing_bytes"]=json!(filters);
        out["shared_bytes"]=json!(shared);
        out["shared_chunks"]=json!(chunks);
        out["placements"]=json!(placements);
        out["reused_tokens"]=json!(reused);
        out["packed_payload_bytes"]=json!(bytes+filters+shared);
    }
    let (tape_bytes,frames,references)=sharing::forward::stats(db)?;
    if references>0 {
        out["forward_bytes"]=json!(tape_bytes);
        out["forward_frames"]=json!(frames);
        out["forward_references"]=json!(references);
        out["packed_payload_bytes"]=json!(out["packed_payload_bytes"].as_i64().unwrap_or(0)+tape_bytes);
    }
    if crate::atlas_feed::unified(db)? {
        // The compressed source itself is searchable from commit. Report
        // Atlas publication lag separately from the positional FTS tail.
        let n:i64 = db.prepare_cached(
            "SELECT n_full+n_passage+n_compact FROM live_counts WHERE id=1")?
            .query_row([],|r|r.get(0))?;
        out["format"]=json!("atlas-unified-v1");
        out["packed_documents"]=json!(n);
    }
    out["segment_cache"]=crate::segments::stats();
    Ok(out)
}

// A pinned read-only transaction can use the store/layout key. On legacy
// stores or writable connections keep checking the actual bytes on every
// read. Both paths share one budget and never cache a masked document map.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MapKey {
    Sealed(crate::segments::Identity, i64),
    Content(blake3::Hash, u64),
}

thread_local! {
    static MAPS: RefCell<Vec<(MapKey, Rc<Map>)>> = const { RefCell::new(Vec::new()) };
}

fn cached_map(key: MapKey) -> Option<Rc<Map>> {
    MAPS.with(|cell| {
        let mut maps=cell.borrow_mut();
        let i=maps.iter().rposition(|(k,_)| *k==key)?;
        let entry=maps.remove(i);
        let map=Rc::clone(&entry.1);
        maps.push(entry);
        Some(map)
    })
}

#[derive(Default, Clone)]
pub(crate) struct Map {
    ids: Vec<i64>,
    // A length of zero masks a deleted slot. Real documents include URL tokens.
    lengths: Vec<u32>,
}

impl Map {
    fn total(&self) -> u64 { self.lengths.iter().map(|&x| u64::from(x)).sum() }

    // Used only with IDs in external order, including the FTS tail.
    fn ordinal(&self, id:i64) -> Result<usize> {
        Self::ordinal_in(&self.ids, id)
    }

    fn ordinal_in(ids: &[i64], id: i64) -> Result<usize> {
        let first = *ids.first().context("empty segment")?;
        if let Ok(i) = usize::try_from(id.saturating_sub(first)) {
            if ids.get(i) == Some(&id) { return Ok(i); }
        }
        ids.binary_search(&id).map_err(|_|anyhow::anyhow!("missing posting ID"))
    }

    // Interior slots may be permuted. Keep the two range endpoints fixed
    // so old directory queries and deletion triggers remain unambiguous.
    fn external_order(&self) -> std::vec::IntoIter<usize> {
        let mut order: Vec<_> = (0..self.ids.len()).collect();
        if !self.ids.is_sorted() {
            order.sort_unstable_by_key(|&d| self.ids[d]);
        }
        order.into_iter()
    }

    fn validate_ids(ids:&[i64]) -> Result<()> {
        ensure!(ids.first().is_some_and(|&id|id>0),"invalid document ID");
        if ids.windows(2).all(|p|p[0]<p[1]) { return Ok(()); }
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        ensure!(ids.first()==sorted.first() && ids.last()==sorted.last() &&
                sorted.windows(2).all(|p|p[0]<p[1]), "invalid document permutation");
        Ok(())
    }

    // Adjacent ID deltas are usually all one. Separating lengths prevents
    // noisy document sizes from breaking long runs of identical deltas.
    pub(crate) fn pack(&self) -> Result<Vec<u8>> {
        ensure!(!self.ids.is_empty() && self.ids.len() <= MAX_DOCS &&
            self.lengths.len() == self.ids.len() && self.total() <= MAX_TOKENS, "invalid map");
        Self::validate_ids(&self.ids)?;
        let mut raw = Vec::with_capacity(self.ids.len()*12);
        let mut last = 0;
        for &id in &self.ids {
            // v5 permits signed interior deltas. A v4 map is the strictly
            // increasing special case of this encoding.
            raw.extend_from_slice(&(id-last).to_le_bytes());
            last = id;
        }
        for &len in &self.lengths {
            ensure!(len > 0, "cannot pack a tombstone");
            raw.extend_from_slice(&len.to_le_bytes());
        }
        let mut blob = zstd::bulk::compress(&raw, 5)?;
        blob.extend_from_slice(&blake3::hash(&raw).as_bytes()[..CHECKSUM]);
        Ok(blob)
    }

    pub(crate) fn permuted(&self, order:&[usize]) -> Result<(Vec<u8>,Vec<u32>)> {
        ensure!(order.len()==self.ids.len(),"wrong permutation length");
        let other=Self {
            ids: order.iter().map(|&d|self.ids[d]).collect(),
            lengths: order.iter().map(|&d|self.lengths[d]).collect()
        };
        Ok((other.pack()?,other.lengths))
    }

    fn unpack(data:&[u8], n:usize) -> Result<Self> {
        ensure!((1..=MAX_DOCS).contains(&n) && data.len()>CHECKSUM,"invalid map header");
        let (frame, checksum) = data.split_at(data.len()-CHECKSUM);
        let raw = zstd::bulk::decompress(frame, 12*n)?;
        ensure!(raw.len() == 12*n && &blake3::hash(&raw).as_bytes()[..CHECKSUM] == checksum,
            "invalid map checksum");
        let mut ids = Vec::with_capacity(n);
        let mut lengths = Vec::with_capacity(n);
        let mut id = 0_i64;
        for d in raw[..8*n].chunks_exact(8) {
            let delta = i64::from_le_bytes(d.try_into()?);
            id = id.checked_add(delta).context("ID overflow")?;
            ids.push(id);
        }
        Self::validate_ids(&ids)?;
        for d in raw[8*n..].chunks_exact(4) {
            let length = u32::from_le_bytes(d.try_into()?);
            ensure!(length>0,"invalid token length");
            lengths.push(length);
        }
        Ok(Self {ids,lengths})
    }

    fn immutable(db:&Connection, seg:i64, cache:bool) -> Result<Rc<Self>> {
        let pinned=if cache {crate::segments::current(db).map(|e| MapKey::Sealed(e,seg))} else {None};
        if let Some(key)=pinned {
            let hit=cached_map(key);
            crate::segments::count_map(hit.is_some());
            if let Some(map)=hit { return Ok(map); }
        }
        let mut stmt = db.prepare_cached(
            "SELECT slots,lo,hi,tokens,data FROM packed_segments JOIN packed_maps USING(seg) WHERE seg=?")?;
        let mut rows = stmt.query([seg])?;
        let row = rows.next()?.context("missing segment map")?;
        let data=row.get_ref(4)?.as_blob()?;
        let n=row.get::<_,u32>(0)? as usize;
        let tokens=row.get::<_,i64>(3)? as u64;
        let hash=(cache && pinned.is_none()).then(||MapKey::Content(blake3::hash(data),tokens));
        let hit=hash.and_then(cached_map);
        let fresh=hit.is_none();
        let map=if let Some(m)=hit { m } else {
            let m=Rc::new(Self::unpack(data,n)?);
            ensure!(m.total()==tokens,"invalid segment token count");
            m
        };
        ensure!(map.ids.len()==n && map.ids[0]==row.get::<_,i64>(1)? &&
            map.ids.last()==Some(&row.get(2)?) && tokens<=MAX_TOKENS,
            "invalid segment bounds");
        if let Some(key)=pinned.or(hash).filter(|_|fresh) {
            MAPS.with(|cell| {
                let mut maps=cell.borrow_mut();
                let charge=|m:&Map| 192 + 12*m.ids.len();
                let cap=crate::memory::map_bytes()/2;
                if charge(&map)>cap { return; }
                let mut size=charge(&map)+maps.iter().map(|(_,m)|charge(m)).sum::<usize>();
                while size>cap || maps.len()>=256 {
                    size-=charge(&maps.remove(0).1);
                }
                maps.push((key,Rc::clone(&map)));
            });
        }
        Ok(map)
    }

    fn read(db:&Connection, seg:i64) -> Result<Self> {
        let mut map=Rc::unwrap_or_clone(Self::immutable(db,seg,false)?);
        map.mask_deleted(db,seg)?;
        Ok(map)
    }

    fn mask_deleted(&mut self,db:&Connection,seg:i64)->Result<()> {
        let map=self;
        let mut stale = db.prepare_cached("SELECT doc FROM packed_dead WHERE seg=? ORDER BY doc")?;
        let mut rows = stale.query([seg])?;
        if map.ids.is_sorted() {
            while let Some(r)=rows.next()? {
                let i=map.ordinal(r.get(0)?)?;
                map.lengths[i]=0;
            }
        } else if let Some(r)=rows.next()? {
            // Merge in external ID order rather than binary searching the
            // permuted ordinals once for every retired document.
            let mut next=Some(r.get::<_,i64>(0)?);
            for slot in map.external_order() {
                if next != Some(map.ids[slot]) { continue; }
                map.lengths[slot]=0;
                next=rows.next()?.map(|r| r.get::<_,i64>(0)).transpose()?;
                if next.is_none() { break; }
            }
            ensure!(next.is_none(),"missing retired document");
        }
        Ok(())
    }
}

// SQLite FTS5 stores one SQLite varint token count per column in %_docsize.
// Used only for the unsealed tail. A changed encoding fails closed.
fn document_len(bytes:&[u8]) -> Result<u32> {
    let mut fields = 0;
    let mut value = 0u64;
    let mut sum = 0u64;
    ensure!(bytes.len() <= 15, "invalid FTS length header");
    for &b in bytes {
        value = value*128 + u64::from(b & 127);
        ensure!(value<=MAX_TOKENS,"impossible FTS column size");
        if b < 128 { fields+=1; sum+=value; value=0; }
    }
    ensure!(fields==3 && bytes.last().is_some_and(|x| *x<128) && (1..=MAX_TOKENS).contains(&sum),
        "invalid FTS document size");
    Ok(sum as u32)
}

fn tail(db:&Connection, after:i64, through:i64, byte_limit:Option<u64>) -> Result<Map> {
    tail_window(db, after, through, byte_limit, MAX_TOKENS)
}

// The immutable writer caps both documents and tokens. A live directory
// contains only (id,length), so its budget is independent of token count.
fn tail_window(db:&Connection, after:i64, through:i64, byte_limit:Option<u64>,
               token_limit:u64) -> Result<Map> {
    let sql=if byte_limit.is_some() {
        "SELECT id,sz,(SELECT size FROM docs WHERE docs.id=t.id)
         FROM fts_docsize t WHERE id>?1 AND id<=?2 ORDER BY id LIMIT ?3"
    } else {
        "SELECT id,sz FROM fts_docsize WHERE id>?1 AND id<=?2 ORDER BY id LIMIT ?3"
    };
    let mut stmt=db.prepare_cached(sql)?;
    let mut rows=stmt.query(params![after,through,MAX_DOCS as i64])?;
    let mut m=Map::default();
    let (mut tokens,mut bytes) = (0,0u64);
    while let Some(row)=rows.next()? {
        if let Some(cap)=byte_limit {
            bytes=bytes.saturating_add(row.get::<_,i64>(2)? as u64);
            if bytes>cap && !m.ids.is_empty() { break; }
        }
        let len = document_len(row.get_ref(1)?.as_blob()?)?;
        tokens+=u64::from(len);
        if tokens>token_limit { break; }
        m.ids.push(row.get(0)?);
        m.lengths.push(len);
    }
    Ok(m)
}

// Position coordinates reserve the upper two bits for body, title or URL.
// In particular, read by column NAME to handle title-first legacy stores.
fn coordinate(r: &rusqlite::Row<'_>) -> Result<u32> {
    let field: u32 = match r.get_ref(2)?.as_str()? {
        "body"=>0, "title"=>1, "url"=>2, _=>bail!("unknown posting field"),
    };
    let offset:u32=r.get(3)?;
    ensure!(offset<1<<30, "token offset out of range");
    Ok((field<<30)|offset)
}

fn emit(builder:&mut sharing::Builder<'_>, term:&str, posts:&mut Vec<Posting>) -> Result<()> {
    if posts.is_empty() { return Ok(()); }
    for p in posts.iter_mut() {
        if !p.positions.is_sorted() { p.positions.sort_unstable(); }
    }
    let bytes=posting::encode(posts)?;
    builder.push(term,posts,&bytes)?;
    posts.clear();
    Ok(())
}

fn create(db:&Connection, map:&Map) -> Result<i64> {
    db.execute("INSERT INTO packed_segments(lo,hi,slots,tokens) VALUES(?,?,?,?)",
        params![map.ids[0],map.ids.last().unwrap(),map.ids.len() as i64,map.total() as i64])?;
    Ok(db.last_insert_rowid())
}

fn publish(db:&Connection, seg:i64, (routes,data):(routing::Builder,Vec<u8>)) -> Result<()> {
    // Only the chosen mapping is ever written, in the same transaction.
    db.execute("INSERT INTO packed_maps VALUES(?,?)",params![seg,data])?;
    let n=db.execute(
        "UPDATE packed_segments SET blocks=(SELECT count(*) FROM packed_blocks WHERE seg=?1),
         bytes=(SELECT sum(length(data)) FROM packed_blocks WHERE seg=?1)+
               (SELECT length(data) FROM packed_maps WHERE seg=?1)+
               coalesce((SELECT sum(length(data)) FROM packed_offsets WHERE seg=?1),0) WHERE seg=?1",[seg])?;
    ensure!(n==1,"missing packed segment");
    // The reader starts using filters at four segments. Small collections
    // should not pay the filter data cost. Older runs without hints still
    // receive exact lookups and acquire filters on a subsequent rewrite.
    if db.prepare_cached("SELECT 1 FROM packed_segments LIMIT 1 OFFSET 3")?.exists([])? {
        routes.finish(db,seg)?;
    }
    db.execute("INSERT INTO packed_cost(seg,filters,shared,chunks,placements,reused)
        SELECT s.seg,coalesce((SELECT sum(length(data)) FROM packed_routes WHERE seg=s.seg),0),
        coalesce(length(h.data),0),coalesce(h.chunks,0),coalesce(h.placements,0),coalesce(h.reused,0)
        FROM packed_segments s LEFT JOIN packed_shared h USING(seg) WHERE s.seg=?1",[seg])?;
    Ok(())
}

pub(crate) fn seal(db:&Connection, through:i64) -> Result<usize> {
    // Reserve working space for terms with very long UTF-8 keys. Document
    // sizes include an estimate for body text even in the smallest tier.
    let max:i64=db.query_row("PRAGMA max_page_count",[],|r|r.get(0))?;
    let free:i64=db.query_row("SELECT (?1-page_count+freelist_count)*page_size
         FROM pragma_page_count(),pragma_freelist_count(),pragma_page_size()",[max],|r|r.get(0))?;
    let cap=(free.max(0)/2).min(AUTO_ESTIMATE) as u64;
    let map=tail(db,0,through,Some(cap))?;
    let Some(&hi)=map.ids.last() else { return Ok(0); };
    let seg=create(db,&map)?;
    let mut builder=sharing::Builder::new(db,seg,&map.lengths)?;
    let mut counts=vec![0u32;map.ids.len()];
    let mut previous=String::new();
    let mut list:Vec<Posting>=Vec::new();
    {
        let mut stmt=db.prepare("SELECT term,doc,col,offset FROM occurrences WHERE doc<=? ORDER BY term")?;
        let mut rows=stmt.query([hi])?;
        while let Some(r)=rows.next()? {
            let key=crate::tokenize::dictionary_key(r.get_ref(0)?.as_bytes()?)?;
            let term=key.as_ref();
            if term!=previous {
                emit(&mut builder,&previous,&mut list)?;
                previous.clear();
                previous.push_str(term);
            }
            let index=map.ordinal(r.get(1)?)?;
            counts[index]+=1;
            let doc=index as u32;
            if list.last().is_none_or(|p|p.doc!=doc) {
                list.push(Posting{doc,positions:Vec::new()});
            }
            list.last_mut().unwrap().positions.push(coordinate(r)?);
        }
    }
    emit(&mut builder,&previous,&mut list)?;
    ensure!(counts==map.lengths,"token count mismatch before publication");
    publish(db,seg,builder.finish(&map)?)?;
    // Remove authoritative old postings only after successful encoding.
    let (pending,estimate):(i64,i64)=db.query_row(
        "SELECT pending,estimate FROM packed_state WHERE id=1",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
    let n=map.ids.len() as i64;
    ensure!(pending>=n, "staging counter mismatch");
    if pending==n {
        ensure!(!db.prepare("SELECT 1 FROM fts_docsize WHERE id>?")?.exists([hi])?,"unexpected tail");
        db.execute("INSERT INTO fts(fts) VALUES('delete-all')",[])?;
    } else {
        db.execute("DELETE FROM fts WHERE rowid<=?",[hi])?;
    }
    db.execute("UPDATE packed_state SET pending=pending-?1,estimate=?2 WHERE id=1",
        params![n,(estimate as f64*((pending-n) as f64/pending as f64)) as i64])?;
    Ok(map.ids.len())
}

// Stream compaction in term order. Each cursor owns just one dictionary
// page, one term and a dense ordinal remapping. Never rebuild text from docs.
struct Source {
    seg:i64,
    reader:sharing::Reader,
    fence:String,
    entries:std::vec::IntoIter<(String,u32,Vec<u8>)>,
    head:Option<(String,u32,Vec<u8>)>,
    remap:Vec<Option<u32>>,
    counts:Vec<u32>,
    expected:Vec<u32>,
}

impl Source {
    fn advance(&mut self,db:&Connection) -> Result<()> {
        self.head=self.entries.next();
        if self.head.is_some() { return Ok(()); }
        let mut q=db.prepare_cached(
            "SELECT last,data FROM packed_blocks WHERE seg=? AND last>? ORDER BY last LIMIT 1")?;
        let mut rows=q.query(params![self.seg,self.fence])?;
        if let Some(r)=rows.next()? {
            let last=r.get_ref(0)?.as_str()?;
            let block=lexicon::block_full(db,self.seg,r.get_ref(1)?.as_blob()?,last)?;
            ensure!(block.first().is_some_and(|v| v.0>self.fence),"overlapping dictionary pages");
            self.fence=last.to_string();
            self.entries=block.into_iter();
            self.head=self.entries.next();
        }
        Ok(())
    }
}

fn rewrite(db:&Connection, inputs:&[i64]) -> Result<()> {
    let mut output=Map::default();
    let mut sources=Vec::new();
    for &seg in inputs {
        let map=Map::read(db,seg)?;
        let mut remap=vec![None;map.ids.len()];
        for i in map.external_order() {
            let (id,len)=(map.ids[i],map.lengths[i]);
            if len!=0 {
                let n=output.ids.len();
                output.ids.push(id);
                output.lengths.push(len);
                remap[i]=Some(n as u32);
            }
        }
        let mut cursor=Source {seg,reader:sharing::Reader::new(seg,map.ids.len()),fence:String::new(),entries:Vec::new().into_iter(),
            head:None,remap,counts:vec![0;map.ids.len()],expected:map.lengths};
        cursor.advance(db)?;
        sources.push(cursor);
    }
    if !output.ids.is_empty() {
        let seg=create(db,&output)?;
        let mut builder=sharing::Builder::new(db,seg,&output.lengths)?;
        let mut list=Vec::new();
        while let Some(term)=sources.iter().filter_map(|s|s.head.as_ref().map(|e|&e.0)).min().cloned() {
            for s in &mut sources {
                if !s.head.as_ref().is_some_and(|v| v.0==term) { continue; }
                let (_,df,bytes)=s.head.take().unwrap();
                let posts=s.reader.positions(db,&bytes)?;
                ensure!(posts.len()==df as usize,"corrupt posting count");
                for mut p in posts {
                    let i=p.doc as usize;
                    if let Some(new)=s.remap[i] {
                        s.counts[i]=s.counts[i].checked_add(p.positions.len() as u32).context("invalid token count")?;
                        p.doc=new;
                        list.push(p);
                    }
                }
                s.advance(db)?;
            }
            if !list.is_sorted_by_key(|p|p.doc) { list.sort_unstable_by_key(|p|p.doc); }
            emit(&mut builder,&term,&mut list)?;
        }
        ensure!(sources.iter().all(|s|s.counts==s.expected),"repack lost token positions");
        publish(db,seg,builder.finish(&output)?)?;
    }
    for &seg in inputs {
        db.execute("UPDATE packed_state SET stale=stale-(SELECT count(*) FROM packed_dead WHERE seg=?) WHERE id=1",[seg])?;
        db.execute("DELETE FROM packed_segments WHERE seg=?",[seg])?;
    }
    Ok(())
}

// Rank bounded candidates by estimated dead bytes per byte rewritten.
// A slot containing a long obsolete article can outweigh many short pages.
// The token-weighted estimate uses the real compressed run size including
// placement and filter overhead. The shortlist limits map reads per pass.
fn reclaim_candidate(db:&Connection, force:bool, max_input:u64)->Result<Option<i64>> {
    if force {
        return Ok(db.query_row("SELECT seg FROM packed_dead LIMIT 1",[],|r|r.get(0)).optional()?);
    }
    let mut q=db.prepare_cached(
        "SELECT d.seg,s.slots,s.tokens,s.bytes+coalesce(c.shared+c.filters,0),count(*)
         FROM packed_dead d JOIN packed_segments s USING(seg)
         LEFT JOIN packed_cost c USING(seg) GROUP BY d.seg
         ORDER BY count(*)*1.0/s.slots DESC,d.seg LIMIT 8")?;
    let mut rows=q.query([])?;
    let mut best=None;
    let mut best_ratio=0.0;
    while let Some(row)=rows.next()? {
        let (seg,slots,tokens,bytes,dead):(i64,i64,i64,i64,i64)=
            (row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?);
        if u64::try_from(bytes)? > max_input {continue;}
        if dead==slots {return Ok(Some(seg));}
        ensure!(slots>dead && tokens>0 && bytes>=0,"invalid compaction statistics");
        let retained=Map::read(db,seg)?.total();
        let dead_share=0.75*(1.0-retained as f64/tokens as f64)+0.25*dead as f64/slots as f64;
        let reclaimed=dead_share*bytes as f64;
        let cost=bytes as f64-reclaimed+4096.0;
        let ratio=reclaimed/cost;
        // At least one estimated reclaimed byte per seven rewritten.
        // Very small segments must still be able to retire if mostly dead.
        if (ratio>=1.0/7.0 || dead*2>=slots || 2*retained < tokens as u64) && ratio>best_ratio {
            best=Some(seg);
            best_ratio=ratio;
        }
    }
    Ok(best)
}

fn compact_one(db:&Connection, force:bool) -> Result<bool> {
    let budget=if force {u64::MAX} else {crate::wear::merge_budget()};
    compact_with_budget(db,force,budget)
}

// The old and replacement pages can both dirty the pager, plus metadata
// and indexes. Charge two input bytes plus 32 KiB per selected operation.
// This is an admission estimate, separate from measured WAL accounting.
const MERGE_FIXED:u64=32*1024;
fn compact_with_budget(db:&Connection, force:bool, budget:u64) -> Result<bool> {
    if budget<=MERGE_FIXED {return Ok(false);}
    let max_input=(budget-MERGE_FIXED)/2;
    let tx=db.unchecked_transaction()?;
    // Reserve the writer before selecting inputs. All live readers keep the
    // previous complete version until the segment swap commits.
    tx.execute("UPDATE packed_state SET stale=stale WHERE id=1",[])?;
    let dirty=reclaim_candidate(&tx,force,max_input)?;
    let mut selected=Vec::new();
    if let Some(seg)=dirty { selected.push(seg); }
    else {
        // Adjacent only. A geometric size ratio avoids repeatedly rewriting
        // a large run whenever a much smaller tail is sealed.
        let mut q=tx.prepare("SELECT s.seg,slots,tokens,bytes+CASE WHEN ?1 THEN 0 ELSE coalesce(c.shared+c.filters,0) END,
            EXISTS(SELECT 1 FROM packed_dead d WHERE d.seg=s.seg)
            FROM packed_segments s LEFT JOIN packed_cost c USING(seg) ORDER BY hi")?;
        let mut rows=q.query([force])?;
        let mut prev:Option<(i64,usize,u64,i64)>=None;
        let mut best=u64::MAX;
        while let Some(row)=rows.next()? {
            // An active run with recent retirements stays separate from
            // stable neighbors until reclaim is economical or a forced pack.
            if !force && row.get::<_,bool>(4)? { prev=None; continue; }
            let (seg,n,t):(i64,usize,u64)=(row.get(0)?,row.get::<_,u32>(1)? as usize,row.get::<_,i64>(2)? as u64);
            let bytes:i64=row.get(3)?;
            if let Some((p,m,u,size))=prev {
                let cost=bytes.saturating_add(size);
                let weight=if force {t+u} else {cost as u64};
                if m+n<=MAX_DOCS && t+u<=MAX_TOKENS && cost<=2*AUTO_ESTIMATE
                    && (force || m.max(n)<=m.min(n)*3 && u64::try_from(cost)?<=max_input) && weight<best {
                    // Merge the lightest adjacent pair first, avoiding repeated
                    // rewrites of an already large prefix during manual packing.
                    selected.clear();
                    selected.extend([p,seg]);
                    best=weight;
                }
            }
            prev=Some((seg,n,t,bytes));
        }
    }
    if force && selected.is_empty() {
        // A schema-3 reader can have sealed runs without the v2 cost row.
        // Upgrade each once. A committed replacement is its own checkpoint.
        if let Some(seg)=tx.query_row("SELECT s.seg FROM packed_segments s LEFT JOIN packed_cost c
            USING(seg) WHERE c.seg IS NULL LIMIT 1",[],|r|r.get::<_,i64>(0)).optional()? {
            selected.push(seg);
        }
    }
    if selected.is_empty() { return Ok(false); }
    let mut input=0u64;
    if !force && budget!=u64::MAX {
        let forward=tx.prepare_cached(
            "SELECT 1 FROM sqlite_schema WHERE name='packed_parts' AND type='table'")?.exists([])?;
        for &id in &selected {
            let bytes:i64=tx.query_row("SELECT bytes+coalesce(c.shared+c.filters,0)
                FROM packed_segments LEFT JOIN packed_cost c USING(seg) WHERE seg=?",
                [id],|r|r.get(0))?;
            input=input.saturating_add(u64::try_from(bytes)?);
            if forward {
                // Charge every reference, including currently shared frames.
                let tape:i64=tx.query_row("SELECT coalesce(sum(length(frame)),0)
                    FROM packed_parts JOIN packed_forward USING(hash) WHERE seg=?",
                    [id],|r|r.get(0))?;
                input=input.saturating_add(u64::try_from(tape)?);
            }
        }
        if input>max_input { return Ok(false); }
    }
    rewrite(&tx,&selected)?;
    tx.commit()?;
    if !force && budget!=u64::MAX {crate::wear::merged(MERGE_FIXED+2*input);}
    Ok(true)
}

pub(crate) fn maintain(db:&Connection) -> Result<()> {
    let info=state(db)?;
    if info.0>=4096 || info.1>=AUTO_ESTIMATE { rollover(db,i64::MAX,false)?; }
    crate::wear::collect(db);
    compact_one(db,false)?;
    Ok(())
}

fn state(db:&Connection)->Result<(i64,i64)> {
    Ok(db.prepare_cached("SELECT pending,estimate FROM packed_state WHERE id=1")?
        .query_row([],|r| Ok((r.get(0)?,r.get(1)?)))?)
}

pub(crate) fn maybe_seal(db:&Connection) -> Result<()> {
    let (pending,estimate)=state(db)?;
    if pending>=AUTO_DOCS || estimate>=AUTO_ESTIMATE { rollover(db,i64::MAX,true)?; }
    Ok(())
}

fn rollover(db:&Connection, through:i64, auto:bool) -> Result<usize> {
    let tx=db.unchecked_transaction()?;
    tx.execute("UPDATE packed_state SET pending=pending WHERE id=1",[])?;
    let (pending,estimate)=state(&tx)?;
    if pending==0 || (auto && pending<AUTO_DOCS && estimate<AUTO_ESTIMATE) { return Ok(0); }
    let n=seal(&tx,through)?;
    tx.commit()?;
    Ok(n)
}

#[cfg(test)]
fn pack(db:&Connection) -> Result<Value> { pack_checked(db,|| Ok(false)) }

pub(crate) fn pack_checked(db:&Connection, pressured:impl Fn()->Result<bool>) -> Result<Value> {
    let start=Instant::now();
    let before=stats(db)?;
    let high:i64=db.query_row("SELECT coalesce(max(id),0) FROM fts_docsize",[],|r|r.get(0))?;
    let mut sealed=0;
    let check_space=|| -> Result<()> {
        if pressured()? {
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
            ensure!(!pressured()?,"packing paused under disk pressure, release readers or free space and rerun pack");
        }
        Ok(())
    };
    while high>0 {
        check_space()?;
        let n=rollover(db,high,false)?;
        if n==0 { break; }
        sealed+=n;
    }
    let mut rewrites=0;
    loop {
        check_space()?;
        if !compact_one(db,true)? {break;}
        rewrites+=1;
    }
    // Reclaim old FTS pages in bounded transactions. A legacy store may
    // not have incremental vacuum enabled, so stop when there is no progress.
    let mut last=i64::MAX;
    loop {
        let free:i64=db.query_row("PRAGMA freelist_count",[],|r|r.get(0))?;
        if free==0 || free>=last { break; }
        check_space()?;
        last=free;
        // SQLite emits one row for each page moved. Step to exhaustion
        // before checkpointing, or a batch only releases its first page.
        {
            let mut vacuum=db.prepare("PRAGMA incremental_vacuum(4096)")?;
            let mut rows=vacuum.query([])?;
            while rows.next()?.is_some() {}
        }
        db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
    }
    db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
    Ok(json!({"sealed":sealed,"rewrites":rewrites,"before":before,"after":stats(db)?,
        "elapsed_ms":start.elapsed().as_secs_f64()*1000.0}))
}

// Read one term (or one prefix) from the mutable tail. Use the same
// positional representation and scoring conventions as the immutable runs.
fn delta(db:&Connection, ids:&[i64], term:&str, prefix:bool)->Result<Vec<Posting>> {
    if ids.is_empty() {return Ok(Vec::new());}
    let sql=if prefix {
        "SELECT term,doc,col,offset FROM occurrences WHERE term>=?1 AND term<?2 AND doc BETWEEN ?3 AND ?4"
    } else {
        "SELECT term,doc,col,offset FROM occurrences WHERE term=?1 AND doc BETWEEN ?3 AND ?4"
    };
    let mut q=db.prepare_cached(sql)?;
    let mut rows=q.query(params![term,format!("{term}\u{10ffff}"),ids[0],ids.last().unwrap()])?;
    let mut by_doc=BTreeMap::<u32,Vec<u32>>::new();
    while let Some(r)=rows.next()? {
        let doc=Map::ordinal_in(ids,r.get(1)?)? as u32;
        by_doc.entry(doc).or_default().push(coordinate(r)?);
    }
    Ok(by_doc.into_iter().map(|(doc,mut positions)|{
        if prefix || !positions.is_sorted() { positions.sort_unstable(); }
        Posting {doc,positions}
    }).collect())
}

fn read_list(db:&Connection, seg:i64, map:Option<&Map>, reader:&sharing::Reader, term:&str, prefix:bool) -> Result<Vec<Posting>> {
    if seg==0 { return delta(db,&map.context("missing tail")?.ids,term,prefix); }
    let mut exact=Vec::new();
    let mut by_doc=BTreeMap::<u32,Vec<u32>>::new();
    let mut positions=0usize;
    lexicon::lookup(db,seg,term,prefix,|_,df,data|{
        let list=reader.positions(db,data)?;
        ensure!(list.len()==df as usize,"posting count mismatch");
        if !prefix { exact=list; return Ok(false); }
        for p in list {
            positions+=p.positions.len();
            ensure!(positions<=MAX_TOKENS as usize,"invalid prefix expansion");
            by_doc.entry(p.doc).or_default().extend(p.positions);
        }
        Ok(true)
    })?;
    if prefix {
        exact=by_doc.into_iter().map(|(doc,mut positions)|{
            positions.sort_unstable();
            Posting {doc,positions}
        }).collect();
    }
    Ok(exact)
}

// Stream directory windows. Limit RAM to the current segment plus the
// bounded scoring buffer even when converting an unusually large legacy tail.
fn visit_maps(db:&Connection,mut visit:impl FnMut(i64,Map)->Result<()>) -> Result<()> {
    let mut q=db.prepare_cached("SELECT seg FROM packed_segments ORDER BY hi")?;
    let mut rows=q.query([])?;
    while let Some(row)=rows.next()? {
        let seg:i64=row.get(0)?;
        visit(seg,Map::read(db,seg)?)?;
    }
    let mut after=0;
    loop {
        let m=tail(db,after,i64::MAX,None)?;
        let Some(&hi)=m.ids.last() else { break; };
        after=hi;
        visit(0,m)?;
    }
    Ok(())
}

struct Evidence {
    id:i64,
    len:u32,
    freq:Vec<(usize,u32)>,
}

#[derive(PartialEq)]
struct Ranked(i64,f64);
impl Eq for Ranked {}
impl Ord for Ranked {
    fn cmp(&self, other:&Self)->Ordering {
        // Heap root is the weakest hit, with larger IDs losing exact ties.
        other.1.total_cmp(&self.1).then(self.0.cmp(&other.0))
    }
}
impl PartialOrd for Ranked {
    fn partial_cmp(&self,other:&Self)->Option<Ordering> {Some(self.cmp(other))}
}

// A clean segment contributes to global IDF and the mean length even if
// it has no hits. Probe its dictionary using only the small directory row.
// Decompress its ID/length map only if a document must be scored.
fn visit_matches(db:&Connection, atoms:&[Atom], expr:&Expr, routes:&routing::Routes<'_>,
                 live:Option<&Overlay>, mut visit:impl FnMut(Evidence)->Result<()>) -> Result<(u64,u64,Vec<u64>)> {
    if crate::atlas_feed::unified(db)? {
        return unified::visit_matches(db,atoms,expr,visit);
    }
    static LIVE:[u32;MAX_DOCS]=[1;MAX_DOCS];
    let (mut total,mut tokens)=(0u64,0u64);
    let mut df=vec![0u64;atoms.len()];
    let mut process=|seg:i64, slots:usize, count:u64, map:Option<&Map>| -> Result<()> {
        let live_directory = seg==0 && live.is_some();
        ensure!((1..=MAX_DOCS).contains(&slots) && (live_directory || count<=MAX_TOKENS),
            "invalid segment statistics");
        let lengths=map.map_or(&LIVE[..slots],|m|m.lengths.as_slice());
        if map.is_some() {
            total+=lengths.iter().filter(|&&n|n!=0).count() as u64;
        } else {
            total+=slots as u64;
        }
        tokens+=count;
        let reader=sharing::Reader::new(seg,slots);
        let evaluated=matcher::evaluate_with(atoms,expr,lengths,
            |term,prefix|read_list(db,seg,map,&reader,term,prefix),
            |atom| {
                if seg==0 {
                    if let Some(window)=live {
                        return Ok(Some(window.frequencies(db,atom)?.as_ref().clone()));
                    }
                    return Ok(None);
                }
                if !routes.may_match(seg,atom) { return Ok(Some(Vec::new())); }
                if atom.prefix || atom.terms.len()!=1 { return Ok(None); }
                let mut rows=Vec::new();
                lexicon::lookup_impacts(db,seg,&atom.terms[0],false,|_,df,data| {
                    rows=reader.frequencies(db,data,atom.field)?;
                    ensure!(atom.field.is_some() || rows.len()==df as usize, "posting count mismatch");
                    if map.is_some() { rows.retain(|&(d,_)| lengths[d as usize]!=0); }
                    Ok(false)
                })?;
                Ok(Some(rows))
            })?;
        for (sum,n) in df.iter_mut().zip(evaluated.df) { *sum+=u64::from(n); }
        if evaluated.hits.is_empty() { return Ok(()); }
        let loaded;
        let m=if let Some(m)=map { m } else {
            loaded=Map::immutable(db,seg,true)?;
            loaded.as_ref()
        };
        for hit in evaluated.hits {
            let d=hit.doc as usize;
            visit(Evidence{id:m.ids[d],len:m.lengths[d],freq:hit.frequencies})?;
        }
        Ok(())
    };
    let mut q=db.prepare_cached(
        "SELECT seg,slots,tokens,EXISTS(SELECT 1 FROM packed_dead d WHERE d.seg=s.seg)
         FROM packed_segments s ORDER BY hi")?;
    let mut rows=q.query([])?;
    while let Some(row)=rows.next()? {
        let seg:i64=row.get(0)?;
        if row.get::<_,bool>(3)? {
            let m=Map::read(db,seg)?;
            process(seg,m.ids.len(),m.total(),Some(&m))?;
        } else {
            process(seg,row.get::<_,u32>(1)? as usize,row.get::<_,i64>(2)? as u64,None)?;
        }
    }
    if let Some(window)=live {
        let m=&window.tail;
        if !m.ids.is_empty() { process(0,m.ids.len(),m.total(),Some(m))?; }
        return Ok((total,tokens,df));
    }
    let mut after=0;
    loop {
        let m=tail(db,after,i64::MAX,None)?;
        let Some(&hi)=m.ids.last() else { break; };
        after=hi;
        process(0,m.ids.len(),m.total(),Some(&m))?;
    }
    Ok((total,tokens,df))
}

#[inline]
pub(crate) fn inverse_frequency(total:u64, n:u64)->f64 {
    let x=((total.saturating_sub(n) as f64+0.5)/(n as f64+0.5)).ln();
    if x<=0.0 {1e-6} else {x}
}

#[inline]
pub(crate) fn saturation(weight:u32,penalty:f64)->f64 {
    let tf=weight as f64/5.0;
    (tf*2.2)/(tf+penalty)
}

pub(crate) fn search(db:&Connection, atoms:&[Atom], expr:&Expr, filters:&str,
                     args:&[Sql], limit:usize)->Result<Vec<(i64,f64)>> {
    search_bounded(db,atoms,expr,filters,args,limit,0)
}

#[derive(Clone, Default)]
struct FilterLine {
    base: i64,
    probes: u8,
    matches: [u64; 4],
}

// Sparse probes use the primary key. Repeated probes in the same 256-ID
// range switch to one bitmap, even for permuted multi-term posting lists.
// The mask is private to one query and snapshot. No invalidation or disk
// maintenance is needed. Don't speculate across expensive URL expressions.
struct Filter<'a> {
    point: rusqlite::CachedStatement<'a>,
    range: Option<rusqlite::CachedStatement<'a>>,
    pages: Vec<FilterLine>,
}

impl<'a> Filter<'a> {
    fn new(db: &'a Connection, sql: &str) -> Result<Self> {
        let point = db.prepare_cached(&format!("SELECT 1 FROM docs d WHERE d.id=?{sql}"))?;
        let range = if sql.contains("d.url") || sql.contains("sift_categories(") {
            None
        } else {
            Some(db.prepare_cached(&format!(
                "SELECT d.id FROM docs d WHERE d.id BETWEEN ? AND ?{sql}"))?)
        };
        let pages = if range.is_some() { vec![FilterLine::default(); 256] } else { Vec::new() };
        Ok(Self {point, range, pages})
    }

    fn accepts(&mut self, id: i64, args: &[Sql]) -> Result<bool> {
        const WARM: u8 = 48;
        if let Some(scan) = &mut self.range {
            let line = &mut self.pages[((id as usize) >> 8) & 255];
            let base = id & !255;
            if line.base != base {
                line.base = base;
                line.probes = 0;
            }
            if line.probes < WARM {
                line.probes += 1;
                if line.probes == WARM {
                    line.matches.fill(0);
                    let limits = [Sql::Integer(base), Sql::Integer(base + 255)];
                    let mut rows = scan.query(params_from_iter(limits.iter().chain(args)))?;
                    while let Some(row) = rows.next()? {
                        let i = (row.get::<_, i64>(0)? - base) as usize;
                        line.matches[i >> 6] |= 1u64 << (i & 63);
                    }
                }
            }
            if line.probes == WARM {
                let i = (id - base) as usize;
                return Ok(line.matches[i >> 6] & (1u64 << (i & 63)) != 0);
            }
        }
        let id = Sql::Integer(id);
        Ok(self.point.exists(params_from_iter(std::iter::once(&id).chain(args)))?)
    }
}

// k=0 preserves all returned scores. Otherwise the caller requests only
// the top k after multiplying each raw BM25 score by a number in [1,1.2].
// Keep the original candidate count and every possible winner. Never
// apply this optimization before vector fusion or unbounded rescoring.
pub(crate) fn search_bounded(db:&Connection, atoms:&[Atom], expr:&Expr, filters:&str,
                     args:&[Sql], limit:usize, k:usize)->Result<Vec<(i64,f64)>> {
    if limit==0 {return Ok(vec![]);}
    let _immutable=crate::segments::open(db)?;
    let routes=routing::Routes::new(db,atoms)?;
    let mut heap:BinaryHeap<Ranked>=BinaryHeap::with_capacity(limit);
    let mut filter=if filters.is_empty() {None} else {
        Some(Filter::new(db, filters)?)
    };
    let floor=std::cell::Cell::new(0.0f64);
    let mut sampled=false;
    let mut offer=|item:Ranked, filtered:bool| -> Result<f64> {
        if item.1<floor.get() || (heap.len()==limit && heap.peek().is_some_and(|v|item>=*v)) {
            return Ok(floor.get());
        }
        if !filtered {
            if let Some(q)=&mut filter {
                if !q.accepts(item.0, args)? {return Ok(floor.get());}
            }
        }
        if heap.len()==limit {
            *heap.peek_mut().unwrap()=item;
        } else {
            heap.push(item);
        }
        if heap.len()==limit {
            let mut bound=floor.get().max(heap.peek().unwrap().1);
            if !sampled && k>0 && k<limit {
                // Until the heap fills the public candidate count is
                // unknown. Afterwards its kth raw score can only increase.
                // Quantize outward and retain ties, including the ID key.
                let mut scores:Vec<_>=heap.iter().map(|v|v.1).collect();
                let kth=*scores.select_nth_unstable_by(k-1,|a,b| b.total_cmp(a)).1;
                bound=bound.max(kth/(1.20+1e-12));
                sampled=true;
            }
            floor.set(bound);
        }
        Ok(floor.get())
    };
    // A positional overlay has no data in an Atlas-only store. Its
    // short-cuts would incorrectly certify every query as empty.
    let live=if crate::atlas_feed::unified(db)? {None} else {Overlay::open(db)?};
    if let Some(union)=pruning::eligible(atoms,expr) {
        if let Some(window)=live.as_deref() {
            pruning::run(db,atoms,&routes,union,window,|item|offer(item,false))?;
            return Ok(heap.into_sorted_vec().into_iter().map(|Ranked(id,score)|(id,score)).collect());
        }
    }

    // A positive constant IDF cannot change the ordering of a one-term
    // query. Adjust the immutable directory totals by the exact overlay.
    // Stream term frequencies into the heap once, then multiply only the
    // winners. Neither the tail nor an older segment has a private IDF.
    if let ([atom],Expr::Atom(0),Some(window))=(atoms,expr,live.as_deref()) {
        if !atom.prefix && atom.terms.len()==1 {
            let (total,tokens)=window.totals(routes.totals(db)?)?;
            if total==0 {return Ok(Vec::new());}
            ensure!(total>0 && tokens>=total,"bad directory totals");
            let avg=tokens as f64/total as f64;
            let mut df=0u64;
            routes.scan(db,atoms,|seg,slots,_count,probe| {
                if !probe.may_contain(0) { return Ok(()); }
                let reader=sharing::Reader::new(seg,slots);
                lexicon::lookup_impacts(db,seg,&atom.terms[0],false,|_,expected,data| {
                    probe.hit(0);
                    if atom.field.is_none() && filters.is_empty() && !window.dirty(seg)
                        && pruning::single(db,seg,slots,data,expected,avg,floor.get(),|item|offer(item,false))? {
                        df+=u64::from(expected);
                        return Ok(false);
                    }
                    let mut rows=reader.frequencies(db,data,atom.field)?;
                    ensure!(atom.field.is_some() || rows.len()==expected as usize,"posting count mismatch");
                    window.filter(seg,&mut rows);
                    if !rows.is_empty() {
                        let m=Map::immutable(db,seg,true)?;
                        df+=rows.len() as u64;
                        // On dense lists one range scan avoids thousands
                        // of repeated statement binds and random point reads.
                        let first=m.ids[0];
                        let last=*m.ids.last().unwrap();
                        let bulk=!filters.is_empty() && rows.len()>=512 &&
                            last-first < 2*rows.len() as i64;
                        // A local ID-offset bitmap also handles posting lists
                        // in permuted document order. The range is bounded
                        // by twice the number of postings in this segment.
                        let mut matched=Vec::<u64>::new();
                        if bulk {
                            matched.resize((last-first) as usize / 64 + 1,0);
                            let mut stmt=db.prepare_cached(&format!(
                                "SELECT d.id FROM docs d WHERE d.id BETWEEN ? AND ?{filters} ORDER BY d.id"))?;
                            let limits=[Sql::Integer(first),Sql::Integer(last)];
                            let mut hits=stmt.query(params_from_iter(limits.iter().chain(args)))?;
                            while let Some(row)=hits.next()? {
                                let i=(row.get::<_,i64>(0)?-first) as usize;
                                matched[i/64]|=1u64<<(i%64);
                            }
                        }
                        for (doc,tf) in rows {
                            let d=doc as usize;
                            let id=m.ids[d];
                            if bulk {
                                let i=(id-first) as usize;
                                if matched[i/64] & (1u64<<(i%64)) == 0 {continue;}
                            }
                            let penalty=1.2*(0.25+0.75*m.lengths[d] as f64/avg);
                            offer(Ranked(id,saturation(tf,penalty)),bulk)?;
                        }
                    }
                    Ok(false)
                })?;
                Ok(())
            })?;
            if !window.tail.ids.is_empty() {
                let rows=window.frequencies(db,atom)?;
                df+=rows.len() as u64;
                for &(doc,tf) in rows.iter() {
                    let d=doc as usize;
                    let penalty=1.2*(0.25+0.75*window.tail.lengths[d] as f64/avg);
                    offer(Ranked(window.tail.ids[d],saturation(tf,penalty)),false)?;
                }
            }
            let factor=inverse_frequency(total,df);
            return Ok(heap.into_sorted_vec().into_iter()
                .map(|Ranked(id,score)|(id,score*factor)).collect());
        }
    }
    let mut keep=Vec::<Evidence>::new();
    let mut cost=0usize;
    let mut replay=false;
    let (total,tokens,df)=visit_matches(db,atoms,expr,&routes,live.as_deref(),|hit| {
        if !replay {
            cost+=4+hit.freq.len();
            if cost>524_288 {
                replay=true;
                keep=Vec::new();
            } else {
                keep.push(hit);
            }
        }
        Ok(())
    })?;
    if total==0 {return Ok(vec![]);}
    let idf:Vec<_>=df.into_iter().map(|n|inverse_frequency(total,n)).collect();
    let avg=tokens as f64/total as f64;
    let mut accept=|e:Evidence| -> Result<()> {
        let penalty=1.2*(0.25+0.75*e.len as f64/avg);
        let score=e.freq.iter().map(|&(a,f)| idf[a]*saturation(f,penalty)).sum();
        offer(Ranked(e.id,score),false)?;
        Ok(())
    };
    if replay {
        visit_matches(db,atoms,expr,&routes,live.as_deref(),&mut accept)?;
    } else {
        for e in keep {accept(e)?;}
    }
    Ok(heap.into_sorted_vec().into_iter().map(|Ranked(id,score)|(id,score)).collect())
}

pub(crate) fn vocabulary(db:&Connection, prefix:&str, cap:usize) -> Result<Vec<(String,u64)>> {
    if cap==0 {return Ok(vec![]);}
    if crate::atlas_feed::unified(db)? {return unified::vocabulary(db,prefix,cap);}
    let mut terms=BTreeMap::<String,u64>::new();
    let mut q=db.prepare_cached(
        "SELECT term,doc FROM vocab WHERE term>=?1 AND term<?2 ORDER BY term LIMIT ?3")?;
    let mut rows=q.query(params![prefix,format!("{prefix}\u{10ffff}"),cap as i64])?;
    while let Some(r)=rows.next()? {
        let key=crate::tokenize::dictionary_key(r.get_ref(0)?.as_bytes()?)?;
        terms.insert(key.into_owned(),r.get::<_,i64>(1)? as u64);
    }
    if !active(db)? { return Ok(terms.into_iter().collect()); }
    let mut q=db.prepare_cached(
        "SELECT seg,EXISTS(SELECT 1 FROM packed_dead d WHERE d.seg=s.seg) FROM packed_segments s ORDER BY hi")?;
    let mut rows=q.query([])?;
    while let Some(row)=rows.next()? {
        let seg:i64=row.get(0)?;
        let map=if row.get::<_,bool>(1)? {Some(Map::read(db,seg)?)}else{None};
        let reader=sharing::Reader::new(seg,map.as_ref().map_or(0,|m|m.ids.len()));
        lexicon::lookup_impacts(db,seg,prefix,true,|term,df,data|{
            if terms.len()==cap && terms.last_key_value().is_some_and(|(k,_)|k.as_str()<term) {
                return Ok(false);
            }
            let n=if let Some(m)=&map {
                reader.frequencies(db,data,None)?.iter()
                    .filter(|(d,_)|m.lengths[*d as usize]!=0).count() as u64
            } else {u64::from(df)};
            if n>0 {
                *terms.entry(term.to_owned()).or_default()+=n;
                if terms.len()>cap {terms.pop_last();}
            }
            Ok(true)
        })?;
    }
    Ok(terms.into_iter().collect())
}

pub(crate) fn check(db:&Connection)->Result<()> {
    sharing::forward::check(db)?;
    let (pending,stale):(i64,i64)=db.query_row("SELECT pending,stale FROM packed_state WHERE id=1",
        [],|r|Ok((r.get(0)?,r.get(1)?)))?;
    ensure!(db.query_row("SELECT ?1=(SELECT count(*) FROM fts_docsize)
        AND ?2=(SELECT count(*) FROM packed_dead)",params![pending,stale],|r|r.get::<_,bool>(0))?,
        "packed counters disagree");
    if crate::atlas_feed::unified(db)? {
        ensure!(pending==0 && stale==0 &&
            !db.prepare("SELECT 1 FROM packed_segments LIMIT 1")?.exists([])?,
            "duplicate positional index in a unified store");
        // Verify the canonical records even before a first publication
        // and in backups where derivative run files are absent.
        crate::atlas_source::load_range(db,1,i64::MAX,None,|_,_|Ok(()))?;
        return Ok(());
    }
    ensure!(!db.prepare(
        "SELECT 1 FROM packed_cost c LEFT JOIN packed_shared h USING(seg)
         WHERE c.shared!=coalesce(length(h.data),0) OR c.chunks!=coalesce(h.chunks,0)
         OR c.placements!=coalesce(h.placements,0) OR c.reused!=coalesce(h.reused,0)
         OR c.filters!=coalesce((SELECT sum(length(data)) FROM packed_routes WHERE seg=c.seg),0) LIMIT 1")?
         .exists([])?,"incorrect auxiliary index sizes");
    let has_offsets=db.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='packed_offsets'")?.exists([])?;
    let mut ids=db.prepare("SELECT id FROM docs ORDER BY id")?;
    let mut live=ids.query([])?;
    let mut previous=0;
    visit_maps(db, |seg,m|{
        ensure!(m.ids[0]>previous, "overlapping document ranges");
        previous=*m.ids.last().unwrap();
        for i in m.external_order() {
            let (id,len)=(m.ids[i],m.lengths[i]);
            if len==0 {continue;}
            ensure!(live.next()?.context("orphan posting")?.get::<_,i64>(0)?==id,"posting ID mismatch");
        }
        if seg!=0 {
            let mut counts=vec![0u32;m.ids.len()];
            let mut last=String::new();
            let reader=sharing::Reader::new(seg,m.ids.len());
            lexicon::lookup(db,seg,"",true,|term,df,data|{
                ensure!(term>last.as_str(),"unordered dictionary");
                last.clear();last.push_str(term);
                let posts=reader.positions(db,data)?;
                ensure!(posts.len()==df as usize,"invalid document frequency");
                for p in posts {
                    let i=p.doc as usize;
                    if m.lengths[i]>0 {
                        counts[i]=counts[i].checked_add(p.positions.len() as u32).context("position overflow")?;
                        ensure!(p.positions.iter().all(|&x| (x & 0x3fff_ffff)<m.lengths[i]),"bad position");
                    }
                }
                Ok(true)
            })?;
            ensure!(counts==m.lengths,"missing term positions");
            let extra:i64=if has_offsets {
                db.query_row("SELECT coalesce(sum(length(data)),0) FROM packed_offsets WHERE seg=?1",[seg],|r|r.get(0))?
            } else {0};
            ensure!(db.query_row("SELECT blocks=(SELECT count(*) FROM packed_blocks WHERE seg=?1)
                AND bytes=(SELECT sum(length(data)) FROM packed_blocks WHERE seg=?1)+
                          (SELECT length(data) FROM packed_maps WHERE seg=?1)+?2
                FROM packed_segments WHERE seg=?1",params![seg,extra],|r|r.get::<_,bool>(0))?,"segment size mismatch");
        }
        Ok(())
    })?;
    ensure!(live.next()?.is_none(),"document missing from index");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Store,Document};
    #[test]
    fn map_handles_gaps_and_varints() -> Result<()> {
        assert_eq!(document_len(&[0x82,0x2c,1,2])?,303);
        assert!(document_len(&[0x80,0x01,0x80]).is_err());
        let a=Map {ids:vec![4,6,7,i64::MAX], lengths:vec![2,4,202,181]};
        let mut packed=a.pack()?;
        let b=Map::unpack(&packed,4)?;
        assert_eq!(a.ids,b.ids);
        assert_eq!(a.lengths,b.lengths);
        packed[0]^=1;
        assert!(Map::unpack(&packed,4).is_err());
        Ok(())
    }

    fn page(n:i64)->Document {
        Document {url:format!("https://news.example/{n}"),title:format!("Report {n}"),
          text:format!("daily article {n} about the moon"),timestamp:100+n,..Default::default()}
    }

    #[test]
    fn pinned_maps_and_impacts_keep_live_deletions_and_detect_direct_repairs() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut writer=Store::open(dir.path(),None)?;
        writer.put_batch((1..=128).map(page).collect())?;
        writer.pack()?;
        let reader=Store::reader(dir.path())?;
        let seg:i64=writer.db.query_row("SELECT seg FROM packed_segments",[],|r|r.get(0))?;
        let terms=[Atom{terms:vec!["daily".into()],field:None,prefix:false}];
        let run=||search(&reader.db,&terms,&Expr::Atom(0),"",&[],200);
        assert!(crate::segments::open(&reader.db)?.is_none());
        let tx=reader.db.unchecked_transaction()?;
        let before=run()?;
        assert_eq!(before.len(),128);
        let first={
            let _guard=crate::segments::open(&tx)?.context("no cache scope")?;
            let m=Map::immutable(&tx,seg,true)?;
            assert!(Rc::ptr_eq(&m,&Map::immutable(&tx,seg,true)?));
            assert!(crate::segments::lookup(&tx,seg,"daily").is_some());
            m
        };
        writer.block(&page(7).url)?;
        assert_eq!(before,run()?);
        tx.commit()?;
        let tx=reader.db.unchecked_transaction()?;
        let after=run()?;
        assert_eq!(after.len(),127);
        assert!(after.iter().all(|r|r.0!=7));
        {
            let _guard=crate::segments::open(&tx)?.context("no cache scope")?;
            assert!(Rc::ptr_eq(&first,&Map::immutable(&tx,seg,true)?));
        }
        tx.commit()?;
        let broken=writer.db.unchecked_transaction()?;
        assert!(crate::segments::open(&broken)?.is_none());
        broken.execute("UPDATE packed_maps SET data=zeroblob(length(data))",[])?;
        broken.rollback()?;
        let tx=reader.db.unchecked_transaction()?;
        {
            let _guard=crate::segments::open(&tx)?.context("no cache scope")?;
            assert!(Rc::ptr_eq(&first,&Map::immutable(&tx,seg,true)?));
        }
        tx.commit()?;
        writer.db.execute("UPDATE packed_maps SET data=zeroblob(length(data))",[])?;
        let tx=reader.db.unchecked_transaction()?;
        let _guard=crate::segments::open(&tx)?.context("no cache scope")?;
        assert!(crate::segments::lookup(&tx,seg,"daily").is_none());
        assert!(Map::immutable(&tx,seg,true).is_err());
        Ok(())
    }

    #[test]
    fn signed_deltas_validate_unique_ids_and_preserve_range() -> Result<()> {
        let m=Map { ids:vec![4,7,10,19,i64::MAX], lengths:vec![20,31,42,53,64] };
        let (data,lens)=m.permuted(&[0,3,1,2,4])?;
        let n=Map::unpack(&data,5)?;
        assert_eq!(n.ids,[4,19,7,10,i64::MAX]);
        assert_eq!(n.lengths,[20,53,31,42,64]);
        assert_eq!(n.lengths,lens);
        assert_eq!(n.external_order().map(|d|n.ids[d]).collect::<Vec<_>>(), m.ids);
        for bad in [[0,2,1,2,4],[1,0,2,3,4],[0,2,4,1,3]] {
            assert!(m.permuted(&bad).is_err());
        }
        Ok(())
    }

    #[test]
    fn permuted_maps_preserve_filters_deletes_phrases_and_merge() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut store=Store::open(dir.path(),None)?;
        store.put_batch((1..=700).map(page).collect())?;
        let atoms=[Atom{terms:vec!["daily".into()],field:None,prefix:false}];
        let phrase=[Atom{terms:vec!["about".into(),"the".into(),"moon".into()],field:None,prefix:false}];
        let run=|db:&Connection| -> Result<_> {
            Ok((search(db,&atoms,&Expr::Atom(0)," AND d.id%3=?",&[Sql::Integer(2)],100)?,
                search(db,&phrase,&Expr::Atom(0),"",&[],100)?))
        };
        let before=run(&store.db)?;
        {
            // Manufacture a non-monotone segment independent of heuristics,
            // codec thresholds or the machine's configured trial budget.
            let db=&store.db;
            let mut map=tail(db,0,i64::MAX,None)?;
            map.ids[1..699].reverse();
            map.lengths[1..699].reverse();
            let mut by_term:BTreeMap<String,BTreeMap<u32,Vec<u32>>>=BTreeMap::new();
            let mut query=db.prepare("SELECT term,doc,col,offset FROM occurrences")?;
            let mut rows=query.query([])?;
            while let Some(row)=rows.next()? {
                let id:i64=row.get(1)?;
                let slot=map.ids.iter().position(|&i|i==id).unwrap() as u32;
                by_term.entry(row.get(0)?).or_default().entry(slot).or_default().push(coordinate(row)?);
            }
            drop(rows);
            drop(query);
            let seg=create(db,&map)?;
            let mut index=lexicon::Builder::new(db,seg)?;
            let mut routes=routing::Builder::new();
            for (term,docs) in by_term {
                let list:Vec<_>=docs.into_iter().map(|(doc,mut positions)|{
                    positions.sort_unstable();
                    Posting{doc,positions}
                }).collect();
                index.push(&term,list.len() as u32,&posting::encode(&list)?)?;
                routes.add(&term);
            }
            index.finish()?;
            publish(db,seg,(routes,map.pack()?))?;
            db.execute("INSERT INTO fts(fts) VALUES('delete-all')",[])?;
            db.execute("UPDATE packed_state SET pending=0,estimate=0 WHERE id=1",[])?;
            check(db)?;
            assert_eq!(before,run(db)?);
        }
        for doc in [1,2,101,300,700] {store.block(&page(doc).url)?;}
        store.put_batch((701..=750).map(page).collect())?;
        check(&store.db)?;
        let edited=run(&store.db)?;
        assert_ne!(before,edited);
        store.pack()?;
        check(&store.db)?;
        assert_eq!(edited,run(&store.db)?);
        Ok(())
    }

    #[test]
    fn streaming_top_k_matches_general_scoring_across_two_segments() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut store=Store::open(dir.path(),None)?;
        store.put_batch((1..=128).map(|n|{
            let mut doc=page(n);
            doc.text.push_str(&" extra".repeat(n as usize%11));
            if n%17==0 { doc.text.push_str(" rare"); }
            doc
        }).collect())?;
        let db=&store.db;
        assert_eq!(rollover(db,64,false)?,64);
        assert_eq!(stats(db)?["pending_documents"],64);
        check(db)?;
        db.execute("UPDATE packed_state SET estimate=?",[AUTO_ESTIMATE])?;
        maybe_seal(db)?;
        assert_eq!(stats(db)?["segments"],2);
        check(db)?;
        for (word,field) in [("daily",None),("rare",Some(0)),("report",Some(1)),
                             ("news",Some(2)),("absent",None)] {
            let atoms=[Atom{terms:vec![word.to_owned()],field,prefix:false}];
            for limit in [1,7,100] {
                let run=|expr:&Expr| search(db,&atoms,expr," AND (d.id>?)",&[Sql::Integer(5)],limit);
                let fast=run(&Expr::Atom(0))?;
                let general=run(&Expr::And(vec![Expr::Atom(0)]))?;
                assert_eq!(fast,general);
                if word!="absent" { assert!(!fast.is_empty()); }
            }
        }
        assert_eq!(pack(db)?["rewrites"],1);
        check(db)
    }

    #[test]
    fn filter_range_reuse_respects_gaps_and_tag_collisions() -> Result<()> {
        let db=Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE docs(id INTEGER PRIMARY KEY,lang TEXT);
             WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<255)
             INSERT INTO docs SELECT i,CASE WHEN i%2=1 THEN 'en' ELSE 'ar' END FROM ids WHERE i%5<>0;
             INSERT INTO docs SELECT id+65536,'en' FROM docs WHERE id%3<>0;"
        )?;
        let args=[Sql::Text("en".into())];
        let mut filter=Filter::new(&db, " AND d.lang IN (?)")?;
        for base in [0,65536,0] {
            for n in 1..256 {
                let i=(n*37)%256;
                let expected=i%5!=0 && if base==0 { i%2==1 } else { i%3!=0 };
                assert_eq!(filter.accepts(base+i,&args)?,expected);
            }
        }
        Ok(())
    }

    #[test]
    fn dense_filters_match_point_lookups_including_id_gaps()->Result<()> {
        let dir=tempfile::tempdir()?;
        let mut s=Store::open(dir.path(),None)?;
        s.put_batch((1..=700).map(page).collect())?;
        for i in [1,50,200,666] {s.block(&page(i).url)?;}
        s.pack()?;
        let terms=[Atom{terms:vec!["daily".into()],field:None,prefix:false}];
        let run=|expr:&Expr|search(&s.db,&terms,expr," AND (d.id%3=? AND d.id>=?)",
                                  &[Sql::Integer(2),Sql::Integer(25)],100);
        let dense=run(&Expr::Atom(0))?;
        let ordinary=run(&Expr::And(vec![Expr::Atom(0)]))?;
        assert_eq!(dense.len(),100);
        assert_eq!(dense,ordinary);
        Ok(())
    }

    #[test]
    fn split_unicode_token_keeps_prefix_and_does_not_block_packing() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut store=Store::open(dir.path(),None)?;
        let mut doc=page(1);
        doc.text=format!("{} visible", "界".repeat(12000));
        store.put_batch(vec![doc,page(2)])?;
        let db=&store.db;
        let words=vocabulary(db,"界界",8)?;
        assert_eq!(words.len(),1);
        pack(db)?;
        assert_eq!(vocabulary(db,"界界",8)?,words);
        let atom=Atom{terms:vec!["界界".into()],field:None,prefix:true};
        assert_eq!(search(db,&[atom],&Expr::Atom(0),"",&[],10)?.len(),1);
        check(db)
    }

    #[test]
    fn overlay_uses_global_statistics_and_loses_holes_on_publication()->Result<()> {
        let dir=tempfile::tempdir()?;
        let mut s=Store::open(dir.path(),None)?;
        let docs=|lo:i64,hi:i64| (lo..hi).map(|id| {
            let mut item=page(id);
            item.text.push_str(&" sand".repeat(id as usize%9));
            if id%5==0 {item.text.push_str(" rare");}
            item
        }).collect::<Vec<_>>();
        s.put_batch(docs(1,641))?;
        for hi in [128,256,384,512] { assert_eq!(rollover(&s.db,hi,false)?,128); }
        for id in [5,9,380,512,600] {s.block(&page(id).url)?;}
        let terms=["daily","rare"].map(|w| Atom{terms:vec![w.into()],field:None,prefix:false});
        let run=|db:&Connection| -> Result<_> {
            let tx=db.unchecked_transaction()?;
            let mut ranks=Vec::new();
            for expr in [Expr::Or(vec![Expr::Atom(0),Expr::Atom(1)]),
                         Expr::And(vec![Expr::Atom(0),Expr::Atom(1)])] {
                let fast=search(&tx,&terms,&expr,"",&[],101)?;
                let slow=search(&tx,&terms,&Expr::And(vec![expr.clone()]),"",&[],101)?;
                assert_eq!(fast,slow);
                let bounded=search_bounded(&tx,&terms,&expr,"",&[],101,10)?;
                assert_eq!(fast.len(),bounded.len());
                let boosted=|values:&[(i64,f64)]|{
                    let mut scores:Vec<_>=values.iter().map(|&(id,score)|
                        (id,score*(1.0+0.01*(id%21) as f64))).collect();
                    scores.sort_unstable_by(|a,b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                    scores.truncate(10);
                    scores
                };
                assert_eq!(boosted(&bounded),boosted(&fast));
                ranks.push(fast);
            }
            let phrase=[Atom{terms:vec!["the".into(),"moon".into()],field:None,prefix:false}];
            ranks.push(search(&tx,&phrase,&Expr::Atom(0),"",&[],800)?);
            tx.commit()?;
            Ok(ranks)
        };
        let first=run(&s.db)?;
        assert_eq!(first.last().unwrap().len(),635);
        assert_eq!(first,run(&s.db)?);
        s.block(&page(605).url)?;
        s.put_batch(docs(641,642))?;
        let after=run(&s.db)?;
        assert_ne!(first,after);
        s.pack()?;
        assert_eq!(after,run(&s.db)?);
        check(&s.db)
    }

    #[test]
    fn reclaim_prefers_retired_payload_over_slot_count()->Result<()> {
        let dir=tempfile::tempdir()?;
        let mut s=Store::open(dir.path(),None)?;
        let mut docs=(1..=200).map(page).collect::<Vec<_>>();
        docs[100].text.push_str(&" obsolete".repeat(6000));
        s.put_batch(docs)?;
        rollover(&s.db,100,false)?;
        rollover(&s.db,200,false)?;
        let second:i64=s.db.query_row("SELECT seg FROM packed_segments WHERE hi=200",[],|r|r.get(0))?;
        for id in 1..=14 {s.block(&page(id).url)?;}
        s.block(&page(101).url)?;
        assert_eq!(reclaim_candidate(&s.db,false,u64::MAX)?,Some(second));
        assert!(!compact_with_budget(&s.db,false,MERGE_FIXED+2)?);
        assert_eq!(stats(&s.db)?["segments"],2);
        assert!(compact_one(&s.db,false)?);
        check(&s.db)
    }

    #[test]
    fn snapshots_see_a_single_generation_and_rollback_is_atomic() -> Result<()> {
        let dir=tempfile::tempdir()?;
        let mut store=Store::open(dir.path(),None)?;
        store.put_batch((1..=64).map(page).collect())?;
        let db=&store.db;
        db.execute_batch("CREATE TRIGGER fail_pack BEFORE INSERT ON packed_blocks
            BEGIN SELECT raise(ABORT,'simulated storage failure'); END;")?;
        assert!(pack(db).is_err());
        assert!(!active(db)?);
        check(db)?;
        db.execute_batch("DROP TRIGGER fail_pack")?;
        let reader=Store::reader(dir.path())?;
        let snapshot=reader.db.unchecked_transaction()?;
        assert!(!active(&snapshot)?);
        assert_eq!(pack(db)?["sealed"],64);
        assert!(!active(&snapshot)?);
        assert_eq!(snapshot.query_row("SELECT count(*) FROM fts",[],|r| r.get::<_,i64>(0))?,64);
        snapshot.commit()?;
        assert!(active(&reader.db)?);
        check(db)?;
        for n in 1..=64 { store.block(&page(n).url)?; }
        check(&store.db)?;
        pack(&store.db)?;
        check(&store.db)?;
        assert!(!active(&store.db)?);
        Ok(())
    }
}

pub(crate) fn original_lengths(db:&Connection,max:usize)->Result<Vec<u32>> {
    if crate::atlas_feed::unified(db)? {return unified::lengths(db,max);}
    let mut out=vec![0;max+1];
    visit_maps(db,|_,m|{
        for (id,len) in m.ids.into_iter().zip(m.lengths) {
            if len==0 {continue}
            let slot=out.get_mut(usize::try_from(id)?).context("missing original ID")?;
            ensure!(*slot==0,"duplicate original ID");
            *slot=len;
        }
        Ok(())
    })?;
    Ok(out)
}

/// Weighted frequencies from the same matcher that scores lexical search.
/// Both callers hold a stable snapshot and require a packed index.
pub(crate) fn exact_weights(db:&Connection,word:&str)->Result<Vec<(u32,u32)>> {
    atom_weights(db,Atom{terms:vec![word.to_owned()],field:None,prefix:false})
}
fn atom_weights(db:&Connection,atom:Atom)->Result<Vec<(u32,u32)>> {
    let atoms=[atom];
    let routes=routing::Routes::new(db,&atoms)?;
    let mut list=Vec::new();
    visit_matches(db,&atoms,&Expr::Atom(0),&routes,None,|e| {
        ensure!(e.id>0 && e.freq.len()==1 && e.freq[0].0==0 && e.freq[0].1>0,
                "invalid exact weight");
        list.push((u32::try_from(e.id-1)?,e.freq[0].1));
        Ok(())
    })?;
    list.sort_unstable();
    Ok(list)
}

// The compact posting lists provide eligibility. For simple positive terms
// the compiled reference can also supply previously pruned candidates.
// Apply original document norms before selecting the candidate window.
pub(crate) fn frozen_scores(db:&Connection,atoms:&[Atom],expr:&Expr,limit:usize,
                            model:&crate::reference::Corpus)->Result<Vec<(i64,f64)>> {
    let _immutable=crate::segments::open(db)?;
    let direct=model.terms.iter().any(|t| t.direct.is_some());
    let flat=|nodes:&[Expr]| nodes.len()==atoms.len() &&
        nodes.iter().enumerate().all(|(i,e)|matches!(e,Expr::Atom(n) if *n==i));
    let union=match expr {
        Expr::Atom(0)=>atoms.len()==1,
        Expr::Or(nodes)=>flat(nodes),
        _=>false,
    };
    if direct && model.joint {
        let streams=model.terms.iter().map(|t|t.direct.as_deref().context("missing direct column"))
            .collect::<Result<Vec<_>>>()?;
        if union {return crate::blocks15::search(&streams,model,limit);}
        if matches!(expr,Expr::And(nodes) if flat(nodes)) {
            return crate::blocks15::intersect(&streams,model,limit);
        }
    }
    let mut candidates=BTreeMap::<i64,Vec<(usize,u32)>>::new();
    let (count,df)=if model.joint {
        let result=crate::joint::evaluate(db,atoms,expr,model)?;
        for hit in result.hits { candidates.insert(i64::from(hit.doc)+1,hit.frequencies); }
        (model.total,result.df.into_iter().map(u64::from).collect())
    } else if direct && union && atoms.iter().all(|a|a.field.is_none() && !a.prefix) {
        // A partially covered positive union still benefits from complete
        // columns. Never use this shortcut to certify an exclusion.
        let mut df=Vec::new();
        for (i,t) in model.terms.iter().enumerate() {
            let rows=if let Some(data)=&t.direct {
                crate::blocks15::decode(data,model)?
            } else {atom_weights(db,atoms[i].clone())?};
            df.push(rows.len() as u64);
            for (doc,weight) in rows {
                candidates.entry(i64::from(doc)+1).or_default().push((i,weight));
            }
        }
        (model.total,df)
    } else {
        let routes=routing::Routes::new(db,atoms)?;
        let (count,_,df)=visit_matches(db,atoms,expr,&routes,None,|e| {
            candidates.insert(e.id,e.freq);
            Ok(())
        })?;
        (count,df)
    };
    ensure!(count==model.total && df.len()==model.terms.len(),"stale corpus statistics");
    let mut idf=Vec::new();
    for (index,t) in model.terms.iter().enumerate() {
        idf.push(inverse_frequency(count,t.df.unwrap_or(df[index])));
        for (&doc,&weight) in &t.weights {
            let row=candidates.entry(doc).or_default();
            if let Some((_,tf))=row.iter_mut().find(|e|e.0==index) {
                *tf=weight;
            } else {
                row.push((index,weight));
                row.sort_unstable_by_key(|e|e.0);
            }
        }
    }
    let mut heap=BinaryHeap::<Ranked>::with_capacity(limit);
    for (id,row) in candidates {
        if model.exclude.iter().any(|&i|model.terms[i].contains(id)) { continue; }
        let norm=1.2*(0.25+0.75*model.len(id)? as f64/model.avg);
        let value=row.iter().map(|&(i,w)|idf[i]*saturation(w,norm)).sum();
        let candidate=Ranked(id,value);
        if heap.len()<limit {heap.push(candidate);}
        else if heap.peek().is_some_and(|x|candidate<*x) {
            *heap.peek_mut().unwrap()=candidate;
        }
    }
    Ok(heap.into_sorted_vec().into_iter().map(|Ranked(id,value)|(id,value)).collect())
}
