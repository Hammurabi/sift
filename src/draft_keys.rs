//! Compact identity ledger for rows retired from the draft. Linear hashing
//! splits one bucket at a time. An append changes two small blobs, never a
//! whole directory of pointers. Reconstruct the 128-bit identity from a
//! bucket's implicit prefix and its stored quotient. The shorter peer hint
//! only routes withdrawals, which must also match the exact document ID.
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};

type Row = (i64, String, [u8;32], i64);
type Key = u128;
const KEY_BITS:u32=128;
// The original raw-128 format used nonnegative slots below 2^33.
// Disjoint key spaces allow incremental upgrades on the first write.
const PACKED:i64=1<<34;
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

fn mask(width:u32)->u128 { if width==128 {u128::MAX} else {(1u128<<width)-1} }
fn prefix(key:&Key) -> u32 {*key as u32}
fn url_key(url:&str) -> Key {digest_key(blake3::hash(url.as_bytes()).as_bytes())}
fn digest_key(digest:&[u8;32]) -> Key {
    u128::from_le_bytes(digest[..16].try_into().unwrap()) & mask(KEY_BITS)
}

// IDs grow monotonically, even after compaction. As of insertion, at most
// ceil(id / GROUP) buckets are occupied by this prefix of the ID stream.
// Keep five extra routing bits so the directory can grow at least 32x
// before an old withdrawal needs to check siblings. A split never rewrites
// unrelated URL buckets. Neither URL nor digest lookups use this hint.
fn peer_bits(id:i64)->u32 {
    ((id as u64 / GROUP).checked_ilog2().unwrap_or(0)+6).clamp(15,32)
}
fn hint(key:&Key,id:i64)->u32 {prefix(key) & mask(peer_bits(id)) as u32}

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

// Little-endian bit streams. Every call starts with fewer than eight
// pending bits and takes at most 64, so the accumulator cannot overflow.
#[derive(Default)]
struct Bits { bytes:Vec<u8>, pending:u128, bits:u32 }
impl Bits {
    fn push(&mut self, value:u128, width:u32) {
        debug_assert!(width<=64 && value<=mask(width));
        self.pending|=value<<self.bits;
        self.bits+=width;
        while self.bits>=8 {
            self.bytes.push(self.pending as u8);
            self.pending>>=8;
            self.bits-=8;
        }
    }
    fn finish(mut self)->Vec<u8> {
        if self.bits!=0 {self.bytes.push(self.pending as u8);}
        self.bytes
    }
}
struct Reader<'a> { rest:&'a [u8], pending:u128, bits:u32 }
impl Reader<'_> {
    fn read(&mut self,width:u32)->Result<u128> {
        while self.bits<width {
            self.pending|=(take::<1>(&mut self.rest)?[0] as u128)<<self.bits;
            self.bits+=8;
        }
        let result=self.pending & mask(width);
        self.pending>>=width;
        self.bits-=width;
        Ok(result)
    }
}

fn encode(slot:u64,urls:bool,rows:&mut [Entry])->Result<Vec<u8>> {
    rows.sort_unstable_by_key(|r|r.id);
    let last=rows.last().context("empty identity bucket")?.id;
    ensure!(last>0 && last as u64>=rows.len() as u64,"invalid identity extent");
    // Rice-code sorted ID gaps. For this choice of k, the sum of all
    // unary quotients is less than twice the number of entries.
    let k=(last as u64/rows.len() as u64).ilog2();
    let diff=rows.iter().fold(0u32,|d,r|d|(prefix(&r.key)^slot as u32));
    let implied=diff.trailing_zeros();
    let mut out=Bits::default();
    put(&mut out.bytes,rows.len() as u64);
    out.bytes.extend([k as u8,implied as u8]);
    let (base,time_bits)=if urls {
        let t=rows.iter().map(|r|r.time).min().unwrap();
        ensure!(t>=0,"invalid identity timestamp");
        let delta=rows.iter().map(|r|r.time-t).max().unwrap() as u64;
        let width=u64::BITS-delta.leading_zeros();
        put(&mut out.bytes,t as u64);
        out.bytes.push(width as u8);
        (t,width)
    } else {(0,0)};
    let mut prev=0;
    for row in rows {
        ensure!(row.id>prev,"duplicate or invalid identity ID");
        let gap=(row.id-prev-1) as u128;
        for _ in 0..(gap>>k) {out.push(0,1);}
        out.push(1,1);
        out.push(gap & mask(k),k);
        out.push((row.key>>implied)&mask(64),64);
        out.push(row.key>>(64+implied),KEY_BITS-64-implied);
        if urls {
            out.push((row.time-base) as u128,time_bits);
            out.push(row.body as u128,peer_bits(row.id));
        }
        prev=row.id;
    }
    Ok(out.finish())
}

