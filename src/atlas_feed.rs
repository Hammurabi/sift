//! Balanced source records for rebuilding immutable Atlas shards. The stored
//! document display may be a short passage, so capture the accepted fields
//! before discarding the input. All feed writes use the document transaction.
use anyhow::{ensure, Result};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// Only the initial open needs the CLI option. Other writers (including
// connections created on worker threads) detect the setting in the database.
static REQUEST: OnceLock<PathBuf> = OnceLock::new();
static PROJECT: OnceLock<PathBuf> = OnceLock::new();

static EXACT: OnceLock<PathBuf> = OnceLock::new();

pub fn request_exact(dir:&Path)->Result<()> {
    request_projection(dir)?;
    ensure!(EXACT.get_or_init(||dir.to_owned()).as_path()==dir,"another exact store was requested");
    Ok(())
}
pub(crate) fn exact_requested(dir:&Path)->bool {
    EXACT.get().is_some_and(|p|p.as_path()==dir)
}

pub fn request_projection(dir: &Path) -> Result<()> {
    request(dir)?;
    ensure!(PROJECT.get_or_init(|| dir.to_owned()).as_path()==dir,
            "a compact projection was requested for another directory");
    Ok(())
}

pub(crate) fn projecting(dir:&Path) -> bool {
    PROJECT.get().is_some_and(|p| p.as_path()==dir)
}

/// Request a feed for one directory, without enabling it on unrelated stores.
pub fn request(dir: &Path) -> Result<()> {
    ensure!(REQUEST.get_or_init(|| dir.to_owned()).as_path() == dir,
            "an Atlas feed was requested for another directory");
    Ok(())
}

pub(crate) fn requested(dir: &Path) -> bool {
    REQUEST.get().is_some_and(|p| p.as_path() == dir)
}

const SCHEMA: &str = "
    CREATE TABLE atlas_feed_meta(
        id INTEGER PRIMARY KEY CHECK(id=1), version INTEGER NOT NULL CHECK(version=1)
    );
    INSERT INTO atlas_feed_meta VALUES(1,1);
    CREATE TABLE atlas_feed(
        id INTEGER PRIMARY KEY REFERENCES docs(id) ON DELETE CASCADE CHECK(id>0),
        payload BLOB NOT NULL CHECK(length(payload)>0)
    );
    CREATE TABLE atlas_versions(
        bucket INTEGER PRIMARY KEY CHECK(bucket>=0),
        token BLOB NOT NULL CHECK(length(token)=16)
    );
    CREATE TRIGGER atlas_feed_insert AFTER INSERT ON atlas_feed BEGIN
        INSERT INTO atlas_versions VALUES((new.id-1)/4096,randomblob(16))
        ON CONFLICT(bucket) DO UPDATE SET token=excluded.token;
    END;
    CREATE TRIGGER atlas_feed_update AFTER UPDATE OF payload ON atlas_feed
    WHEN old.payload<>new.payload BEGIN
        INSERT INTO atlas_versions VALUES((new.id-1)/4096,randomblob(16))
        ON CONFLICT(bucket) DO UPDATE SET token=excluded.token;
    END;
    CREATE TRIGGER atlas_feed_delete AFTER DELETE ON atlas_feed BEGIN
        INSERT INTO atlas_versions VALUES((old.id-1)/4096,randomblob(16))
        ON CONFLICT(bucket) DO UPDATE SET token=excluded.token;
    END;
";

