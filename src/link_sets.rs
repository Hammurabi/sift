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
    // The tag is a 128-bit BLAKE3 fingerprint. Compare multiplicities
    // with a wrapping multiset checksum, without a GROUP BY temp tree.
    let mut references = 0i64;
    let mut sum = 0u128;
    while let Some(row) = rows.next()? {
        let encoded = row.get_ref(0)?.as_blob()?;
        let edges = decode(db, encoded)?;
        if matches!(edges, Cow::Owned(_)) {
            references += 1;
            sum = sum.wrapping_add(u128::from_le_bytes(encoded[..16].try_into()?));
        }
        ensure!(edges.len()%EDGE == 0 && edges.chunks_exact(EDGE).all(|e| matches!(e[16],1|4)),
                "invalid graph edge");
    }
    let mut sets = db.prepare("SELECT tag,refs FROM link_sets")?;
    let mut expected = sets.query([])?;
    while let Some(row) = expected.next()? {
        let key = u128::from_le_bytes(row.get_ref(0)?.as_blob()?.try_into()?);
        let count: i64 = row.get(1)?;
        ensure!(count > 0 && count <= references, "invalid link set count");
        sum = sum.wrapping_sub(key.wrapping_mul(count as u128));
        references -= count;
    }
    ensure!(references == 0 && sum == 0, "link reference mismatch");
    Ok(())
}
