//! Exact URL storage. New Balanced stores keep one canonical URL and index
//! two slices. Prefix-interned stores retain their original key format.
use anyhow::{ensure, Result};
use rusqlite::{Connection, OptionalExtension};
use std::borrow::Cow;

// Most keys start with an HTTP scheme. Sample past it and at the tail.
// The final comparison is always against the complete key, even if all
// slices collide. Older stores use their existing unique URL index.
macro_rules! predicate {
    ($arg:literal) => {
        concat!("substr(url,9,7)=substr(", $arg, ",9,7) AND substr(url,-7)=substr(",
                $arg, ",-7) AND url IS ", $arg)
    };
}
pub(crate) use predicate;

pub(super) fn init_sampled(db: &Connection) -> Result<()> {
    // Rowid already breaks timestamp ties in ascending order. Changing
    // these declarations only on creation leaves old tables untouched.
    let schema = super::SCHEMA
        .replace("url TEXT NOT NULL UNIQUE,", "url TEXT NOT NULL,")
        .replace("docs(timestamp DESC,id)", "docs(timestamp DESC)");
    db.execute_batch(&schema)?;
    db.execute_batch(concat!(
        "CREATE INDEX url_candidates ON docs(substr(url,9,7),substr(url,-7));
         CREATE TRIGGER unique_url_insert BEFORE INSERT ON docs
         WHEN EXISTS (SELECT 1 FROM docs WHERE ", predicate!("NEW.url"), ")
         BEGIN SELECT RAISE(ABORT,'duplicate document URL'); END;
         CREATE TRIGGER unique_url_update BEFORE UPDATE OF url ON docs
         WHEN OLD.url IS NOT NEW.url AND EXISTS (
            SELECT 1 FROM docs WHERE ", predicate!("NEW.url"), " AND id<>OLD.id)
         BEGIN SELECT RAISE(ABORT,'duplicate document URL'); END;"
    ))?;
    Ok(())
}

pub fn enabled(db: &Connection) -> Result<bool> {
    Ok(db.prepare_cached(
        "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='url_prefixes'"
    )?.exists([])?)
}

pub fn init(db: &Connection) -> Result<()> {
    // With binary collation the range [@12/, @120) is exactly prefix 12.
    // This avoids a frequently rewritten reference counter on busy hosts.
    db.execute_batch(
        "CREATE TABLE url_prefixes(id INTEGER PRIMARY KEY, prefix TEXT NOT NULL UNIQUE);
         CREATE TRIGGER release_url_prefix AFTER DELETE ON docs
         WHEN substr(old.url,1,1)='@' BEGIN
            DELETE FROM url_prefixes WHERE id=CAST(substr(old.url,2) AS INTEGER)
              AND NOT EXISTS (SELECT 1 FROM docs
                WHERE url>=substr(old.url,1,instr(old.url,'/'))
                  AND url<(substr(old.url,1,instr(old.url,'/')-1)||'0'));
         END;"
    )?;
    Ok(())
}

// Stable on-disk rule. Include at most one directory and no query string.
// Canonical HTTP(S) URLs can never themselves start with the key marker.
fn split(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let path = rest.split('?').next()?;
    let mut slashes = path.match_indices('/');
    let first = slashes.next()?.0;
    let end = slashes.next().map_or(first, |v| v.0);
    let n = url.len() - rest.len() + if end <= 128 { end } else { first } + 1;
    (n >= 16).then(|| url.split_at(n))
}

pub fn key<'a>(db: &Connection, url: &'a str, create: bool) -> Result<Cow<'a, str>> {
    let Some((prefix, suffix)) = split(url) else { return Ok(Cow::Borrowed(url)); };
    if !enabled(db)? { return Ok(Cow::Borrowed(url)); }
    let id: Option<i64> = db.prepare_cached("SELECT id FROM url_prefixes WHERE prefix=?")?
        .query_row([prefix], |r| r.get(0)).optional()?;
    let id = match id {
        Some(id) => id,
        None if !create => return Ok(Cow::Borrowed(url)),
        None => {
            db.prepare_cached("INSERT INTO url_prefixes(prefix) VALUES(?)")?.execute([prefix])?;
            db.last_insert_rowid()
        }
    };
    Ok(Cow::Owned(format!("@{id}/{suffix}")))
}

