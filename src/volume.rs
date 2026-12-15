//! Host-volume admission is independent of the collection's logical limit.
//! Only the publisher owns preallocated space. No operation credits an
//! anticipated deletion. Disk-full remains a possible result of every write.
use crate::store::Store;
use anyhow::{ensure,Context,Result};
use serde_json::{json,Value};
use std::fs::{self,File};
use std::io::{self,Read,Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool,AtomicU64,Ordering::Relaxed};

const RECOVERY:&str=".sift-recovery-21";
const MAGIC:&[u8]=b"SIFT-RECOVERY-v21\0";
static FLOOR:AtomicU64=AtomicU64::new(8<<20);
static READER:AtomicU64=AtomicU64::new(0);
static READ_ONLY:AtomicBool=AtomicBool::new(false);
static WAL_CEILING:AtomicU64=AtomicU64::new(0);
static THROTTLED:AtomicBool=AtomicBool::new(false);

#[derive(Debug)]
pub(crate) struct Pressure;
impl std::fmt::Display for Pressure {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.write_str("insufficient host volume space, inodes or WAL headroom")
    }
}
impl std::error::Error for Pressure {}

pub(crate) fn full(err:&anyhow::Error)->bool {
    err.chain().any(|e| {
        if e.is::<Pressure>() {return true;}
        if let Some(io)=e.downcast_ref::<io::Error>() {
            #[cfg(unix)]
            if matches!(io.raw_os_error(),Some(libc::ENOSPC)|Some(libc::EDQUOT)){return true;}
            #[cfg(windows)]
            if matches!(io.raw_os_error(),Some(39|112|1816)){return true;}
        }
        e.downcast_ref::<rusqlite::Error>().and_then(|e|e.sqlite_error_code())
            ==Some(rusqlite::ErrorCode::DiskFull)
    })
}

pub fn configure(floor:u64,reader:u64,wal:u64) {
    FLOOR.store(floor,Relaxed);
    READER.store(reader,Relaxed);
    WAL_CEILING.store(wal,Relaxed);
}
pub(crate) fn reader_limit()->u64 { READER.load(Relaxed) }
pub(crate) fn read_only()->bool {READ_ONLY.load(Relaxed)}
pub(crate) fn mark_read_only(){ READ_ONLY.store(true,Relaxed); }
pub(crate) fn throttled()->bool {THROTTLED.load(Relaxed)}
pub(crate) fn set_throttled(on:bool){THROTTLED.store(on,Relaxed)}
pub(crate) fn floor()->u64{FLOOR.load(Relaxed)}

#[derive(Debug,Clone,Copy)]
pub(crate) struct Space {pub bytes:u64,pub inodes:Option<u64>}

#[cfg(unix)]
pub(crate) fn available(dir:&Path)->Result<Space>{
    use std::{ffi::CString,os::unix::ffi::OsStrExt};
    let name=CString::new(dir.as_os_str().as_bytes())?;
    let mut raw=std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: name is NUL terminated. statvfs initializes the output on success.
    if unsafe{libc::statvfs(name.as_ptr(),raw.as_mut_ptr())}!=0 {
        return Err(io::Error::last_os_error().into());
    }
    let st=unsafe{raw.assume_init()};
    Ok(Space{bytes:(st.f_bavail as u64).saturating_mul(st.f_frsize as u64),
        inodes:(st.f_files!=0).then_some(st.f_favail as u64)})
}

#[cfg(windows)]
pub(crate) fn available(dir:&Path)->Result<Space>{
    use std::os::windows::ffi::OsStrExt;
    #[link(name="kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(path:*const u16,available:*mut u64,total:*mut u64,free:*mut u64)->i32;
    }
    let name:Vec<u16>=dir.as_os_str().encode_wide().chain([0]).collect();
    let mut bytes=0;
    // SAFETY: the UTF-16 input and single output pointer outlive the call.
    if unsafe{GetDiskFreeSpaceExW(name.as_ptr(),&mut bytes,std::ptr::null_mut(),std::ptr::null_mut())}==0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(Space{bytes,inodes:None})
}

#[cfg(not(any(unix,windows)))]
pub(crate) fn available(_: &Path)->Result<Space>{anyhow::bail!("no free space probe on this platform")}

impl Space {
    fn remaining(self,floor:u64)->u64 {
        if self.inodes.is_some_and(|n| n<16) {0} else {self.bytes.saturating_sub(floor)}
    }
}

pub(crate) fn room(dir:&Path)->Result<u64>{
    crate::live::location::recheck(dir)?;
    Ok(available(dir)?.remaining(floor()))
}
pub(crate) fn require(dir:&Path,bytes:u64)->Result<()> {
    if room(dir)?<bytes.max(1) {return Err(Pressure.into());}
    Ok(())
}

