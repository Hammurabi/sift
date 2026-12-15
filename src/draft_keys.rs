//! Compact identity ledger for rows retired from the draft. Linear hashing
//! splits one bucket at a time. An append changes two small blobs, never a
//! whole directory of pointers. Prefix bits only choose a bucket; identity
//! comparisons always use the full 128-bit key.
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

type Row = (i64, String, [u8;32], i64);
type Key = [u8;16];
const GROUP: u64 = 20;
const LIMIT: u64 = GROUP << 32;

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
struct Entry {
    key: Key,
    id: i64,
    time: i64,
    // Prefix of the corresponding digest to locate it on withdrawal.
    body: u32,
}

fn prefix(key:&Key) -> u32 {u32::from_le_bytes(key[..4].try_into().unwrap())}
fn url_key(url:&str) -> Key {blake3::hash(url.as_bytes()).as_bytes()[..16].try_into().unwrap()}
fn digest_key(digest:&[u8;32]) -> Key {digest[..16].try_into().unwrap()}

pub(crate) fn init(db:&Connection) -> Result<()> {
    db.execute_batch("
        CREATE TABLE IF NOT EXISTS draft_keys(slot INTEGER PRIMARY KEY, payload BLOB NOT NULL);
        CREATE TABLE IF NOT EXISTS draft_population(id INTEGER PRIMARY KEY CHECK(id=1),
            n INTEGER NOT NULL CHECK(n>=0));
        INSERT OR IGNORE INTO draft_population VALUES(1,0);")?;
    Ok(())
}

pub(crate) fn count(db:&Connection) -> Result<u64> {
    let n:i64 = db.prepare_cached("SELECT n FROM draft_population WHERE id=1")?
        .query_row([], |r|r.get(0))?;
    ensure!((0..=LIMIT as i64).contains(&n), "invalid snapshot ledger count");
    Ok(n as u64)
}

fn buckets(n:u64) -> u64 { n.div_ceil(GROUP).max(1) }
fn base(n:u64) -> u64 { 1 << n.ilog2() }
fn index(key:u32,n:u64) -> u64 {
    let size=base(n);
    let slot=key as u64 & (2*size-1);
    if slot<n {slot} else {slot-size}
}

fn put(out:&mut Vec<u8>, mut x:u64) {
    while x>=128 {out.push(x as u8 | 128);x>>=7;}
    out.push(x as u8);
}
fn take<const N:usize>(data:&mut &[u8])->Result<[u8;N]> {
    let (a,b)=data.split_at_checked(N).context("truncated identity ledger")?;
    *data=b;
    Ok(a.try_into().unwrap())
}
fn number(data:&mut &[u8])->Result<i64> {
    let mut x=0i64;
    for shift in (0..63).step_by(7) {
        let c=take::<1>(data)?[0];
        x|=((c&127) as i64)<<shift;
        if c<128 {return Ok(x);}
    }
    anyhow::bail!("invalid identity ledger integer")
}

fn load(db:&Connection,slot:u64,urls:bool) -> Result<Vec<Entry>> {
    let key=(slot*2+u64::from(urls)) as i64;
    let bytes:Option<Vec<u8>>=db.prepare_cached("SELECT payload FROM draft_keys WHERE slot=?")?
        .query_row([key],|r|r.get(0)).optional()?;
    let Some(bytes)=bytes else {return Ok(Vec::new());};
    let mut rest=bytes.as_slice();
    let mut out=Vec::with_capacity(GROUP as usize);
    while !rest.is_empty() {
        let key=take(&mut rest)?;
        let id=number(&mut rest)?;
        ensure!(id>0,"invalid snapshot identity");
        let (time,body)=if urls {
            (number(&mut rest)?,u32::from_le_bytes(take(&mut rest)?))
        } else {(0,0)};
        out.push(Entry{key,id,time,body});
    }
    Ok(out)
}

fn save(db:&Connection,slot:u64,urls:bool,rows:&[Entry])->Result<()> {
    let key=(slot*2+u64::from(urls)) as i64;
    if rows.is_empty() {
        db.prepare_cached("DELETE FROM draft_keys WHERE slot=?")?.execute([key])?;
        return Ok(());
    }
    let mut data=Vec::with_capacity(rows.len()*28);
    for row in rows {
        data.extend_from_slice(&row.key);
        put(&mut data,row.id as u64);
        if urls {
            put(&mut data,row.time as u64);
            data.extend_from_slice(&row.body.to_le_bytes());
        }
    }
    db.prepare_cached("INSERT INTO draft_keys VALUES(?,?)
        ON CONFLICT(slot) DO UPDATE SET payload=excluded.payload")?.execute(params![key,data])?;
    Ok(())
}

// Repartition exactly the pair of siblings created by the newest split.
fn resize(db:&Connection,old:u64,new:u64) -> Result<()> {
    if old==new {return Ok(());}
    let right=old.max(new)-1;
    let left=right-base(right);
    for urls in [false,true] {
        let mut rows=load(db,left,urls)?;
        if old>new {rows.extend(load(db,right,urls)?);}
        let (a,b):(Vec<_>,Vec<_>)=rows.into_iter().partition(|e|index(prefix(&e.key),new)==left);
        save(db,left,urls,&a)?;
        save(db,right,urls,&b)?;
    }
    Ok(())
}

fn get(db:&Connection,key:Key,urls:bool,n:u64)->Result<Option<Entry>> {
    Ok(load(db,index(prefix(&key),n),urls)?.into_iter().find(|e|e.key==key))
}

pub(crate) fn url(db:&Connection,url:&str)->Result<Option<(i64,i64)>> {
    Ok(get(db,url_key(url),true,buckets(count(db)?))?.map(|e|(e.id,e.time)))
}
pub(crate) fn digest(db:&Connection,digest:&[u8;32])->Result<Option<i64>> {
    Ok(get(db,digest_key(digest),false,buckets(count(db)?))?.map(|e|e.id))
}

fn entries(row:&Row)->[Entry;2] {
    let key=digest_key(&row.2);
    [Entry{key,id:row.0,time:0,body:0},
     Entry{key:url_key(&row.1),id:row.0,time:row.3,body:prefix(&key)}]
}

pub(crate) fn insert(db:&Connection,rows:&[Row])->Result<()> {
    ensure!(!db.is_autocommit(),"snapshot identities require a transaction");
    let mut n=count(db)?;
    ensure!(n+rows.len() as u64<=LIMIT,"snapshot ledger capacity exceeded");
    // The first build knows its final population. Fill the buckets in
    // key order, avoiding thousands of short-lived pages and page splits
    // as records arrive. Later updates use only the touched buckets.
    if n==0 && !rows.is_empty() && rows.len()<=100_000 {
        let slots=buckets(rows.len() as u64);
        let mut groups=vec![Vec::<Entry>::new();slots as usize*2];
        for row in rows {
            ensure!(row.0>0 && row.3>=0,"invalid snapshot identity");
            for (lane,e) in entries(row).into_iter().enumerate() {
                groups[index(prefix(&e.key),slots) as usize*2+lane].push(e);
            }
        }
        for (i,mut group) in groups.into_iter().enumerate() {
            if group.is_empty() {continue;}
            group.sort_unstable_by_key(|e|e.key);
            ensure!(group.windows(2).all(|p|p[0].key!=p[1].key),"duplicate snapshot identity");
            save(db,(i/2) as u64,i%2==1,&group)?;
        }
        db.execute("UPDATE draft_population SET n=? WHERE id=1",[rows.len() as i64])?;
        return Ok(());
    }
    for row in rows {
        ensure!(row.0>0 && row.3>=0,"invalid snapshot identity");
        let next=buckets(n+1);
        resize(db,buckets(n),next)?;
        for (urls,e) in [false,true].into_iter().zip(entries(row)) {
            let slot=index(prefix(&e.key),next);
            let mut list=load(db,slot,urls)?;
            ensure!(list.iter().all(|other|other.key!=e.key),"duplicate snapshot identity");
            list.push(e);
            save(db,slot,urls,&list)?;
        }
        n+=1;
    }
    db.execute("UPDATE draft_population SET n=? WHERE id=1",[n as i64])?;
    Ok(())
}

pub(crate) fn retire(db:&Connection,url:&str)->Result<bool> {
    ensure!(!db.is_autocommit(),"withdrawal requires a transaction");
    let n=count(db)?;
    if n==0 {return Ok(false);}
    let slots=buckets(n);
    let key=url_key(url);
    let slot=index(prefix(&key),slots);
    let mut urls=load(db,slot,true)?;
    let Some(i)=urls.iter().position(|e|e.key==key) else {return Ok(false);};
    let e=urls.swap_remove(i);
    let peer=index(e.body,slots);
    let mut bodies=load(db,peer,false)?;
    let pos=bodies.iter().position(|b|b.id==e.id && prefix(&b.key)==e.body)
        .context("missing snapshot digest")?;
    bodies.swap_remove(pos);
    save(db,slot,true,&urls)?;
    save(db,peer,false,&bodies)?;
    resize(db,slots,buckets(n-1))?;
    db.execute("UPDATE draft_population SET n=n-1 WHERE id=1",[])?;
    db.execute("INSERT INTO draft_dead(id) VALUES(?)",[e.id])?;
    Ok(true)
}

pub(crate) fn verify(db:&Connection,rows:&[Row])->Result<()> {
    let n=count(db)?;
    ensure!(n==rows.len() as u64,"snapshot identity count mismatch");
    let slots=buckets(n);
    for row in rows {
        for (urls,e) in [false,true].into_iter().zip(entries(row)) {
            ensure!(get(db,e.key,urls,slots)?==Some(e),"snapshot ledger mismatch");
        }
    }
    let mut totals=[0u64;2];
    let mut q=db.prepare("SELECT slot FROM draft_keys")?;
    for slot in q.query_map([],|r|r.get::<_,i64>(0))? {
        let key=u64::try_from(slot?)?;
        ensure!(key/2<slots,"unknown identity bucket");
        totals[(key%2) as usize]+=load(db,key/2,key%2==1)?.len() as u64;
    }
    ensure!(totals==[n,n],"stray snapshot identities");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_merges_equal_prefixes_and_rollback() -> Result<()> {
        let mut db=Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE draft_dead(id INTEGER PRIMARY KEY)")?;
        init(&db)?;
        let rows=(1..=503i64).map(|i|{
            let mut digest=*blake3::hash(&i.to_le_bytes()).as_bytes();
            // The four routing bytes can coincide. Equality still requires
            // all sixteen fingerprint bytes.
            if i<=2 {digest[..4].copy_from_slice(&7u32.to_le_bytes());}
            (i, format!("https://test.example/{i}"),digest,1_700_000_000+i)
        }).collect::<Vec<_>>();
        let tx=db.transaction()?;
        for part in rows.chunks(37) {insert(&tx,part)?;}
        verify(&tx,&rows)?;
        tx.commit()?;
        let tx=db.transaction()?;
        assert!(retire(&tx,&rows[0].1)?);
        assert!(url(&tx,&rows[0].1)?.is_none());
        assert_eq!(digest(&tx,&rows[1].2)?,Some(2));
        tx.rollback()?;
        verify(&db,&rows)?;
        let tx=db.transaction()?;
        for (i,r) in rows.iter().enumerate() {
            assert_eq!(url(&tx,&r.1)?,Some((r.0,r.3)));
            assert_eq!(digest(&tx,&r.2)?,Some(r.0));
            assert!(retire(&tx,&r.1)?);
            assert!(!retire(&tx,&r.1)?);
            assert!(digest(&tx,&r.2)?.is_none());
            if i%31==0 {verify(&tx,&rows[i+1..])?;}
        }
        verify(&tx,&[])?;
        assert_eq!(tx.query_row("SELECT count(*) FROM draft_dead",[],|r|r.get::<_,i64>(0))?,rows.len() as i64);
        tx.commit()?;
        Ok(())
    }
}