// Keep publication metadata in the same SQLite snapshot as the accepted
// records. Separate clocks let readers tolerate newly added pages without
// ever treating a withdrawal or replacement as a harmless append. The byte
// counter avoids scanning every on-disk shard inside the writer lock.
const PUBLICATIONS: &str = "
    CREATE TABLE IF NOT EXISTS atlas_clock(
        id INTEGER PRIMARY KEY CHECK(id=1),
        rev INTEGER NOT NULL DEFAULT 0,
        published INTEGER NOT NULL DEFAULT 0,
        invalidated INTEGER NOT NULL DEFAULT 0,
        bytes INTEGER NOT NULL DEFAULT 0 CHECK(bytes >= 0)
    );
    INSERT OR IGNORE INTO atlas_clock(id) VALUES(1);
    CREATE TABLE IF NOT EXISTS atlas_invalidations(
        bucket INTEGER PRIMARY KEY, rev INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS atlas_publications(
        bucket INTEGER PRIMARY KEY CHECK(bucket>=0),
        token BLOB NOT NULL,
        manifest TEXT NOT NULL CHECK(
            json_type(manifest,'$.bytes') IS 'integer' AND json_extract(manifest,'$.bytes')>=0
        )
    );
    CREATE TRIGGER IF NOT EXISTS atlas_version_added AFTER INSERT ON atlas_versions BEGIN
        UPDATE atlas_clock SET rev=rev+1 WHERE id=1;
    END;
    CREATE TRIGGER IF NOT EXISTS atlas_version_changed AFTER UPDATE ON atlas_versions BEGIN
        UPDATE atlas_clock SET rev=rev+1 WHERE id=1;
    END;
    CREATE TRIGGER IF NOT EXISTS atlas_replaced AFTER UPDATE OF payload ON atlas_feed
    WHEN old.payload<>new.payload BEGIN
        UPDATE atlas_clock SET invalidated=invalidated+1 WHERE id=1;
        INSERT INTO atlas_invalidations VALUES((old.id-1)/4096,(SELECT invalidated FROM atlas_clock WHERE id=1))
        ON CONFLICT(bucket) DO UPDATE SET rev=excluded.rev;
    END;
    CREATE TRIGGER IF NOT EXISTS atlas_withdrawn AFTER DELETE ON atlas_feed BEGIN
        UPDATE atlas_clock SET invalidated=invalidated+1 WHERE id=1;
        INSERT INTO atlas_invalidations VALUES((old.id-1)/4096,(SELECT invalidated FROM atlas_clock WHERE id=1))
        ON CONFLICT(bucket) DO UPDATE SET rev=excluded.rev;
    END;
    CREATE TRIGGER IF NOT EXISTS atlas_published AFTER INSERT ON atlas_publications BEGIN
        UPDATE atlas_clock SET rev=rev+1, published=published+1,
            bytes=bytes+json_extract(new.manifest,'$.bytes') WHERE id=1;
    END;
    CREATE TRIGGER IF NOT EXISTS atlas_republished AFTER UPDATE ON atlas_publications BEGIN
        UPDATE atlas_clock SET rev=rev+1, published=published+1,
            bytes=bytes-json_extract(old.manifest,'$.bytes')+json_extract(new.manifest,'$.bytes') WHERE id=1;
    END;
    CREATE TRIGGER IF NOT EXISTS atlas_unpublished AFTER DELETE ON atlas_publications BEGIN
        UPDATE atlas_clock SET rev=rev+1, published=published+1,
            bytes=bytes-json_extract(old.manifest,'$.bytes') WHERE id=1;
    END;
";

// Scheduling only scans changed ranges. Publication acknowledges the version
// actually captured by the worker, never a later append with the same bucket.
const QUEUE:&str="
    CREATE TABLE atlas_pending(bucket INTEGER PRIMARY KEY);
    INSERT INTO atlas_pending SELECT v.bucket FROM atlas_versions v
      LEFT JOIN atlas_publications p USING(bucket) WHERE p.token IS NOT v.token;
    CREATE TRIGGER atlas_queue_new AFTER INSERT ON atlas_versions BEGIN
        INSERT INTO atlas_pending VALUES(new.bucket) ON CONFLICT DO NOTHING;
    END;
    CREATE TRIGGER atlas_queue_changed AFTER UPDATE ON atlas_versions BEGIN
        INSERT INTO atlas_pending VALUES(new.bucket) ON CONFLICT DO NOTHING;
    END;
    CREATE TRIGGER atlas_ack_new AFTER INSERT ON atlas_publications BEGIN
        DELETE FROM atlas_pending WHERE bucket=new.bucket AND
            new.token=(SELECT token FROM atlas_versions WHERE bucket=new.bucket);
    END;
    CREATE TRIGGER atlas_ack_changed AFTER UPDATE ON atlas_publications BEGIN
        DELETE FROM atlas_pending WHERE bucket=new.bucket AND
            new.token=(SELECT token FROM atlas_versions WHERE bucket=new.bucket);
    END;
    CREATE TRIGGER atlas_queue_removed AFTER DELETE ON atlas_publications BEGIN
        INSERT INTO atlas_pending VALUES(old.bucket) ON CONFLICT DO NOTHING;
    END;
";

// New IDs grow monotonically. A watermark covers every append, so the
// exceptional set only needs records for edits and withdrawals. The latest
// publication number per bucket is sufficient to replay any missed updates.
const DELTAS:&str="
    CREATE TABLE atlas_touches(id INTEGER PRIMARY KEY);
    CREATE TRIGGER atlas_touch_update AFTER UPDATE OF payload ON atlas_feed
       WHEN old.payload<>new.payload BEGIN
        INSERT INTO atlas_touches VALUES(new.id) ON CONFLICT DO NOTHING;
    END;
    CREATE TRIGGER atlas_touch_remove AFTER DELETE ON atlas_feed BEGIN
        INSERT INTO atlas_touches VALUES(old.id) ON CONFLICT DO NOTHING;
    END;
    CREATE TABLE atlas_totals(id INTEGER PRIMARY KEY,documents INTEGER,tokens INTEGER,files INTEGER);
    INSERT INTO atlas_totals VALUES(1,0,0,0);
    CREATE TABLE atlas_editions(bucket INTEGER PRIMARY KEY,edition INTEGER NOT NULL,
                                deferred INTEGER NOT NULL);
    CREATE INDEX atlas_by_edition ON atlas_editions(edition);
    CREATE INDEX atlas_deferred ON atlas_editions(bucket) WHERE deferred=1;
    CREATE TRIGGER atlas_drop_totals AFTER DELETE ON atlas_publications BEGIN
        DELETE FROM atlas_editions WHERE bucket=old.bucket;
        UPDATE atlas_totals SET documents=documents-coalesce(json_extract(old.manifest,'$.docs'),0),
                tokens=tokens-coalesce(json_extract(old.manifest,'$.tokens'),0),
                files=files-coalesce(json_array_length(old.manifest,'$.parts'),0);
    END;

";

pub(crate) fn status(db:&Connection)->Result<serde_json::Value> {
    if !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE name='atlas_pending'")?.exists([])? {
        return Ok(serde_json::Value::Null);
    }
    if crate::draft19::enabled(db)? {return crate::draft19::status(db);}
    Ok(db.prepare_cached("SELECT published, invalidated, bytes,
        (SELECT count(*) FROM atlas_pending), (SELECT count(*) FROM atlas_publications)
        FROM atlas_clock WHERE id=1")?.query_row([],|r|Ok(serde_json::json!({
            "publication":r.get::<_,i64>(0)?, "invalidations":r.get::<_,i64>(1)?,
            "bytes":r.get::<_,i64>(2)?, "pending_ranges":r.get::<_,i64>(3)?,
            "published_ranges":r.get::<_,i64>(4)?
        })))?)
}