pub(crate) fn wal(dir:&Path)->Result<u64>{
    match dir.join("sift.sqlite3-wal").metadata(){
        Ok(m)=>Ok(m.len()),
        Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(0),
        Err(e)=>Err(e.into()),
    }
}
pub(crate) fn wal_high(dir:&Path)->Result<bool>{
    let cap=WAL_CEILING.load(Relaxed);
    Ok(cap>0 && wal(dir)? >= cap)
}

pub(crate) fn allocate(file:&File,n:u64)->Result<()> {
    ensure!(n>0,"empty allocation");
    #[cfg(target_os="linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: borrowed descriptor, whole-file allocation, no pointer arguments.
        let rc=unsafe{libc::posix_fallocate(file.as_raw_fd(),0,n.try_into()?)};
        if rc==0 {return Ok(());}
        if !matches!(rc,libc::EOPNOTSUPP | libc::ENOSYS) {
            return Err(io::Error::from_raw_os_error(rc).into());
        }
    }
    // Outside Linux or on an unsupported filesystem, write the real payload
    // directly. Do not count a sparse set_len() as a physical reservation.
    Ok(())
}

pub(crate) fn reserve_bytes(dir:&Path)->Result<u64>{
    match dir.join(RECOVERY).symlink_metadata() {
        Ok(m)=>{ensure!(m.is_file(),"invalid recovery file"); Ok(m.len())},
        Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(0),
        Err(e)=>Err(e.into()),
    }
}
fn valid_reserve(dir:&Path)->Result<bool>{
    let path=dir.join(RECOVERY);
    if !path.try_exists()? {return Ok(false);}
    ensure!(path.symlink_metadata()?.is_file(),"invalid recovery file");
    let mut head=[0u8;MAGIC.len()];
    File::open(path)?.read_exact(&mut head)?;
    ensure!(head==MAGIC,"unknown file at recovery path");
    Ok(true)
}

// Reserve construction never exposes a partially initialized final name.
// All callers hold an immediate SQLite transaction. Only the marked payload
// inside our private directory may be reclaimed on an interrupted install.
const BUILD:&str=".sift-reservation-21";
const MARK:&str=".sift-allocate";
pub(crate) fn building(dir:&Path)->Result<u64>{
    let work=dir.join(BUILD);
    match work.symlink_metadata(){
        Ok(meta)=>ensure!(meta.is_dir(),"unexpected reservation directory"),
        Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(0),
        Err(e)=>return Err(e.into()),
    }
    match work.join("payload").symlink_metadata(){
        Ok(m)=>{ensure!(m.is_file(),"unexpected reservation payload");Ok(m.len())},
        Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(0),
        Err(e)=>Err(e.into()),
    }
}
fn sync(dir:&Path)->Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _=dir;
    Ok(())
}
fn discard(dir:&Path)->Result<()> {
    let work=dir.join(BUILD);
    if !work.try_exists()? {return Ok(());}
    crate::live::location::recheck(dir)?;
    let _=building(dir)?;
    let marker=work.join(MARK);
    if marker.try_exists()? {
        let m=marker.symlink_metadata()?;
        ensure!(m.is_file() && m.len()==0,"invalid reservation marker");
        let payload=work.join("payload");
        if payload.try_exists()? {fs::remove_file(payload)?;}
        sync(&work)?;
        fs::remove_file(marker)?;
    }
    // Never recursively delete an unknown file or an unmarked payload.
    fs::remove_dir(&work)?;
    sync(dir)
}
pub(crate) fn recover(s:&Store)->Result<()> {
    if !s.dir.join(BUILD).try_exists()? {return Ok(());}
    let _guard=rusqlite::Transaction::new_unchecked(&s.db,rusqlite::TransactionBehavior::Immediate)?;
    discard(&s.dir)
}
fn install(dir:&Path,name:&str,magic:&[u8],n:u64)->Result<()>{
    require(dir,n)?;
    let work=dir.join(BUILD);
    fs::create_dir(&work)?;
    let result=(||->Result<()>{
        File::create_new(work.join(MARK))?.sync_all()?;
        sync(&work)?;
        sync(dir)?;
        let payload=work.join("payload");
        let mut f=File::create_new(&payload)?;
        f.write_all(magic)?;
        allocate(&f,n)?;
        if f.metadata()?.len()!=n {
            io::copy(&mut io::repeat(0).take(n-magic.len() as u64),&mut f)?;
        }
        ensure!(f.metadata()?.len()==n,"incomplete preallocation");
        f.sync_all()?;
        drop(f);
        let target=dir.join(name);
        crate::live::location::recheck(dir)?;
        ensure!(target.symlink_metadata().is_err_and(|e|e.kind()==io::ErrorKind::NotFound),
                "reservation path exists");
        fs::rename(payload,target)?;
        sync(dir)
    })();
    let cleanup=discard(dir);
    result.and(cleanup)
}

