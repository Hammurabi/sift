//! Share a repeated destination list without changing the sampled edges.
use super::{Connection, OptionalExtension, Result, EDGE};
use anyhow::ensure;
use std::{borrow::Cow, cell::RefCell};

thread_local! {
    // Only an admission hint. Eviction, collisions and rollbacks can at
    // worst change the compression ratio. Each connection verifies bytes.
    static SEEN: RefCell<[[u8; 16]; 512]> = const { RefCell::new([[0; 16]; 512]) };
}

fn tag(edges: &[u8]) -> [u8;16] {
    blake3::hash(edges).as_bytes()[..16].try_into().unwrap()
}

pub(super) fn encode(db: &Connection, mut edges: Vec<u8>) -> Result<Vec<u8>> {
    if edges.len() < EDGE * 4 { return Ok(edges); }
    let key = tag(&edges);
    let slot = usize::from(u16::from_le_bytes([key[0], key[1]])) & 511;
    let repeated = SEEN.with(|seen| std::mem::replace(&mut seen.borrow_mut()[slot], key) == key);
    if !repeated { return Ok(edges); }
    let same = db.prepare_cached("SELECT edges=?2 FROM link_sets WHERE tag=?1")?
        .query_row(rusqlite::params![&key[..], &edges], |r| r.get::<_, bool>(0)).optional()?;
    match same {
        Some(false) => return Ok(edges),
        Some(true) => {}
        None => {
            db.prepare_cached("INSERT INTO link_sets(tag,edges) VALUES(?,?)")?
                .execute(rusqlite::params![&key[..], &edges])?;
        }
    }
    edges.clear();
    edges.extend_from_slice(&key);
    edges.push(0);
    Ok(edges)
}

pub(super) fn decode<'a>(db: &Connection, encoded: &'a [u8]) -> Result<Cow<'a, [u8]>> {
    if encoded.len() == EDGE && encoded[16] == 0 {
        let edges: Vec<u8> = db.prepare_cached("SELECT edges FROM link_sets WHERE tag=?")?
            .query_row([&encoded[..16]], |r| r.get(0))?;
        ensure!(tag(&edges) == encoded[..16], "link set checksum mismatch");
        Ok(Cow::Owned(edges))
    } else {
        Ok(Cow::Borrowed(encoded))
    }
}

pub(super) fn check(db: &Connection) -> Result<()> {
    let mut scan = db.prepare("SELECT links FROM ranks INDEXED BY rank_sources WHERE links IS NOT NULL")?;
    let mut rows = scan.query([])?;
    let mut references = 0i64;
    while let Some(row) = rows.next()? {
        let encoded = row.get_ref(0)?.as_blob()?;
        let edges = decode(db, encoded)?;
        if matches!(edges, Cow::Owned(_)) { references += 1; }
        ensure!(edges.len()%EDGE == 0 && edges.chunks_exact(EDGE).all(|e| matches!(e[16],1|4)),
                "invalid graph edge");
    }
    let count: i64 = db.query_row("SELECT coalesce(sum(refs),0) FROM link_sets", [], |r| r.get(0))?;
    ensure!(count == references && !db.prepare(
        "WITH expected AS (
          SELECT substr(links,1,16) tag, count(*) n FROM ranks INDEXED BY rank_sources
          WHERE links IS NOT NULL AND length(links)=17 AND substr(links,17,1)=x'00'
          GROUP BY substr(links,1,16))
         SELECT 1 FROM link_sets LEFT JOIN expected USING(tag) WHERE refs IS NOT n LIMIT 1"
    )?.exists([])?, "link reference mismatch");
    Ok(())
}