pub(crate) fn published_bytes(db: &Connection) -> Result<u64> {
    if !db.prepare_cached(
        "SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='atlas_clock'"
    )?.exists([])? {
        return Ok(0);
    }
    Ok(db.prepare_cached("SELECT bytes FROM atlas_clock WHERE id=1")?
        .query_row([], |r| r.get::<_,i64>(0))?.try_into()?)
}

pub(crate) fn enabled(db: &Connection) -> Result<bool> {
    Ok(db.prepare_cached(
        "SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='atlas_feed_meta'"
    )?.exists([])?)
}

pub(crate) fn unified(db:&Connection)->Result<bool> {
    Ok(db.prepare_cached("SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name='atlas_books'")?
       .exists([])?)
}

// A fresh Balanced collection has no second positional index. Retain the
// empty legacy tables for common metadata, maintenance and SQL compatibility.
// Version 3 is only created on a new collection. Older writers fail closed.
const UNIFIED:&str="
    DROP TABLE atlas_feed_meta;
    CREATE TABLE atlas_feed_meta(id INTEGER PRIMARY KEY CHECK(id=1),version INTEGER NOT NULL CHECK(version=2));
    INSERT INTO atlas_feed_meta VALUES(1,2);
    CREATE TABLE atlas_books(id INTEGER PRIMARY KEY AUTOINCREMENT,data BLOB NOT NULL);
    DROP TRIGGER IF EXISTS packed_new;
    DROP TRIGGER IF EXISTS packed_removed;
    CREATE TRIGGER packed_new AFTER INSERT ON docs WHEN 0 BEGIN SELECT 1; END;
    CREATE TRIGGER packed_removed AFTER DELETE ON docs WHEN 0 BEGIN SELECT 1; END;
    UPDATE packed_state SET pending=0,estimate=0,stale=0 WHERE id=1;