// Called with the collector lease and an immediate write transaction. The
// bytes count against both the physical and the logical budget on all opens.
pub(crate) fn provision(s:&Store,n:u64)->Result<()>{
    if n==0 {return Ok(());}
    ensure!(n>=4096 && n<=s.budget/4,"recovery reserve must be 4 KiB to one quarter of budget");
    let _guard=rusqlite::Transaction::new_unchecked(&s.db,rusqlite::TransactionBehavior::Immediate)?;
    discard(&s.dir)?;
    if valid_reserve(&s.dir)? {
        ensure!(reserve_bytes(&s.dir)?==n,"existing recovery reserve is a different size");
        return Ok(());
    }
    let mut charged=crate::store::occupied(&s.db,&s.dir)?;
    if crate::draft19::enabled(&s.db)? {charged=charged.saturating_add(crate::draft19::reserved(&s.db)?);}
    if n>s.budget.saturating_sub(charged) {return Err(Pressure.into());}
    install(&s.dir,RECOVERY,MAGIC,n)
}
// Do not consume newly released emergency headroom with ordinary
// work. The next clean writer startup can restore the physical file.
pub(crate) fn release_for_recovery(dir:&Path)->Result<()>{
    let n=reserve_bytes(dir)?;
    if release(dir)? {
        let _=FLOOR.fetch_update(Relaxed,Relaxed,|floor|Some(floor.saturating_add(n)));
    }
    Ok(())
}
pub(crate) fn release(dir:&Path)->Result<bool>{
    crate::live::location::recheck(dir)?;
    if !valid_reserve(dir)? {return Ok(false);}
    fs::remove_file(dir.join(RECOVERY))?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(true)
}

pub(crate) fn report(dir:&Path)->Value{
    let space=available(dir).ok();
    json!({"available_bytes":space.map(|s|s.bytes),"available_inodes":space.and_then(|s|s.inodes),
        "minimum_free_bytes":floor(),"recovery_bytes":reserve_bytes(dir).ok(),
        "workspace_bytes":spare_size(dir).ok(),"decoded_segment_limit":reader_limit(),
        "decoded_segment_bytes":HELD.load(Relaxed),
        "wal_bytes":wal(dir).ok(),"wal_pause_bytes":WAL_CEILING.load(Relaxed),
        "read_only":READ_ONLY.load(Relaxed),"throttled":throttled()})
}

// Require an existing directory on the selected mounted filesystem. Check
// before acquire/create_dir_all. A token prevents silently selecting a new
// device mounted at the same path. Never initialize a missing token.
pub fn verify_location(dir:&Path,mount:Option<&Path>,identity:Option<&str>)->Result<()>{
    if let Some(path)=mount {
        let path=path.canonicalize().context("missing required mount")?;
        let root=dir.canonicalize().context("expected an existing store directory")?;
        ensure!(root.starts_with(&path),"SIFT directory outside required mount");
        #[cfg(unix)] {
            use std::os::unix::fs::MetadataExt;
            let dev=path.metadata()?.dev();
            ensure!(dev!=path.parent().context("root is not a dedicated mount")?.metadata()?.dev()
                && root.metadata()?.dev()==dev,"expected separate mounted SIFT volume");
        }
        #[cfg(not(unix))]
        anyhow::bail!("--required-mount requires Unix");
    }
    if let Some(id)=identity {
        let token=dir.join("sift.id");
        ensure!(!id.is_empty() && token.symlink_metadata()?.is_file() && token.metadata()?.len()<=256
            && fs::read_to_string(token)?.trim()==id,"wrong SIFT volume identity");
    }
    Ok(())
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn saturates_and_respects_inode_exhaustion(){
        assert_eq!(Space{bytes:90,inodes:None}.remaining(100),0);
        assert_eq!(Space{bytes:900,inodes:Some(0)}.remaining(100),0);
        assert_eq!(Space{bytes:900,inodes:Some(500)}.remaining(100),800);
    }
    #[test]
    fn interrupted_preallocation_stays_charged_and_restarts()->Result<()>{
        let dir=tempfile::tempdir()?;
        let s=Store::open(dir.path(),Some(16<<20))?;
        let initial=crate::store::file_bytes(&s.dir)?;
        let work=s.dir.join(BUILD);
        fs::create_dir(&work)?;
        fs::write(work.join("payload"),[7u8;8192])?;
        assert!(recover(&s).is_err());
        assert_eq!(fs::read(work.join("payload"))?,[7u8;8192]);
        File::create_new(work.join(MARK))?;
        assert_eq!(crate::store::file_bytes(&s.dir)?,initial+8192);
        recover(&s)?;
        assert!(!work.exists());
        provision(&s,65536)?;
        assert_eq!(crate::store::file_bytes(&s.dir)?,initial+65536);
        fs::write(s.dir.join(SPARE),[1u8;8192])?;
        assert!(reusable(&s.dir).is_err());
        Ok(())
    }
    #[test]
    fn reserve_is_charged_and_unknown_files_survive()->Result<()>{
        let dir=tempfile::tempdir()?;
        let s=Store::open(dir.path(),Some(16<<20))?;
        let initial=crate::store::file_bytes(&s.dir)?;
        provision(&s,65536)?;
        assert_eq!(crate::store::file_bytes(&s.dir)?,initial+65536);
        assert!(release(&s.dir)?);
        assert!(!release(&s.dir)?);
        fs::write(s.dir.join(RECOVERY),b"foreign data")?;
        assert!(release(&s.dir).is_err());
        assert_eq!(fs::read(s.dir.join(RECOVERY))?,b"foreign data");
        Ok(())
    }
}

