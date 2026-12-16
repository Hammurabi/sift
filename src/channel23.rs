//! Optional transport between independently running writers and one RAM
//! reader. The Linux abstract address disappears with the listener. It has
//! no inode, durable queue, replay log or payload file. The peer check is
//! mandatory even on a private volume because abstract sockets have no mode.
use crate::store::Document;
use anyhow::Result;
use std::path::Path;

pub(super) fn listen(dir:&Path) -> Result<()> {
    #[cfg(target_os="linux")]
    { local::listen(dir) }
    #[cfg(not(target_os="linux"))]
    { let _=dir; anyhow::bail!("the volatile source channel requires Linux") }
}

pub(super) fn connected(dir:&Path) -> bool {
    #[cfg(target_os="linux")]
    { local::probe(dir).is_ok() }
    #[cfg(not(target_os="linux"))]
    { let _=dir; false }
}

pub(super) fn send(dir:&Path, ids:&[i64], docs:&[Document]) -> Result<()> {
    #[cfg(target_os="linux")]
    { local::send(dir,ids,docs) }
    #[cfg(not(target_os="linux"))]
    { let _=(dir,ids,docs); anyhow::bail!("the volatile source channel requires Linux") }
}

#[cfg(target_os="linux")]
mod local {
    use super::*;
    use anyhow::ensure;
    use std::io::{self,BufReader,BufWriter,Read,Write};
    use std::mem::{offset_of,size_of,zeroed};
    use std::net::Shutdown;
    use std::os::fd::{AsRawFd,FromRawFd};
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::{ffi::OsStrExt,fs::MetadataExt,net::{SocketAddr,UnixListener,UnixStream}};
    use std::time::Duration;

    const VERSION:&[u8;8]=b"SIFT23P1";
    const COUNT:usize=2048;
    const BYTES:usize=24<<20;
    const HEADER:usize=8+4*3;
    const LIMITS:[usize;3]=[8192,2<<20,2<<20];

    fn key(dir:&Path) -> Result<[u8;32]> {
        let path=dir.canonicalize()?;
        let meta=path.metadata()?;
        ensure!(meta.is_dir(),"invalid volatile store directory");
        let mut h=blake3::Hasher::new();
        h.update(b"sift/volatile-source/1\0");
        h.update(&meta.dev().to_le_bytes());
        h.update(&meta.ino().to_le_bytes());
        h.update(path.as_os_str().as_bytes());
        Ok(*h.finalize().as_bytes())
    }

    fn authenticate(stream:&UnixStream) -> Result<()> {
        // SAFETY: ucred contains only integer fields. getsockopt receives the
        // live socket's fd and exactly the available writable buffer size.
        let mut cred:libc::ucred=unsafe {zeroed()};
        let mut len=size_of::<libc::ucred>() as libc::socklen_t;
        let rc=unsafe {libc::getsockopt(stream.as_raw_fd(),libc::SOL_SOCKET,libc::SO_PEERCRED,
                                       (&mut cred as *mut libc::ucred).cast(),&mut len)};
        if rc!=0 {return Err(io::Error::last_os_error().into());}
        // SAFETY: geteuid has no arguments or preconditions.
        let uid=unsafe {libc::geteuid()};
        ensure!(len as usize==size_of::<libc::ucred>() && cred.uid==uid && cred.pid>0,
                "volatile source peer identity mismatch");
        Ok(())
    }

    // A full accept queue must never leave a publisher blocked in connect.
    // Linux local stream connects succeed immediately or fail on a full queue.
    fn connect(name:&[u8;32]) -> Result<UnixStream> {
        // SAFETY: the initialized descriptor is immediately owned by the
        // stream. The address uses a zero prefix and a fixed 32-byte name.
        let fd=unsafe {libc::socket(libc::AF_UNIX,libc::SOCK_STREAM|libc::SOCK_CLOEXEC|libc::SOCK_NONBLOCK,0)};
        if fd<0 {return Err(io::Error::last_os_error().into());}
        let stream=unsafe {UnixStream::from_raw_fd(fd)};
        let mut addr:libc::sockaddr_un=unsafe {zeroed()};
        addr.sun_family=libc::AF_UNIX as libc::sa_family_t;
        for (dst,byte) in addr.sun_path[1..=name.len()].iter_mut().zip(name) {*dst=*byte as libc::c_char;}
        let len=offset_of!(libc::sockaddr_un,sun_path)+1+name.len();
        // SAFETY: addr is initialized and len is within its sun_path.
        let rc=unsafe {libc::connect(fd,(&addr as *const libc::sockaddr_un).cast(),len as libc::socklen_t)};
        if rc!=0 {return Err(io::Error::last_os_error().into());}
        authenticate(&stream)?;
        stream.set_nonblocking(false)?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        stream.set_read_timeout(Some(Duration::from_secs(60)))?;
        Ok(stream)
    }

    pub(super) fn probe(dir:&Path) -> Result<()> {
        // Closing the authenticated stream without a payload is a probe.
        drop(connect(&key(dir)?)?);
        Ok(())
    }

    fn fields(d:&Document)->[&str;3] { [&d.url,&d.title,&d.text] }

    fn width(d:&Document) -> Result<usize> {
        let mut size=HEADER;
        for (field,limit) in fields(d).into_iter().zip(LIMITS) {
            ensure!(field.len()<=limit,"volatile field exceeds its input limit");
            size+=field.len();
        }
        Ok(size)
    }