";

#[cfg(test)]
pub(crate) const PROJECTION: &str = "
    DROP TABLE atlas_feed_meta;
    CREATE TABLE atlas_feed_meta(id INTEGER PRIMARY KEY CHECK(id=1),version INTEGER NOT NULL CHECK(version=3));
    INSERT INTO atlas_feed_meta VALUES(1,3);
    CREATE TABLE atlas_sealed(bucket INTEGER PRIMARY KEY);
    CREATE TABLE atlas_leaves(id INTEGER PRIMARY KEY,data BLOB NOT NULL);
";

pub(crate) fn init(db: &Connection, requested: bool) -> Result<()> {
    initialize(db, requested, false)
}

pub(crate) fn initialize(db: &Connection, requested: bool, projection: bool) -> Result<()> {
    let count: i64 = db.query_row(
        "SELECT count(*) FROM main.sqlite_schema WHERE name IN
            ('atlas_feed_meta','atlas_feed','atlas_versions',
             'atlas_feed_insert','atlas_feed_update','atlas_feed_delete')",
        [], |r| r.get(0))?;
    if count > 0 {
        ensure!(!projection || crate::draft19::enabled(db)?,
              "--snapshot-swap requires a separate new Balanced directory");
        ensure!(count == 6 && db.prepare(
            "SELECT 1 FROM atlas_feed_meta WHERE id=1 AND version=?"
        )?.exists([if crate::draft19::enabled(db)? {crate::draft19::snapshot_format(db)? as i64} else if crate::seal19::enabled(db)? {3} else if unified(db)? {2} else {1}])?, "incomplete or unsupported Atlas feed");
    } else if requested {
        ensure!(!db.prepare("SELECT 1 FROM docs LIMIT 1")?.exists([])?
                && !db.prepare("SELECT 1 FROM packed_segments LIMIT 1")?.exists([])?
                && !db.prepare("SELECT 1 FROM packed_dead LIMIT 1")?.exists([])?,
                "--balanced requires an empty store or an existing Atlas feed. Reimport the original documents into a new directory");
        db.execute_batch(SCHEMA)?;
        db.execute_batch(UNIFIED)?;
        if projection {crate::draft19::init(db)?;}
    }
    if requested || count > 0 {
        // Also upgrade a previously journaled store on its first writer open.
        db.execute_batch(PUBLICATIONS)?;
        if !db.prepare("SELECT 1 FROM sqlite_schema WHERE name='atlas_pending'")?.exists([])? {
            db.execute_batch(QUEUE)?;
        }
        if !db.prepare("SELECT 1 FROM sqlite_schema WHERE name='atlas_editions'")?.exists([])? {
            // Previous-format snapshots are rebuildable. Queue every prior
            // range before installing the new incremental counters.
            db.execute_batch("DELETE FROM atlas_publications;")?;
            db.execute_batch(DELTAS)?;
        }
    }
    Ok(())
}

pub(crate) fn save(db: &Connection, id: i64, data: &[u8]) -> Result<()> {
    // Metadata unrelated to the feed, such as outgoing links, can change
    // without requiring a new snapshot. Never invalidate a bucket on a no-op.
    db.prepare_cached(
        "INSERT INTO atlas_feed(id,payload) VALUES(?,?)
         ON CONFLICT(id) DO UPDATE SET payload=excluded.payload
         WHERE atlas_feed.payload<>excluded.payload"
    )?.execute(params![id, data])?;
    Ok(())
}

