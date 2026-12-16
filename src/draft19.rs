//! Balanced draft / snapshot publication. SQL owns the active file list and
//! the URL ledger. Files become visible together with retirement of the input.
use super::*;
use crate::{atlas_source,store,draft_keys};

#[path = "ram_bootstrap.rs"]
pub(crate) mod ram_bootstrap;

const LIMIT:usize=32_768;
pub(crate) const ROLLING_LIMIT:usize=4_352;

// The RAM bootstrap installs this marker together with its first shard set.
// Both the supervisor and any newly spawned workers must agree after restart.
fn rolling(db:&Connection)->Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='draft_rolling'")?.exists([])?)
}

pub(crate) fn enabled(db:&Connection)->Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='draft_files'")?.exists([])?)
}
// Every run in a store has one format. Refuse unknown versions and
// never interpret an existing projected store as complete on an upgrade.
#[derive(Clone,Copy,Default,PartialEq,Eq)]
pub(crate) enum Format {
    #[default]
    Projected = 4,
    Positional = 5,
    Compressed = 6,
}
impl Format {
    pub(crate) fn is_exact(self)->bool { self!=Self::Projected }
}
pub(crate) fn snapshot_format(db:&Connection)->Result<Format> {
    match db.query_row("SELECT version FROM atlas_feed_meta WHERE id=1",[],|row|row.get::<_,i64>(0))? {
        4=>Ok(Format::Projected),
        5=>Ok(Format::Positional),
        6=>Ok(Format::Compressed),
        _=>bail!("unsupported snapshot format"),
    }
}
pub(crate) fn exact(db:&Connection)->Result<bool> {
    Ok(enabled(db)? && snapshot_format(db)?.is_exact())
}
pub(crate) fn init_exact(db:&Connection)->Result<()> {
    ensure!(enabled(db)? && dynamic(db)? && atlas_feed::published_bytes(db)?==0,
        "exact phrase search requires a new dynamic snapshot store");
    db.execute_batch("DROP TABLE atlas_feed_meta;
        CREATE TABLE atlas_feed_meta(id INTEGER PRIMARY KEY CHECK(id=1),version INTEGER NOT NULL CHECK(version=6));
        INSERT INTO atlas_feed_meta VALUES(1,6);
        CREATE TABLE draft_rolling(id INTEGER PRIMARY KEY CHECK(id=1));")?;
    Ok(())
}
pub(crate) fn init(db:&Connection)->Result<()> {
    db.execute_batch("
        DROP TABLE atlas_feed_meta;
        CREATE TABLE atlas_feed_meta(id INTEGER PRIMARY KEY CHECK(id=1),version INTEGER NOT NULL CHECK(version=4));
        INSERT INTO atlas_feed_meta VALUES(1,4);
        CREATE TABLE draft_files(first_id INTEGER PRIMARY KEY, file TEXT UNIQUE NOT NULL,
            ids BLOB NOT NULL, bytes INTEGER NOT NULL CHECK(bytes>0), tag TEXT NOT NULL);
        CREATE TABLE draft_dead(id INTEGER PRIMARY KEY);
        CREATE TABLE draft_space(id INTEGER PRIMARY KEY CHECK(id=1),reserved INTEGER NOT NULL CHECK(reserved>=0));
        INSERT INTO draft_space VALUES(1,0);
        CREATE VIEW draft_budget20 AS SELECT bytes AS budget, reserved
            FROM limits JOIN draft_space USING(id) WHERE id=1;
        CREATE TRIGGER draft_withdraw AFTER INSERT ON draft_dead BEGIN
            UPDATE atlas_clock SET invalidated=invalidated+1,rev=rev+1 WHERE id=1;
            INSERT OR IGNORE INTO atlas_pending VALUES(-1);
        END;")?;
    draft_keys::init(db)
}
// Fresh 0.20a stores share a single limit. Presence of the view is the
// durable policy marker, so reopening a 0.19a store never silently changes
// its on-disk contract. The view costs no additional b-tree.
pub(crate) fn dynamic(db:&Connection)->Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='view' AND name='draft_budget20'")?.exists([])?)
}
fn budget(db:&Connection)->Result<u64> {
    Ok(db.query_row("SELECT bytes FROM limits WHERE id=1",[],|r|r.get::<_,i64>(0))?.try_into()?)
}
pub(crate) fn reserved(db:&Connection)->Result<u64> {
    Ok(db.query_row("SELECT reserved FROM draft_space",[],|r|r.get::<_,i64>(0))?.try_into()?)
}
fn slots(db:&Connection)->Result<(u64,u64,bool)> {
    let size=budget(db)?;
    if !dynamic(db)? {return Ok((size/2,size/2,false));}
    let sql=store::used(db)?.saturating_add(reserved(db)?);
    Ok((size.saturating_sub(sql),size.saturating_sub(atlas_feed::published_bytes(db)?),true))
}

// Bound the transient checkpoint, including a pinned WAL. Dirty pages stay
// in the writer until the admission check (cache_spill=off). In the worst
// case each page is written once into a new WAL frame while the previous
// WAL remains pinned. Reserve the WAL header, frame headers, index growth
// and a handful of additional frames for manifest/cleanup transactions.
// A failed check is inside the transaction, before the manifest switch.
fn sql_peak(db:&Connection,dir:&Path)->Result<u64> {
    let page=store::pragma(db,"page_size")?;
    let count=store::pragma(db,"page_count")?;
    let checkpoint=(count*page).saturating_sub(dir.join(store::DB).metadata()?.len());
    let frames=count+8;
    let wal=32+frames*(page+24);
    let shm=frames.div_ceil(4000)*32768;
    Ok(store::file_bytes(dir)?.saturating_add(checkpoint).saturating_add(wal).saturating_add(shm))
}

// An append writes several shards inside one SQLite transaction. A crash
// rolls back that transaction, including any reservation it could have made.
// Persist an empty marker under publish.lock before creating the first shard.
const APPEND_MARKER:&str=".sift-append-21";

fn append_pending(root:&Path)->Result<bool> {
    match root.join(APPEND_MARKER).symlink_metadata() {
        Ok(info)=>{
            ensure!(info.is_file() && info.len()==0,"invalid Atlas append marker");
            Ok(true)
        }
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(false),
        Err(e)=>Err(e.into()),
    }
}

fn mark_append(root:&Path)->Result<()> {
    File::create_new(root.join(APPEND_MARKER))?.sync_all()?;
    sync_dir(root)
}

// Only after a durable manifest switch or successful orphan cleanup. Sync
// the retirements first so a crash cannot free their space prematurely.
fn clear_append(root:&Path)->Result<()> {
    if append_pending(root)? {
        sync_dir(root)?;
        fs::remove_file(root.join(APPEND_MARKER))?;
        sync_dir(root)?;
    }
    Ok(())
}

// An interrupted initial bootstrap has no manifest. An interrupted append
// can leave a valid nonempty manifest plus unreferenced files. Only those
// two cases require a scan. Never discount unretired ranges or reservations
// for stages whose payload has yet to reach its full size.
fn atlas_charge(dir:&Path,active:u64,staged:u64)->Result<u64> {
    let accounted=active.saturating_add(staged);
    let root=dir.join(ROOT);
    if accounted!=0 && !append_pending(&root)? {return Ok(accounted);}
    if !root.try_exists()? {return Ok(accounted);}
    ensure!(root.symlink_metadata()?.is_dir(),"invalid snapshot directory");
    let mut total=0u64;
    for entry in fs::read_dir(root)? {
        let entry=entry?;
        if !generation(&entry.file_name().to_string_lossy()) {continue;}
        let file=entry.path().join("0000/atlas.sft");
        if file.try_exists()? {total=total.saturating_add(file.symlink_metadata()?.len());}
    }
    Ok(total.max(accounted))
}

pub(crate) fn dynamic_room(db:&Connection,dir:&Path,size:u64)->Result<u64> {
    headroom(db,dir,size,0)
}

fn publication_room(db:&Connection,dir:&Path,size:u64)->Result<u64> {
    headroom(db,dir,size,crate::volume::reusable(dir)?)
}

fn headroom(db:&Connection,dir:&Path,size:u64,reusable:u64)->Result<u64> {
    let sql=sql_peak(db,dir)?;
    let atlas=atlas_charge(dir,atlas_feed::published_bytes(db)?,reserved(db)?)?;
    let growth=sql.saturating_sub(store::file_bytes(dir)?);
    let physical=crate::volume::room(dir)?.saturating_sub(growth);
    if physical==0 {return Ok(0);}
    Ok(size.saturating_sub(atlas).saturating_sub(sql.saturating_sub(reusable))
        .min(physical.saturating_add(reusable)))
}

// The in-memory bootstrap uses the separately bounded RAM pager and does
// not consume disk headroom until it has actual encoded shards to publish.
pub(crate) fn memory_stage(db:&Connection)->Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM pragma_database_list WHERE name='main' AND file=''")?.exists([])?)
}
pub(crate) fn writer_pool(db:&Connection,dir:&Path,size:u64)->Result<u64> {
    if !dynamic(db)? {return Ok(workspace(size/2).saturating_sub(reserved(db)?));}
    if memory_stage(db)? {return Ok(store::pragma(db,"max_page_count")?*store::pragma(db,"page_size")?);}
    if dynamic_room(db,dir,size)?==0 {return Ok(0);}
    Ok(size.saturating_sub(atlas_feed::published_bytes(db)?).saturating_sub(reserved(db)?))
}