// Only fixed SQL fragments authored here or by the query planner. User
// filters remain bound parameters. Point lookups use key() to stay indexed.
pub fn expand<'a>(db: &Connection, sql: &'a str) -> Result<Cow<'a, str>> {
    if !sql.contains("d.url") || !enabled(db)? { return Ok(Cow::Borrowed(sql)); }
    Ok(Cow::Owned(sql.replace("d.url", "(CASE WHEN substr(d.url,1,1)='@'
        THEN (SELECT prefix FROM url_prefixes WHERE id=CAST(substr(d.url,2) AS INTEGER))
             ||substr(d.url,instr(d.url,'/')+1) ELSE d.url END)")))
}

pub fn check(db: &Connection) -> Result<()> {
    if enabled(db)? {
        let mut q = db.prepare(&expand(db, "SELECT url,d.url FROM docs d")?)?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let raw = row.get_ref(0)?.as_str()?;
            let url = row.get_ref(1)?.as_str()?;
            ensure!(key(db, url, false)? == raw, "invalid URL dictionary key");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Connection, Result, init_sampled};

    #[test]
    fn sampled_keys_are_exact_and_indexed() -> Result<()> {
        let db = Connection::open_in_memory()?;
        init_sampled(&db)?;
        // A later writer runs the ordinary IF NOT EXISTS declarations.
        db.execute_batch(super::super::SCHEMA)?;
        let a = "https://example.test/one/common-tail";
        let b = "https://example.test/two/common-tail";
        let add = "INSERT INTO docs(url,host,title,lang,tier,timestamp,quality,
                     body,digest,description,size,utility)
                   VALUES(?1,'example.test','','en','full',123,1,X'00',randomblob(32),'',42,1)";
        db.execute(add, [a])?;
        db.execute(add, [b])?;
        assert_eq!(db.query_row("SELECT count(*) FROM docs WHERE
            substr(url,9,7)=substr(?1,9,7) AND substr(url,-7)=substr(?1,-7)",
            [a], |r| r.get::<_, i64>(0))?, 2);
        assert!(db.execute(add, [a]).is_err());
        assert!(db.execute("UPDATE docs SET url=? WHERE id=2", [a]).is_err());
        let lookup = concat!("SELECT id FROM docs WHERE ", predicate!("?1"));
        let id = |url: &str| db.query_row(lookup, [url], |r| r.get::<_, i64>(0));
        assert_eq!((id(a)?, id(b)?), (1, 2));
        crate::ranking::init(&db)?;
        let rank = "INSERT INTO ranks(id,seo,pagerank,identity,signals) VALUES(?1,0,0,?2,0)";
        let left = [1u8;16];
        let mut right = left;
        right[15] = 2;
        db.execute(rank, rusqlite::params![1,&left[..]])?;
        db.execute(rank, rusqlite::params![2,&right[..]])?;
        assert!(db.execute("UPDATE ranks SET identity=? WHERE id=2", [&left[..]]).is_err());
        assert_eq!(db.query_row("SELECT id FROM ranks WHERE substr(identity,1,5)=substr(?1,1,5)
            AND identity=?1",[&right[..]],|r|r.get::<_,i64>(0))?, 2);
        let plan = db.query_row(&format!("EXPLAIN QUERY PLAN {lookup}"), [b],
            |r| r.get::<_, String>(3))?;
        assert!(plan.contains("SEARCH") && plan.contains("url_candidates"), "{plan}");
        let query = "SELECT id FROM docs ORDER BY timestamp DESC,id LIMIT 10";
        let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {query}"))?;
        let plans = stmt.query_map([], |r| r.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert!(plans.iter().any(|line| line.contains("by_time")));
        assert!(plans.iter().all(|line| !line.contains("TEMP B-TREE")));
        assert_eq!(db.execute(concat!("DELETE FROM docs WHERE ", predicate!("?1")), [a])?, 1);
        assert_eq!(id(b)?, 2);
        db.execute(add, [a])?;
        assert_eq!(id(a)?, 3);
        Ok(())
    }
}