pub(crate) fn check(db: &Connection) -> Result<()> {
    if enabled(db)? {
        if crate::seal19::enabled(db)? {
            crate::leaf19::check(db)?;
            ensure!(!db.prepare("SELECT 1 FROM atlas_sealed LEFT JOIN atlas_publications USING(bucket)
                WHERE manifest IS NULL LIMIT 1")?.exists([])?, "missing primary Atlas publication");
        }
        // pragma_foreign_key_check in Store::check already covers orphan rows.
        ensure!(!db.prepare(
            "SELECT 1 FROM docs d
             LEFT JOIN atlas_feed f ON f.id=d.id
             LEFT JOIN atlas_versions v ON v.bucket=(d.id-1)/4096
             WHERE f.id IS NULL OR v.token IS NULL LIMIT 1"
        )?.exists([])?, "incomplete Atlas feed or missing bucket token");
        if crate::draft19::enabled(db)? { return Ok(()); }
        let total: u64 = db.query_row(
            "SELECT COALESCE(sum(json_extract(manifest,'$.bytes')),0) FROM atlas_publications",
            [], |r| r.get::<_,i64>(0))?.try_into()?;
        ensure!(total == published_bytes(db)?, "incorrect Atlas publication byte count");
        ensure!(!db.prepare("SELECT 1 FROM atlas_versions v
            LEFT JOIN atlas_publications p USING(bucket) LEFT JOIN atlas_pending q USING(bucket)
            WHERE (p.token IS NOT v.token) <> (q.bucket IS NOT NULL) LIMIT 1")?.exists([])?,
            "incorrect pending Atlas range");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Document;
    use crate::store::{Outcome, Store};
    use serde_json::{json, Value};

    fn document(name: &str) -> Document {
        Document {
            url: format!("https://example.test/records/{name}#fragment"),
            title: "  Long   title ".into(),
            text: format!("{name} {} مادة", "full page text ".repeat(128)),
            tier: "compact".into(), quality: 0.625, lang: "AR".into(),
            timestamp: 100, ..Document::default()
        }
    }

    fn token(db: &Connection, bucket: i64) -> Result<Vec<u8>> {
        let bytes: Vec<u8> = db.query_row(
            "SELECT token FROM atlas_versions WHERE bucket=?", [bucket], |r| r.get(0))?;
        assert_eq!(bytes.len(), 16);
        Ok(bytes)
    }

    fn clock(db: &Connection) -> Result<[i64; 4]> {
        Ok(db.query_row("SELECT rev,published,invalidated,bytes FROM atlas_clock WHERE id=1",
            [], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]))?)
    }

    #[test]
    fn upgrade_ledger_and_version_guard_are_transactional() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = Store::open(dir.path(), Some(128 << 20))?;
        // Simulate the old journal with no publication tables.
        first.db.execute_batch(SCHEMA)?;
        drop(first);
        let mut s = Store::open(dir.path(), None)?;
        assert_eq!(clock(&s.db)?, [0; 4]);
        let mut page = document("one");
        s.put(page.clone())?;
        assert_eq!(clock(&s.db)?, [1, 0, 0, 0]);
        s.put(page.clone())?;
        assert_eq!(clock(&s.db)?, [1, 0, 0, 0]);
        page.timestamp += 1;
        s.put(page.clone())?;
        assert_eq!(clock(&s.db)?, [2, 0, 1, 0]);
        let publish = "INSERT INTO atlas_publications(bucket,token,manifest)
                       VALUES(0,randomblob(16),json_object('bytes',?))
                       ON CONFLICT(bucket) DO UPDATE SET token=excluded.token,manifest=excluded.manifest";
        s.db.execute(publish, [100])?;
        assert_eq!(clock(&s.db)?, [3, 1, 1, 100]);
        s.db.execute(publish, [200])?;
        assert_eq!(clock(&s.db)?, [4, 2, 1, 200]);
        assert_eq!(s.stats()?["atlas_published_bytes"], 200);
        assert_eq!(s.atlas_available(0)?, s.budget / 5 - 200);
        assert_eq!(s.atlas_available(800)?, s.budget / 5 - 800);
        let tx = s.db.transaction()?;
        tx.execute("DELETE FROM atlas_publications", [])?;
        assert_eq!(clock(&tx)?, [5, 3, 1, 0]);
        tx.rollback()?;
        assert_eq!(clock(&s.db)?, [4, 2, 1, 200]);
        assert!(s.remove(&page.url)?);
        assert_eq!(clock(&s.db)?, [5, 2, 2, 200]);
        assert_eq!(s.db.query_row("SELECT rev FROM atlas_invalidations WHERE bucket=0",
            [], |r| r.get::<_,i64>(0))?, 2);
        Ok(())
    }

    fn record(db: &Connection, id: i64) -> Result<Value> {
        let d = crate::atlas_source::load(db,id)?;
        Ok(json!({"url":d.url,"title":d.title,"text":d.text,"quality":d.quality,
                  "lang":d.lang,"timestamp":d.timestamp}))
    }

    #[test]
    fn canonical_feed_survives_reopen_and_updates_metadata() -> Result<()> {
        let dir = tempfile::tempdir()?;
        request(dir.path())?;
        let mut s = Store::open_compact(dir.path(), None)?;
        assert_eq!(s.stats()?["atlas_feed"], true);
        let mut d = document("one");
        assert_eq!(s.put(d.clone())?, Outcome::Indexed);
        assert_eq!(record(&s.db, 1)?, json!({
            "url":"https://example.test/records/one","title":"Long title",
            "text":d.text,"quality":0.625,"lang":"ar","timestamp":100
        }));
        let original = token(&s.db, 0)?;
        assert_eq!(s.put(d.clone())?, Outcome::Updated);
        assert_eq!(token(&s.db, 0)?, original);
        drop(s);
        let mut s = Store::open(dir.path(), None)?;
        d.timestamp += 1;
        s.put(d.clone())?;
        assert_eq!(record(&s.db, 1)?["timestamp"], 101);
        let revised = token(&s.db, 0)?;
        assert_ne!(original, revised);
        d.quality = 0.75;
        d.lang = "en".into();
        s.put(d.clone())?;
        let row = record(&s.db, 1)?;
        assert_eq!(row["quality"], 0.75);
        assert_eq!(row["lang"], "en");
        let changed = token(&s.db, 0)?;
        assert_ne!(changed, revised);
        d.timestamp -= 1;
        assert_eq!(s.put(d.clone())?, Outcome::Duplicate);
        assert_eq!(changed, token(&s.db, 0)?);
        assert!(s.block(&d.url)?);
        assert!(!s.db.prepare("SELECT 1 FROM atlas_feed")?.exists([])?);
        assert_ne!(changed, token(&s.db, 0)?);
        s.check()?;
        Ok(())
    }

    #[test]
    fn opt_in_requires_empty_or_journaled_store() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        assert_eq!(s.stats()?["atlas_feed"], false);
        s.put(document("before"))?;
        let tx = s.db.transaction()?;
        assert!(init(&tx, true).is_err());
        tx.rollback()?;
        assert!(!enabled(&s.db)?);
        assert_eq!(s.stats()?["documents"], 1);
        Ok(())
    }

    #[test]
    fn direct_import_deletions_and_rollback_preserve_bucket_identity() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut s = Store::open(dir.path(), None)?;
        let tx = s.db.transaction()?;
        init(&tx, true)?;
        tx.execute("INSERT INTO sqlite_sequence(name,seq) VALUES('docs',4095)", [])?;
        tx.commit()?;
        let first = document("first");
        let mut second = document("second");
        s.put_direct_batch(vec![first.clone(),second.clone()])?;
        assert_eq!(record(&s.db, 4096)?["text"], first.text);
        assert_eq!(record(&s.db, 4097)?["text"], second.text);
        let a = token(&s.db, 0)?;
        let b = token(&s.db, 1)?;
        {
            let tx = s.db.transaction()?;
            tx.execute("DELETE FROM docs WHERE id=4096", [])?;
            assert_ne!(a, token(&tx, 0)?);
            tx.rollback()?;
        }
        assert_eq!(a, token(&s.db, 0)?);
        second.text = first.text.clone();
        assert_eq!(s.put(second)?, Outcome::Duplicate);
        assert_eq!(a, token(&s.db, 0)?);
        assert_ne!(b, token(&s.db, 1)?);
        assert!(!s.db.prepare("SELECT 1 FROM atlas_feed WHERE id=4097")?.exists([])?);
        assert!(s.remove(&first.url)?);
        assert!(!s.db.prepare("SELECT 1 FROM atlas_feed")?.exists([])?);
        assert_ne!(a, token(&s.db, 0)?);
        s.check()?;
        Ok(())
    }
}

/// Reject an explicit exact request against a pre-existing lossy store, even
/// when no writer is opened (e.g. search or emergency read-only service).
pub fn require_exact_if_present(dir: &Path) -> Result<()> {
    if dir.join(crate::store::DB).try_exists()? {
        let reader = crate::store::Store::reader(dir)?;
        ensure!(crate::draft19::exact(&reader.db)?,
                "--exact-phrases requires a fresh exact store and reimport from source");
    }
    Ok(())
}
