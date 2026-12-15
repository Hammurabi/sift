//! Exact URL interning. Only the two copies in docs (row and unique index)
//! are encoded. FTS, the frontier, link identities and blocks use full URLs.
use anyhow::{ensure, Result};
use rusqlite::{Connection, OptionalExtension};
use std::borrow::Cow;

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