fn decode(slot:u64,urls:bool,mut data:&[u8])->Result<Vec<Entry>> {
    let n=usize::try_from(number(&mut data)?)?;
    let [k,implied]=take::<2>(&mut data)?.map(u32::from);
    ensure!(k<=62 && implied<=32 && n>0 && n<=data.len()/8,"invalid identity bucket header");
    let (time,time_bits)=if urls {
        let t=number(&mut data)?;
        let w=take::<1>(&mut data)?[0] as u32;
        ensure!(w<=63,"invalid identity timestamp width");
        (t,w)
    } else {(0,0)};
    let mut input=Reader{rest:data,pending:0,bits:0};
    let mut out=Vec::with_capacity(n);
    let mut prev=0u128;
    for _ in 0..n {
        let mut q=0u128;
        while input.read(1)?==0 {
            q+=1;
            ensure!(q<2*n as u128,"invalid identity gap");
        }
        let gap=(q<<k)|input.read(k)?;
        let id=i64::try_from(prev+gap+1)?;
        let quotient=input.read(64)? | (input.read(KEY_BITS-64-implied)?<<64);
        let key=(quotient<<implied)|(slot as u128&mask(implied));
        let time=i64::try_from(time as u128+input.read(time_bits)?)?;
        let body=if urls {input.read(peer_bits(id))? as u32} else {0};
        out.push(Entry{key,id,time,body});
        prev=id as u128;
    }
    ensure!(input.rest.is_empty() && input.pending==0,"trailing identity ledger data");
    Ok(out)
}

fn load(db:&Connection,slot:u64,urls:bool) -> Result<Vec<Entry>> {
    let key=(slot*2+u64::from(urls)) as i64;
    let mut stmt=db.prepare_cached("SELECT slot,payload FROM draft_keys WHERE slot IN (?,?)")?;
    let mut rows=stmt.query([key,key+PACKED])?;
    let Some(row)=rows.next()? else {return Ok(Vec::new());};
    let mut data=row.get_ref(1)?.as_blob()?;
    let list=if row.get::<_,i64>(0)?==key+PACKED {
        decode(slot,urls,data)?
    } else {
        let mut out=Vec::with_capacity(GROUP as usize);
        while !data.is_empty() {
            let key=u128::from_le_bytes(take(&mut data)?)&mask(KEY_BITS);
            let id=number(&mut data)?;
            ensure!(id>0,"invalid snapshot identity");
            let (time,body)=if urls {
                (number(&mut data)?,u32::from_le_bytes(take(&mut data)?)&mask(peer_bits(id)) as u32)
            } else {(0,0)};
            out.push(Entry{key,id,time,body});
        }
        out
    };
    ensure!(rows.next()?.is_none(),"duplicate identity bucket");
    Ok(list)
}