fn bootstrap_room(db:&Connection,dir:&Path,size:u64,bytes:u64)->Result<()> {
    ensure!(budget(db)?==size,"storage budget changed, retry bootstrap");
    let available=if dynamic(db)? {dynamic_room(db,dir,size)?}
        else {workspace(size/2).saturating_sub(store::file_bytes(dir)?)};
    crate::volume::require(dir,bytes)?;
    ensure!(bytes<=available,"RAM snapshot exceeds draft budget");
    Ok(())
}

// The Atlas clock must already describe the *next* manifest. During a
// swap the reservation is transferred to the retired files until unlink.
// For a legacy bootstrap the old combined half-slot check still applies.
pub(crate) fn commit_room(db:&Connection,dir:&Path,unretired:u64)->Result<()> {
    let size=budget(db)?;
    let active=atlas_feed::published_bytes(db)?;
    if dynamic(db)? {
        let peak=sql_peak(db,dir)?;
        crate::volume::require(dir,peak.saturating_sub(store::file_bytes(dir)?))?;
        ensure!(peak.saturating_add(atlas_charge(dir,active,unretired)?)<=size,
            "insufficient space for snapshot, unretired ranges and WAL checkpoint");
    } else {
        ensure!(store::file_bytes(dir)?.max(store::used(db)?).saturating_add(active)<=size/2,
            "RAM publication exceeds slot budget");
    }
    Ok(())
}