// An immutable shard's admission survives publication until the last view
// drops it, including queries still pinning the preceding generation.
static HELD:AtomicU64=AtomicU64::new(0);
#[derive(Default)]
pub(crate) struct Grant(u64);
impl Grant {
    pub(crate) fn resize(&mut self,bytes:u64)->Result<()> {
        let cap=reader_limit();
        if cap==0{return Ok(());}
        if bytes>self.0 {
            HELD.fetch_update(Relaxed,Relaxed,|v| v.checked_add(bytes-self.0).filter(|n|*n<=cap))
                .map_err(|_|anyhow::anyhow!("snapshot reader allocation would exceed --reader-limit"))?;
        } else {
            HELD.fetch_sub(self.0-bytes,Relaxed);
        }
        self.0=bytes;
        Ok(())
    }
}
impl Drop for Grant{
    fn drop(&mut self){HELD.fetch_sub(self.0,Relaxed);}
}

// A single empty, preallocated extent can become the next staged file. We
// never reopen a retired snapshot for writing: an older reader may still
// have the inode open. Replenishment happens only after retirement.
const SPARE:&str=".sift-next-21";
const HEADER:&[u8]=b"SIFT-WORKSPACE-21\0";
static TARGET:AtomicU64=AtomicU64::new(0);
pub fn workspace_target(n:u64) { TARGET.store(n,Relaxed); }
pub(crate) fn spare_size(dir:&Path)->Result<u64>{
    let path=dir.join(SPARE);
    match path.symlink_metadata(){
        Ok(meta)=>{
            ensure!(meta.is_file(),"invalid workspace file");
            #[cfg(unix)] {
                use std::os::unix::fs::MetadataExt;
                ensure!(meta.nlink()==1,"unexpected workspace link");
            }
            Ok(meta.len())
        },
        Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(0),
        Err(e)=>Err(e.into()),
    }
}

pub(crate) fn refill(s:&Store)->Result<u64>{
    let n=TARGET.load(Relaxed);
    if n==0 || !crate::draft19::dynamic(&s.db)? {return Ok(0);}
    ensure!(n>=4096 && n<=s.budget/4,"workspace must be 4 KiB to one quarter of budget");
    let tx=rusqlite::Transaction::new_unchecked(&s.db,rusqlite::TransactionBehavior::Immediate)?;
    discard(&s.dir)?;
    if spare_size(&s.dir)?>0 {return Ok(0);}
    if n>crate::draft19::dynamic_room(&tx,&s.dir,s.budget)? {return Ok(0);}
    install(&s.dir,SPARE,HEADER,n)?;
    Ok(n)
}

pub(crate) fn reusable(dir:&Path)->Result<u64>{
    let size=spare_size(dir)?;
    if size>0 {
        let mut h=[0u8;HEADER.len()];
        File::open(dir.join(SPARE))?.read_exact(&mut h)?;
        ensure!(h==HEADER,"unrecognized workspace file");
    }
    Ok(size)
}

// The reservation for the full encoded size is durable before moving the
// workspace. A crash before or after rename leaves a conservative charge.
pub(crate) fn stage(dir:&Path,out:&Path,n:u64)->Result<File>{
    let available=reusable(dir)?;
    require(dir,n.saturating_sub(available))?;
    let f=if available>0 {
        let path=dir.join(SPARE);
        ensure!(out.symlink_metadata().is_err_and(|e|e.kind()==io::ErrorKind::NotFound),"stage already exists");
        fs::rename(&path,out)?;
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        let f=fs::OpenOptions::new().write(true).open(out)?;
        if available>n {f.set_len(n)?;}
        f
    } else {File::create_new(out)?};
    if available<n {allocate(&f,n)?;}
    Ok(f)
}