fn save(db:&Connection,slot:u64,urls:bool,rows:&mut [Entry])->Result<()> {
    let key=(slot*2+u64::from(urls)) as i64;
    db.prepare_cached("DELETE FROM draft_keys WHERE slot=?")?.execute([key])?;
    if rows.is_empty() {
        db.prepare_cached("DELETE FROM draft_keys WHERE slot=?")?.execute([key+PACKED])?;
        return Ok(());
    }
    let data=encode(slot,urls,rows)?;
    db.prepare_cached("INSERT INTO draft_keys VALUES(?,?)
        ON CONFLICT(slot) DO UPDATE SET payload=excluded.payload")?.execute(params![key+PACKED,data])?;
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
        let (mut a,mut b):(Vec<_>,Vec<_>)=rows.into_iter().partition(|e|index(prefix(&e.key),new)==left);
        save(db,left,urls,&mut a)?;
        save(db,right,urls,&mut b)?;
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
     Entry{key:url_key(&row.1),id:row.0,time:row.3,body:hint(&key,row.0)}]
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
            save(db,(i/2) as u64,i%2==1,&mut group)?;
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
            save(db,slot,urls,&mut list)?;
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
    let step=1u64<<peer_bits(e.id);
    let mut peer=index(e.body,slots);
    loop {
        let mut bodies=load(db,peer,false)?;
        if let Some(pos)=bodies.iter().position(|b|b.id==e.id && hint(&b.key,b.id)==e.body) {
            bodies.swap_remove(pos);
            save(db,peer,false,&mut bodies)?;
            break;
        }
        peer+=step;
        ensure!(peer<slots,"missing snapshot digest");
    }
    save(db,slot,true,&mut urls)?;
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
        let raw=slot?;
        let key=u64::try_from(if raw>=PACKED {raw-PACKED} else {raw})?;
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
    fn extreme_values_and_truncated_buckets()->Result<()> {
        for slot in [0,u32::MAX as u64] {
            let mut rows=[
                Entry{key:slot as u128,id:1,time:0,body:0},
                Entry{key:(mask(96)<<32)|slot as u128,id:i64::MAX,time:i64::MAX,body:u32::MAX},
            ];
            let bytes=encode(slot,true,&mut rows)?;
            assert_eq!(decode(slot,true,&bytes)?,rows.to_vec());
            for n in 0..bytes.len() {assert!(decode(slot,true,&bytes[..n]).is_err());}
        }
        Ok(())
    }

    #[test]
    fn withdraw_after_directory_outgrows_original_hint()->Result<()> {
        let mut db=Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE draft_dead(id INTEGER PRIMARY KEY)")?;
        init(&db)?;
        let tx=db.transaction()?;
        // Simulate just the touched leaves of a much larger directory.
        let step=1u64<<peer_bits(1);
        let slots=step*2;
        tx.execute("UPDATE draft_population SET n=?",[(slots*GROUP) as i64])?;
        let url="https://test.example/grown";
        let key=url_key(url);
        let make=|id,key|Entry{key,id,time:0,body:0};
        save(&tx,index(prefix(&key),slots),true,&mut [make(1,key)])?;
        save(&tx,0,false,&mut [make(2,0)])?;
        save(&tx,step,false,&mut [make(1,step as u128)])?;
        assert!(retire(&tx,url)?);
        assert!(load(&tx,step,false)?.is_empty());
        assert_eq!(load(&tx,0,false)?,vec![make(2,0)]);
        Ok(())
    }

    #[test]
    fn raw_and_packed_buckets_coexist()->Result<()> {
        let mut db=Connection::open_in_memory()?;
        init(&db)?;
        let tx=db.transaction()?;
        let row=(1,"https://test.example/legacy".to_owned(),[3u8;32],900);
        for (lane,e) in entries(&row).into_iter().enumerate() {
            let mut raw=e.key.to_le_bytes().to_vec();
            put(&mut raw,1);
            if lane!=0 {
                put(&mut raw,900);
                raw.extend_from_slice(&row.2[..4]);
            }
            tx.execute("INSERT INTO draft_keys VALUES(?,?)",params![lane as i64,raw])?;
        }
        tx.execute("UPDATE draft_population SET n=1",[])?;
        verify(&tx,std::slice::from_ref(&row))?;
        let mut list=load(&tx,0,true)?;
        save(&tx,0,true,&mut list)?;
        verify(&tx,std::slice::from_ref(&row))?;
        Ok(())
    }

    #[test]
    fn packed_payload_budget_on_a_single_capture()->Result<()> {
        let mut db=Connection::open_in_memory()?;
        init(&db)?;
        let tx=db.transaction()?;
        let rows=(1..=20_955i64).map(|id|(id,format!("https://test.example/{id}"),
            *blake3::hash(&id.to_le_bytes()).as_bytes(),1_700_000_000+id/3)).collect::<Vec<_>>();
        insert(&tx,&rows)?;
        let bytes:i64=tx.query_row("SELECT sum(length(payload)) FROM draft_keys",[],|r|r.get(0))?;
        assert!(bytes<=38*rows.len() as i64,"ledger payload was {bytes} bytes");
        verify(&tx,&rows)?;
        Ok(())
    }

    #[test]
    fn splits_merges_equal_prefixes_and_rollback() -> Result<()> {
        let mut db=Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE draft_dead(id INTEGER PRIMARY KEY)")?;
        init(&db)?;
        let rows=(1..=503i64).map(|i|{
            let mut digest=*blake3::hash(&i.to_le_bytes()).as_bytes();
            // A 127-bit common prefix must still leave two distinct keys.
            if i<=2 {
                digest[..16].fill(0);
                digest[15]=(i as u8-1)<<7;
            }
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