    fn write_batch(mut out:impl Write,ids:&[i64],docs:&[Document])->Result<()> {
        ensure!(!docs.is_empty() && docs.len()==ids.len() && ids.len()<=COUNT,"invalid volatile count");
        out.write_all(VERSION)?;
        out.write_all(&(ids.len() as u32).to_le_bytes())?;
        let mut bytes=0;
        for (&id,doc) in ids.iter().zip(docs) {
            bytes+=width(doc)?;
            ensure!(id>0 && bytes<=BYTES,"invalid volatile input");
            out.write_all(&id.to_le_bytes())?;
            for field in fields(doc) {out.write_all(&(field.len() as u32).to_le_bytes())?;}
            for field in fields(doc) {out.write_all(field.as_bytes())?;}
        }
        out.flush()?;
        Ok(())
    }

    pub(super) fn send(dir:&Path,ids:&[i64],docs:&[Document])->Result<()> {
        ensure!(ids.len()==docs.len(),"mismatched volatile IDs");
        let name=key(dir)?;
        let mut first=0;
        while first<docs.len() {
            let mut size=0;
            let mut end=first;
            for d in docs[first..].iter().take(COUNT) {
                let add=width(d)?;
                if size+add>BYTES {break;}
                size+=add;
                end+=1;
            }
            ensure!(end>first,"oversized volatile record");
            let mut peer=connect(&name)?;
            write_batch(BufWriter::with_capacity(64<<10,&peer),&ids[first..end],&docs[first..end])?;
            peer.shutdown(Shutdown::Write)?;
            let mut ack=[0u8;1];
            peer.read_exact(&mut ack)?;
            ensure!(ack==[1],"volatile reader rejected the source");
            first=end;
        }
        Ok(())
    }

    fn read_batch(mut input:impl Read)->Result<Vec<(i64,Document)>> {
        let mut header=[0u8;12];
        if input.read(&mut header[..1])?==0 {return Ok(Vec::new());}
        input.read_exact(&mut header[1..])?;
        ensure!(&header[..8]==VERSION,"unknown volatile channel version");
        let count=u32::from_le_bytes(header[8..].try_into()?) as usize;
        ensure!((1..=COUNT).contains(&count),"invalid volatile count");
        let mut batch=Vec::with_capacity(count);
        let mut budget=BYTES;
        for _ in 0..count {
            let mut record=[0u8;HEADER];
            input.read_exact(&mut record)?;
            let id=i64::from_le_bytes(record[..8].try_into()?);
            ensure!(id>0 && budget>=HEADER,"invalid volatile record");
            budget-=HEADER;
            let mut values=[String::new(),String::new(),String::new()];
            for ((raw,limit),value) in record[8..].chunks_exact(4).zip(LIMITS).zip(&mut values) {
                let len=u32::from_le_bytes(raw.try_into()?) as usize;
                ensure!(len<=limit && len<=budget,"invalid volatile field extent");
                budget-=len;
                let mut bytes=vec![0u8;len];
                input.read_exact(&mut bytes)?;
                *value=String::from_utf8(bytes)?;
            }
            let [url,title,text]=values;
            batch.push((id,Document{url,title,text,..Default::default()}));
        }
        ensure!(input.read(&mut [0u8;1])?==0,"trailing volatile record");
        Ok(batch)
    }

    fn deliver(dir:&Path,mut peer:UnixStream)->Result<()> {
        authenticate(&peer)?;
        peer.set_read_timeout(Some(Duration::from_secs(5)))?;
        peer.set_write_timeout(Some(Duration::from_secs(5)))?;
        let batch=read_batch(BufReader::with_capacity(64<<10,&peer))?;
        if batch.is_empty() {return Ok(());}
        let result=super::super::receive(dir,batch);
        peer.write_all(&[u8::from(result.is_ok())])?;
        result
    }

    pub(super) fn listen(dir:&Path)->Result<()> {
        let dir=dir.canonicalize()?;
        let name=key(&dir)?;
        let server=UnixListener::bind_addr(&SocketAddr::from_abstract_name(name)?)?;
        std::thread::Builder::new().name("sift-phrase-feed".into()).spawn(move|| {
            loop {
                match server.accept() {
                    Ok((peer,_))=>{
                        if let Err(e)=deliver(&dir,peer) {
                            eprintln!("Volatile source delivery failed: {e:#}");
                        }
                    }
                    Err(e) if e.kind()==io::ErrorKind::Interrupted=>continue,
                    Err(_)=>std::thread::sleep(Duration::from_millis(250)),
                }
            }
        })?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn transport_preserves_utf8_and_rejects_bad_extents() -> Result<()> {
            let doc=Document{url:"https://example.test/1".into(),title:"علم".into(),
                             text:"Café test\nsecond line".into(),..Default::default()};
            let mut frame=Vec::new();
            write_batch(&mut frame,&[5],std::slice::from_ref(&doc))?;
            let got=read_batch(frame.as_slice())?;
            assert_eq!(got.len(),1);
            assert_eq!(got[0].0,5);
            assert_eq!(fields(&got[0].1),fields(&doc));
            assert!(read_batch(&frame[..frame.len()-1]).is_err());
            frame.push(0);
            assert!(read_batch(frame.as_slice()).is_err());
            frame[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(read_batch(frame.as_slice()).is_err());
            Ok(())
        }

        #[test]
        fn abstract_address_does_not_create_store_files() -> Result<()> {
            let root=tempfile::tempdir()?;
            let name=key(root.path())?;
            let server=UnixListener::bind_addr(&SocketAddr::from_abstract_name(name)?)?;
            probe(root.path())?;
            let (mut client,_)=server.accept()?;
            authenticate(&client)?;
            assert!(read_batch(&mut client)?.is_empty());
            assert_eq!(root.path().read_dir()?.count(),0);
            drop(server);
            assert!(probe(root.path()).is_err());
            Ok(())
        }
    }
}