// Reserve only after encoding. A crawling writer takes the same SQLite
// write lock before admission. A crash leaves a conservative reservation
// until the supervisor has removed the abandoned stage.
fn reserve(writer:&mut Store,bytes:u64)->Result<()> {
    let dir=&writer.dir;
    let tx=writer.db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    ensure!(reserved(&tx)?==0,"draft workspace already reserved");
    let size=budget(&tx)?;
    ensure!(size==writer.budget,"storage budget changed during draft compilation");
    if dynamic(&tx)? {
        ensure!(bytes<=publication_room(&tx,dir,size)?,"insufficient shared draft workspace");
    } else {
        ensure!(store::file_bytes(dir)?.saturating_add(bytes)<=workspace(size/2),
            "insufficient draft workspace");
    }
    tx.execute("UPDATE draft_space SET reserved=?",[i64::try_from(bytes)?])?;
    tx.commit()?;
    Ok(())
}
pub(crate) fn workspace(cap:u64)->u64 {
    // Pre-0.20a stores retain the original fixed split and headroom.
    cap-(cap/8).min(256<<20)
}
pub(crate) fn status(db:&Connection)->Result<Value> {
    let (seq,invalid,bytes,queue,n):(i64,i64,i64,i64,i64)=db.query_row(
        "SELECT published,invalidated,bytes,(SELECT count(*) FROM atlas_pending),
            (SELECT count(*) FROM draft_files) FROM atlas_clock WHERE id=1",[],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let (active_cap,draft_cap,elastic)=slots(db)?;
    let format=snapshot_format(db)?;
    Ok(json!({"publication":seq,"invalidations":invalid,"bytes":bytes,
        "pending_ranges":queue,"published_ranges":n,"dynamic_budget":elastic,"active_slot_bytes":active_cap,
        "draft_slot_bytes":draft_cap,"draft_reserved_bytes":reserved(db)?,"snapshot_swap":true,
        "rolling":rolling(db)?,"exact_phrases":format.is_exact(),"snapshot_version":format as i64,
        "compressed_positions":format==Format::Compressed}))
}

type Runs=Vec<(String,Vec<i64>)>;
fn each_file(db:&Connection,mut visit:impl FnMut(String,Vec<i64>)->Result<()>)->Result<()> {
    let mut stmt=db.prepare("SELECT first_id,file,ids FROM draft_files ORDER BY first_id")?;
    let mut rows=stmt.query([])?;
    let mut last=0;
    while let Some(row)=rows.next()? {
        let first:i64=row.get(0)?;
        let name:String=row.get(1)?;
        ensure!(name.strip_suffix("/0000/atlas.sft").is_some_and(generation),"invalid snapshot name");
        let raw=zstd::bulk::decompress(row.get_ref(2)?.as_blob()?,8*LIMIT)?;
        ensure!(!raw.is_empty() && raw.len()%8==0,"invalid snapshot map");
        let mut ids=Vec::with_capacity(raw.len()/8);
        let mut id=0i64;
        for chunk in raw.chunks_exact(8) {
            id=id.checked_add(i64::from_le_bytes(chunk.try_into()?)).context("snapshot id overflow")?;
            ensure!(id>last,"overlapping snapshot ids");
            ids.push(id);
            last=id;
        }
        ensure!(ids[0]==first,"incorrect first snapshot id");
        visit(name,ids)?;
    }
    Ok(())
}
pub(crate) fn files(db:&Connection)->Result<Runs> {
    let mut result=Vec::new();
    each_file(db,|name,ids|{result.push((name,ids));Ok(())})?;
    Ok(result)
}
fn withdrawn(db:&Connection)->Result<BTreeSet<i64>> {
    let mut stmt=db.prepare("SELECT id FROM draft_dead")?;
    let ids=stmt.query_map([],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}
fn metadata(db:&Connection,path:&str)->Result<(u64,String)> {
    let (bytes,tag)=db.query_row("SELECT bytes,tag FROM draft_files WHERE file=?",[path],|r|Ok((r.get::<_,i64>(0)?,r.get(1)?)))?;
    Ok((bytes.try_into()?,tag))
}
fn validate_file(root:&Path,path:&str,bytes:u64,tag:Option<&str>)->Result<()> {
    let file=root.join(path);
    let parent=file.parent().context("missing snapshot directory")?;
    ensure!(root.symlink_metadata()?.is_dir() && parent.parent().unwrap().symlink_metadata()?.is_dir()
        && parent.symlink_metadata()?.is_dir(),"invalid snapshot directory");
    let info=file.symlink_metadata()?;
    ensure!(info.is_file() && info.len()==bytes,"missing or truncated active Atlas snapshot");
    if let Some(tag)=tag {
        let mut hash=blake3::Hasher::new();
        std::io::copy(&mut File::open(file)?,&mut hash)?;
        ensure!(hash.finalize().to_hex().as_str()==tag,"Atlas snapshot integrity mismatch");
    }
    Ok(())
}
pub(crate) fn check(db:&Connection,dir:&Path)->Result<Value> {
    let _guard=if db.is_autocommit(){Some(db.unchecked_transaction()?)}else{None};
    let root=dir.join(ROOT);
    let mut invalidations=db.prepare("SELECT id FROM draft_dead ORDER BY id")?;
    let mut withdrawn=invalidations.query_map([],|row|row.get::<_,i64>(0))?;
    let mut next=withdrawn.next().transpose()?;
    let mut verifier=draft_keys::Verifier::new(db)?;
    let format=snapshot_format(db)?;
    let (mut total,mut count)=(0u64,0usize);
    each_file(db,|name,ids| {
        let (bytes,tag)=metadata(db,&name)?;
        validate_file(&root,&name,bytes,Some(&tag))?;
        total=total.checked_add(bytes).context("oversized snapshot")?;
        count+=1;
        let path=root.join(name);
        let identity=match format {
            Format::Projected=>atlas16::draft_identity(&path,&ids)?,
            Format::Positional=>atlas16::exact::identity(&path,ids)?,
            Format::Compressed=>atlas16::compact25::identity(&path,ids)?,
        };
        for row in identity {
            ensure!(next.is_none_or(|id|id>=row.0),"stray snapshot withdrawal");
            if next==Some(row.0) {next=withdrawn.next().transpose()?;}
            else {verifier.push(&row)?;}
        }
        Ok(())
    })?;
    ensure!(next.is_none(),"unmatched snapshot withdrawal");
    ensure!(total==atlas_feed::published_bytes(db)?,"wrong published snapshot size");
    let (documents,identity)=verifier.finish()?;
    let (active_cap,draft_cap,elastic)=slots(db)?;
    Ok(json!({"integrity":"ok","draft_identity":identity,"draft_documents":documents,
        "draft_files":count,"dynamic_budget":elastic,"active_slot_bytes":active_cap,"draft_slot_bytes":draft_cap,
        "rolling":rolling(db)?,"exact_phrases":format.is_exact(),"snapshot_version":format as i64,
        "compressed_positions":format==Format::Compressed}))
}

// Combine contiguous runs only. A sparse replacement has a new id at the
// tail, so old readers can always mask stale versions without renumbering.
fn group(runs:&[(String,Vec<i64>)],dead:&BTreeSet<i64>,tail:bool,rolling:bool)->std::ops::Range<usize> {
    let limit=if rolling {ROLLING_LIMIT} else {LIMIT};
    // Defer rewriting a large base until the tail carries comparable
    // weight or enough old rows are reclaimable.
    let mut start=if !rolling && tail && runs.len()>=3 && runs[0].1.len()>4096
        && dead.len()<runs[0].1.len()/4
        && runs[1..].iter().map(|r|r.1.len()).sum::<usize>()<runs[0].1.len()/2 {1} else {0};
    while start<runs.len() {
        let (mut n,mut end,mut retired)=(0,start,0);
        while end<runs.len() {
            let ids=&runs[end].1;
            // Count all input rows in a rolling replacement, including
            // tombstones. Always consume the first file, even if a legacy
            // file exceeds the new target. It can only be rewritten alone.
            let live=ids.iter().filter(|id|!dead.contains(*id)).count();
            let rows=if rolling {ids.len()} else {live};
            if end>start && n+rows>limit {break;}
            // Avoid rewriting an otherwise clean base range merely to
            // absorb a tiny recrawl. A dirty range is being rebuilt anyway.
            // An explicit compaction may still fill a shard exactly.
            if rolling && retired==0 && n>limit/2 && rows<n/4
                && (tail || n+rows<limit) {break;}
            retired+=ids.len()-live;
            n+=rows;
            end+=1;
        }
        // A rolling base can naturally have many files. Their count alone
        // must never trigger repeated rewrites of a clean single shard.
        // Background work defers sparse withdrawals until a quarter of the
        // rows can be reclaimed. Explicit compaction drains every tombstone.
        let dirty=retired>0 && (!rolling || !tail || retired*4>=n);
        if dirty || end>start+1 {return start..end;}
        start=end;
    }
    0..0
}
// A live range's retired bytes cannot be spent before its replacement
// commits. Rank eligible ranges using a linear estimate for the still-live
// portion. Prefer feasible work and maximize reclaimed bytes per scratch
// byte without floating point. The actual encoding is still hard-checked.
fn choose(root:&Path,db:&Connection,runs:&Runs,dead:&BTreeSet<i64>,tail:bool,rolling:bool,
          allowance:u64)->Result<std::ops::Range<usize>> {
    let format=snapshot_format(db)?;
    let mut skipped=0;
    while skipped<runs.len() {
        let group=choose_rows(db,&runs[skipped..],dead,tail,rolling,allowance)?;
        let start=skipped+group.start;
        let end=skipped+group.end;
        if group.len()<=1 {return Ok(start..end);}
        let count=match format {
            Format::Projected=>return Ok(start..end),
            Format::Positional=>atlas16::exact::merge_prefix(root,&runs[start..end])?,
            Format::Compressed=>atlas16::compact25::merge_prefix(root,&runs[start..end])?,
        };
        if count>1 || runs[start].1.iter().any(|id|dead.contains(id)) {
            return Ok(start..start+count);
        }
        // A single clean range cannot be made smaller by merging it
        // with itself. Continue looking for work further down the tail.
        skipped=start+1;
    }
    Ok(0..0)
}

fn choose_rows(db:&Connection,runs:&[(String,Vec<i64>)],dead:&BTreeSet<i64>,tail:bool,rolling:bool,
          allowance:u64)->Result<std::ops::Range<usize>> {
    let first=group(runs,dead,tail,rolling);
    if !rolling || !dynamic(db)? || first.is_empty() || dead.is_empty() {return Ok(first);}
    let mut best=first.clone();
    let mut score:Option<(bool,u64,u64)>=None;
    let mut start=first.start;
    for _ in 0..64 {
        let rel=group(&runs[start..],dead,tail,true);
        if rel.is_empty() {break;}
        let candidate=start+rel.start..start+rel.end;
        start=candidate.end;
        let (mut size,mut gain)=(0u64,0u64);
        for (name,ids) in &runs[candidate.clone()] {
            let bytes=metadata(db,name)?.0;
            let lost=dead.range(ids[0]..=ids[ids.len()-1])
                .filter(|id|ids.binary_search(id).is_ok()).count() as u128;
            size=size.saturating_add(bytes);
            gain=gain.saturating_add((u128::from(bytes)*lost/ids.len() as u128) as u64);
        }
        let cost=size.saturating_sub(gain);
        let fits=cost<=allowance;
        let better=match score {
            None=>true,
            Some((prior,benefit,scratch)) if fits==prior=>{
                let x=u128::from(gain)*(u128::from(scratch)+1);
                let y=u128::from(benefit)*(u128::from(cost)+1);
                x>y || (x==y && cost<scratch)
            }
            Some(_)=>fits,
        };
        if better {best=candidate;score=Some((fits,gain,cost));}
    }
    Ok(best)
}

pub(super) fn build(dir:&Path,bucket:i64,stage:&Path,allowance:u64)->Result<Value> {
    let mut s=Store::publisher(dir)?;
    let tx=s.db.unchecked_transaction()?;
    let rolling=rolling(&tx)?;
    let format=snapshot_format(&tx)?;
    let invalidated=tx.query_row("SELECT invalidated FROM atlas_clock WHERE id=1",[],|r|r.get(0))?;
    let (ids,data)=if bucket==-1 {
        let mut ids=Vec::<i64>::new();
        let mut digests=Vec::new();
        let mut signals=Vec::new();
        {
            let mut stmt=tx.prepare("SELECT d.id,d.digest,coalesce(r.seo,0.0),coalesce(r.pagerank,0.0),d.size
                FROM docs d LEFT JOIN ranks r ON r.id=d.id ORDER BY d.id LIMIT ?")?;
            let limit=if rolling {ROLLING_LIMIT} else {LIMIT};
            let mut rows=stmt.query([limit as i64])?;
            let mut size=0u64;
            while let Some(row)=rows.next()? {
                size+=u64::try_from(row.get::<_,i64>(4)?)?;
                if size>128<<20 && !ids.is_empty() {break;}
                ids.push(row.get(0)?);
                digests.push(row.get_ref(1)?.as_blob()?.try_into()?);
                signals.push((row.get(2)?,row.get(3)?));
            }
        }
        ensure!(!ids.is_empty(),"draft changed before compilation");
        let mut docs=Vec::with_capacity(ids.len());
        atlas_source::load_range(&tx,ids[0],*ids.last().unwrap(),None,|id,doc|{
            ensure!(ids.get(docs.len())==Some(&id),"draft document mismatch");
            docs.push(doc);
            Ok(())
        })?;
        tx.commit()?;
        // A large or unusually diverse capture can hit a codec bound
        // before the row limit. Publish a smaller prefix in that case.
        let mut n=ids.len();
        loop {
            let result=match format {
                Format::Projected=>atlas16::encode_draft(&docs[..n],&digests[..n],&signals[..n]),
                Format::Positional=>atlas16::exact::encode(&docs[..n],&digests[..n],&signals[..n]),
                Format::Compressed=>atlas16::compact25::encode(&docs[..n],&digests[..n],&signals[..n]),
            };
            match result {
                Ok(data) if data.len() as u64<=allowance || n==1 => {
                    ids.truncate(n);
                    break (ids,data);
                }
                Err(e) if n==1 || !e.to_string().starts_with("split ") =>return Err(e),
                _=>n/=2,
            }
        }
    } else {
        ensure!(bucket==-2 || bucket==-3,"unrecognized draft request");
        let runs=files(&tx)?;
        let dead=withdrawn(&tx)?;
        let mut parts=Vec::new();
        for (name,ids) in &runs[choose(&dir.join(ROOT),&tx,&runs,&dead,bucket==-3,rolling,allowance)?] {
            let (bytes,tag)=metadata(&tx,name)?;
            validate_file(&dir.join(ROOT),name,bytes,Some(&tag))?;
            parts.push((dir.join(ROOT).join(name),ids.clone()));
        }
        ensure!(!parts.is_empty(),"no draft files to compact");
        tx.commit()?;
        match format {
            Format::Projected=>atlas16::merge_drafts(&parts,&dead)?,
            Format::Positional=>atlas16::exact::merge(&parts,&dead)?,
            Format::Compressed=>atlas16::compact25::merge(&parts,&dead)?,
        }
    };
    let compiled=if bucket==-1 {ids.len()} else {0};
    let mut manifest=Manifest{invalidated,..Default::default()};
    if !ids.is_empty() {
        let bytes=data.len() as u64;
        ensure!(bytes<=allowance,"snapshot exceeds remaining slot capacity");
        let name=stage.file_name().unwrap().to_str().context("invalid stage name")?;
        let path=stage.join("0000");
        fs::create_dir(&path)?;
        reserve(&mut s,bytes)?;
        let mut out=crate::volume::stage(dir,&path.join("atlas.sft"),bytes)?;
        out.write_all(&data)?;
        out.sync_all()?;
        sync_dir(&path)?;
        manifest.token=blake3::hash(&data).to_hex().to_string();
        manifest.parts.push(Part{file:format!("{name}/0000/atlas.sft"),ids,bytes,..Default::default()});
        manifest.recount();
    }
    Ok(json!({"manifest":manifest,"compiled":compiled}))
}

fn install(db:&Connection,part:&Part,tag:&str)->Result<()> {
    let mut prev=0;
    let mut raw=Vec::with_capacity(part.ids.len()*8);
    for &id in &part.ids {
        ensure!(id>prev,"unsorted draft ids");
        raw.extend_from_slice(&(id-prev).to_le_bytes());
        prev=id;
    }
    db.execute("INSERT INTO draft_files VALUES(?,?,?,?,?)",
        params![part.ids[0],part.file,zstd::bulk::compress(&raw,5)?,i64::try_from(part.bytes)?,tag])?;
    Ok(())
}
fn retire(db:&Connection,ids:&[i64])->Result<()> {
    let hi=*ids.last().context("empty draft")?;
    let rows={
        let mut stmt=db.prepare(&store::urls::expand(db,
            "SELECT d.id,d.url,d.digest,d.timestamp FROM docs d WHERE d.id<=? ORDER BY d.id")?)?;
        let mut q=stmt.query([hi])?;
        let mut v=Vec::new();
        while let Some(row)=q.next()? {
            v.push((row.get(0)?,row.get(1)?,row.get_ref(2)?.as_blob()?.try_into()?,row.get(3)?));
        }
        v
    };
    ensure!(rows.iter().map(|r|r.0).eq(ids.iter().copied()),"draft input changed");
    draft_keys::insert(db,&rows)?;
    if db.prepare("SELECT 1 FROM docs WHERE id>? LIMIT 1")?.exists([hi])? {
        crate::book::retire(db,ids)?;
    } else {
        db.execute("DELETE FROM atlas_books",[])?;
    }
    ensure!(db.execute("DELETE FROM docs WHERE id<=?",[hi])?==ids.len(),"incomplete draft retirement");
    db.execute_batch("DELETE FROM atlas_versions WHERE bucket NOT IN (SELECT DISTINCT (id-1)/4096 FROM docs);
        DELETE FROM atlas_pending;
        INSERT INTO atlas_pending SELECT bucket FROM atlas_versions;
        DELETE FROM atlas_touches;
        DELETE FROM atlas_invalidations;")?;
    Ok(())
}
fn reclaim(db:&Connection,stop:&AtomicBool)->Result<()> {
    let free:i64=db.query_row("PRAGMA freelist_count",[],|r|r.get(0))?;
    for _ in 0..(free+255)/256 {
        if stop.load(Relaxed) {break;}
        let mut vacuum=db.prepare("PRAGMA incremental_vacuum(256)")?;
        let mut moved=vacuum.query([])?;
        let mut count=0;
        while moved.next()?.is_some() {count+=1;}
        if count<256 {break;}
    }
    let _=db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    Ok(())
}
// A crash can leave enough space reserved to block the background
// publisher itself. Retire only non-manifest stages under publish.lock,
// before reserve provisioning and before the pressure controller starts.
pub(crate) fn recover(s:&Store)->Result<()> {
    if !enabled(&s.db)? {return Ok(());}
    let root=s.dir.join(ROOT);
    if !root.try_exists()? {return Ok(());}
    ensure!(root.symlink_metadata()?.is_dir(),"invalid snapshot directory");
    if reserved(&s.db)?==0 && !append_pending(&root)? && atlas_feed::published_bytes(&s.db)?>0 {
        return Ok(());
    }
    let Ok(_lock)=lock(&root.join("publish.lock")) else {return Ok(());};
    crate::live::location::recheck(&s.dir)?;
    each_file(&s.db,|name,_|validate_file(&root,&name,metadata(&s.db,&name)?.0,None))?;
    cleanup(&s.db,&root)
}
fn cleanup(db:&Connection,root:&Path)->Result<()> {
    let mut stmt=db.prepare("SELECT file FROM draft_files")?;
    let keep=stmt.query_map([],|r|r.get::<_,String>(0))?
        .map(|s|s.map(|s|s.split('/').next().unwrap().to_owned()))
        .collect::<rusqlite::Result<_>>()?;
    clean(root,&keep)?;
    clear_append(root)?;
    if reserved(db)?!=0 {
        // Make retirement durable before giving these bytes back to writers.
        sync_dir(root)?;
        db.execute("UPDATE draft_space SET reserved=0 WHERE reserved<>0",[])?;
    }
    Ok(())
}
pub(super) fn pass(s:&Store,root:&Path,slot:&mut Slot,timeout:u64,stop:&AtomicBool,compact:bool,maintenance:bool)->Result<Value> {
    let db=&s.db;
    let rolling=rolling(db)?;
    let elastic=dynamic(db)?;
    let high:i64=db.query_row("SELECT coalesce(max(id),0) FROM docs",[],|r|r.get(0))?;
    let starts=slot.starts;
    let mut publication_peak_bytes=0u64;
    let mut max_snapshot_overlap_bytes=0u64;
    let (mut compiled,mut rebuilt,mut compacted)=(0,0usize,0);
    for (name,_) in files(db)? {validate_file(root,&name,metadata(db,&name)?.0,None)?;}
    cleanup(db,root)?;
    loop {
        ensure!(!stop.load(Relaxed),"shutdown requested");
        if maintenance && crate::volume::wal_high(&s.dir)? {break;}
        let mut append=db.prepare("SELECT 1 FROM docs WHERE id<=? LIMIT 1")?.exists([high])?;
        let size=budget(db)?;
        ensure!(size==s.budget,"storage budget changed, retry refresh");
        let active=atlas_feed::published_bytes(db)?;
        let cap=size/2;
        let pressure=if elastic {dynamic_room(db,&s.dir,size)?<(size/16).min(256<<20)}
            else {active>=cap-cap/8};
        // The old split could reclaim a full range in its second slot.
        // A shared budget can fit a small replacement even when it cannot
        // hold two copies of that range. Publish accepted edits first.
        if !elastic && append && compacted==0 && (pressure || compact)
            && db.prepare("SELECT 1 FROM draft_dead LIMIT 1")?.exists([])? {
            append=false;
        }
        let room=if elastic {publication_room(db,&s.dir,size)?} else {u64::MAX};
        let mut replacing=Vec::new();
        let mut freed=0;
        let epoch:i64=db.query_row("SELECT invalidated FROM atlas_clock WHERE id=1",[],|r|r.get(0))?;
        let tail=maintenance && !pressure && !compact;
        if !append {
            // A best-effort pressure merge must never turn a successful
            // edit into a failed refresh. Explicit compaction still reports
            // insufficient workspace after publishing the pending edits.
            if elastic && pressure && !compact && compiled>0 {break;}
            if maintenance && (compacted>0 || (!pressure && !compact &&
                db.prepare("SELECT 1 FROM docs WHERE id>? LIMIT 1")?.exists([high])?)) {break;}
            let runs=files(db)?;
            if compact || pressure || (maintenance && runs.len()>=10) {
                for (name,_) in &runs[choose(root,db,&runs,&withdrawn(db)?,tail,rolling,room)?] {
                    freed+=metadata(db,name)?.0;
                    replacing.push(name.clone());
                }
            }
            if replacing.is_empty() {break;}
        }
        let name:String=db.query_row("SELECT 'gen-'||lower(hex(randomblob(16)))",[],|r|r.get(0))?;
        let job=Job{bucket:if append {-1} else if tail {-3} else {-2},name,full:!append};
        if append {db.execute("DELETE FROM atlas_touches",[])?;}
        // Old ranges remain on disk until the new transaction commits.
        // Never credit their eventual deletion towards this reservation.
        let allowance=if elastic {room} else {
            cap.saturating_sub(active.saturating_sub(freed))
                .min(workspace(cap).saturating_sub(store::file_bytes(&s.dir)?))
        };
        let path=root.join(&job.name);
        fs::create_dir(&path)?;
        let publish=(|| -> Result<()> {
            File::create_new(path.join(".sift-stage"))?.sync_all()?;
            sync_dir(&path)?;
            sync_dir(root)?;
            let out=slot.run(&s.dir,&job,allowance,timeout,stop)?;
            let m=out.manifest;
            ensure!((append || m.invalidated==epoch) && m.parts.len()<=1 && (!append || !m.parts.is_empty()),
                "snapshot inputs changed, retry refresh");
            if let Some(p)=m.parts.first() {
                ensure!(p.file==format!("{}/0000/atlas.sft",job.name) && !p.ids.is_empty()
                    && p.bytes==m.bytes && p.bytes<=allowance,"invalid draft worker output");
                if append && !maintenance && !compact && !pressure &&
                    p.ids.last().is_some_and(|&id|id>=high) {
                    slot.finish_input();
                }
                validate_file(root,&p.file,p.bytes,Some(&m.token))?;
            }
            sync_dir(&path)?;
            sync_dir(root)?;
            ensure!(!stop.load(Relaxed),"shutdown requested");
            let tx=db.unchecked_transaction()?;
            tx.execute("UPDATE atlas_clock SET published=published+1,rev=rev+1",[])?;
            ensure!(reserved(&tx)?==m.bytes && budget(&tx)?==size,"draft reservation changed");
            if append {
                let ids=&m.parts[0].ids;
                ensure!(!tx.prepare("SELECT 1 FROM atlas_touches WHERE id<=? LIMIT 1")?.exists([ids[ids.len()-1]])?,
                    "draft changed during build, retry refresh");
                retire(&tx,ids)?;
            } else {
                // Older in-memory readers intersect their ids with the new
                // publication when this epoch changes. Tombstones outside
                // the replaced ranges still belong to active files.
                let kept=m.parts.first().map_or(&[][..],|p|p.ids.as_slice());
                let dead=withdrawn(&tx)?;
                let mut prune=tx.prepare_cached("DELETE FROM draft_dead WHERE id=?")?;
                for (file,ids) in files(&tx)? {
                    if replacing.contains(&file) {
                        for id in dead.range(ids[0]..=ids[ids.len()-1]) {
                            // A concurrent withdrawal of a kept id is still
                            // binding on the newly encoded generation.
                            if kept.binary_search(id).is_err() {prune.execute([*id])?;}
                        }
                    }
                }
                tx.execute("UPDATE atlas_clock SET invalidated=invalidated+1",[])?;
            }
            for old in &replacing {
                ensure!(tx.execute("DELETE FROM draft_files WHERE file=?",[old])?==1,"lost active snapshot");
            }
            if let Some(p)=m.parts.first() {install(&tx,p,&m.token)?;}
            tx.execute("UPDATE atlas_clock SET bytes=(SELECT coalesce(sum(bytes),0) FROM draft_files)",[])?;
            let sidecars=store::file_bytes(&s.dir)?;
            if elastic {
                tx.execute("UPDATE draft_space SET reserved=?",[i64::try_from(freed)?])?;
                commit_room(&tx,&s.dir,freed)?;
            } else {
                tx.execute("UPDATE draft_space SET reserved=0",[])?;
                ensure!(atlas_feed::published_bytes(&tx)?<=cap &&
                    sidecars.saturating_add(m.bytes)<=cap,"snapshot slot budget exceeded");
            }
            tx.commit()?;
            // Observe the overlap even if the polling interval misses it.
            // file_bytes counts SQL and its sidecars, not the Atlas files.
            let overlap=active.saturating_add(m.bytes);
            max_snapshot_overlap_bytes=max_snapshot_overlap_bytes.max(overlap);
            publication_peak_bytes=publication_peak_bytes.max(sidecars.max(store::file_bytes(&s.dir).unwrap_or_default())
                .saturating_add(overlap));
            compiled+=out.compiled;
            rebuilt+=1;
            if !append {compacted+=1;}
            Ok(())
        })();
        // Reclaim each prior shard before reserving space for the next one.
        cleanup(db,root)?;
        publish?;
        if append {reclaim(db,stop)?;}
        else if rolling {let _=db.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");}
    }
    let tx=db.unchecked_transaction()?;
    // Take the writer lock before checking for concurrent appends. A
    // withdrawal of the final unpublished row leaves no input to retire().
    let mut cleared=tx.execute("DELETE FROM atlas_pending WHERE bucket=-1",[])?;
    if !tx.prepare("SELECT 1 FROM docs LIMIT 1")?.exists([])? {
        cleared+=tx.execute("DELETE FROM atlas_pending",[])?;
        tx.execute("DELETE FROM atlas_versions",[])?;
        tx.execute("DELETE FROM atlas_touches",[])?;
        tx.execute("DELETE FROM atlas_invalidations",[])?;
    }
    if cleared!=0 {
        tx.execute("UPDATE atlas_clock SET published=published+1,rev=rev+1",[])?;
    }
    tx.commit()?;
    if elastic {
        // This is an optional cache of blank extents. Failure after a
        // successful commit must never cause an acknowledged edit to retry.
        match crate::volume::refill(s) {
            Ok(0)=>{},
            Ok(_)=>publication_peak_bytes=publication_peak_bytes.max(
                atlas_feed::published_bytes(db)?.saturating_add(store::file_bytes(&s.dir)?)),
            Err(e)=>eprintln!("Workspace refill deferred: {e:#}"),
        }
    }
    let started=slot.starts-starts;
    let n:i64=db.query_row("SELECT count(*) FROM draft_files",[],|r|r.get(0))?;
    Ok(json!({"publication_peak_bytes":publication_peak_bytes,"max_snapshot_overlap_bytes":max_snapshot_overlap_bytes,
        "rolling":rolling,"rebuilt_buckets":rebuilt,"files":n,"documents":draft_keys::count(db)?,
        "worker_starts":started,"worker_reuses":rebuilt.saturating_sub(started),
        "compiled_documents":compiled,"compacted_buckets":compacted,
        "parallel_workers":usize::from(rebuilt!=0),"bytes":atlas_feed::published_bytes(db)?}))
}

#[cfg(test)]
mod rolling_tests {
    use super::*;

    fn runs(sizes:&[usize])->Runs {
        let mut next=1i64;
        sizes.iter().enumerate().map(|(i,&n)|{
            let first=next;
            next+=n as i64;
            (format!("shard-{i}"),(first..next).collect())
        }).collect()
    }

    fn snapshot_store(dir:&Path)->Result<Store> {
        let s=Store::open(dir,Some(16<<20))?;
        atlas_feed::initialize(&s.db,true,true)?;
        drop(s);
        Store::publisher(dir)
    }

    #[test]
    fn shared_budget_lends_space_without_double_spending_a_swap()->Result<()> {
        let temp=tempfile::tempdir()?;
        let mut s=snapshot_store(temp.path())?;
        let db=&s.db;
        assert!(dynamic(db)?);
        assert_eq!(store::pragma(db,"cache_spill")?,0);
        // A 10 MiB snapshot fits a 16 MiB operating budget even though
        // it cannot fit a fixed half-slot.
        bootstrap_room(db,&s.dir,s.budget,10<<20)?;
        db.execute("UPDATE atlas_clock SET bytes=10485760",[])?;
        assert_eq!(slots(db)?.1,6<<20);
        assert!(reserve(&mut s,6<<20).is_err());
        assert_eq!(reserved(&s.db)?,0);
        reserve(&mut s,2<<20)?;
        assert_eq!(reserved(&s.db)?,2<<20);
        assert!(reserve(&mut s,1).is_err());
        assert!(Store::open(&s.dir,Some(20<<20)).is_err());
        // New manifest plus old generations must both be charged even
        // if the replacement alone is much smaller than the original.
        {
            let tx=s.db.unchecked_transaction()?;
            tx.execute("UPDATE atlas_clock SET bytes=6291456",[])?;
            assert!(commit_room(&tx,&s.dir,10<<20).is_err());
        }
        assert_eq!(atlas_feed::published_bytes(&s.db)?,10<<20);
        let root=s.dir.join(ROOT);
        fs::create_dir_all(&root)?;
        cleanup(&s.db,&root)?;
        assert_eq!(reserved(&s.db)?,0);
        Ok(())
    }

    #[test]
    fn pending_checkpoint_and_dirty_pages_can_block_commit()->Result<()> {
        let temp=tempfile::tempdir()?;
        let s=snapshot_store(temp.path())?;
        s.db.execute_batch("PRAGMA wal_autocheckpoint=0;
            CREATE TABLE pressure(v BLOB);
            INSERT INTO pressure VALUES(zeroblob(1048576));")?;
        let before=store::file_bytes(&s.dir)?;
        assert!(sql_peak(&s.db,&s.dir)? > before+(1<<20));
        {
            let tx=s.db.unchecked_transaction()?;
            tx.execute("INSERT INTO pressure VALUES(zeroblob(7340032))",[])?;
            assert!(commit_room(&tx,&s.dir,0).is_err());
        }
        assert_eq!(s.db.query_row("SELECT count(*) FROM pressure",[],|r|r.get::<_,i64>(0))?,1);
        assert_eq!(store::file_bytes(&s.dir)?,before);
        Ok(())
    }

    #[test]
    fn interrupted_first_import_remains_charged_until_cleanup()->Result<()> {
        let temp=tempfile::tempdir()?;
        let s=snapshot_store(temp.path())?;
        let root=s.dir.join(ROOT);
        let stage=root.join("gen-12345678901234567890123456789012");
        fs::create_dir_all(stage.join("0000"))?;
        File::create_new(stage.join(".sift-stage"))?;
        File::create_new(stage.join("0000/atlas.sft"))?.set_len(10<<20)?;
        assert!(bootstrap_room(&s.db,&s.dir,s.budget,6<<20).is_err());
        cleanup(&s.db,&root)?;
        bootstrap_room(&s.db,&s.dir,s.budget,10<<20)?;
        Ok(())
    }

    #[test]
    fn legacy_snapshot_keeps_its_split_after_reopen()->Result<()> {
        let temp=tempfile::tempdir()?;
        let s=snapshot_store(temp.path())?;
        s.db.execute_batch("DROP VIEW draft_budget20")?;
        drop(s);
        let s=Store::publisher(temp.path())?;
        assert_eq!(slots(&s.db)?,(8<<20,8<<20,false));
        assert!(bootstrap_room(&s.db,&s.dir,s.budget,10<<20).is_err());
        Ok(())
    }

    #[test]
    fn rolling_edit_only_rewrites_a_dirty_range() {
        let sizes=[4200,4190,4230,4100,4235,1];
        let files=runs(&sizes);
        assert_eq!(group(&files,&BTreeSet::from([9i64]),false,true),0..1);
        assert_eq!(group(&files,&BTreeSet::new(),false,true),0..0);
        let files=runs(&[3000,3000,3000,1]);
        assert_eq!(group(&files,&BTreeSet::from([7351i64]),false,true),2..4);
    }

    #[test]
    fn rolling_work_drains_dirty_files_and_stops() {
        let n=ROLLING_LIMIT;
        let files=runs(&[n,n,n,17,5]);
        let mut dead=BTreeSet::from([1i64,2*n as i64+1]);
        assert_eq!(group(&files,&dead,false,true),0..1);
        dead.remove(&1);
        assert_eq!(group(&files,&dead,false,true),2..3);
        dead.clear();
        assert_eq!(group(&files,&dead,false,true),3..5);
        assert_eq!(group(&runs(&[n-1,n,n-1,22]),&dead,false,true),0..0);
        assert_eq!(group(&files,&dead,false,false),0..5);
    }

    #[test]
    fn rolling_merges_bound_inputs_and_handle_oversized_files() {
        let n=ROLLING_LIMIT;
        let empty=BTreeSet::new();
        assert_eq!(group(&runs(&[n+1,n-1,1]),&empty,false,true),1..3);
        let dead=BTreeSet::from([1i64]);
        assert_eq!(group(&runs(&[n+1,1]),&dead,false,true),0..1);
        assert_eq!(group(&runs(&[n,1]),&dead,false,true),0..1);
        assert_eq!(group(&runs(&[n-1,1,1]),&dead,false,true),0..2);
        assert_eq!(group(&runs(&[n;12]),&dead,true,true),0..0);
        let dense=(1..=(n/4) as i64).collect();
        assert_eq!(group(&runs(&[n;12]),&dense,true,true),0..1);
    }

    #[test]
    fn rolling_policy_persists_with_its_manifest()->Result<()> {
        let temp=tempfile::tempdir()?;
        let path=temp.path().join("store");
        let db=Connection::open(&path)?;
        assert!(!rolling(&db)?);
        db.execute_batch("CREATE TABLE draft_rolling(id INTEGER PRIMARY KEY CHECK(id=1))")?;
        drop(db);
        assert!(rolling(&Connection::open(&path)?)?);
        Ok(())
    }
}
