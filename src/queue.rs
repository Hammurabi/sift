//! Which addresses to fetch, and when to look at them again.
//!
//! A new address waits in a packed group with its neighbours and gets a row of
//! its own only when its turn comes. `seen` remembers a 56-bit hash of every
//! address ever queued.

use crate::{squeeze, store::now};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{params, types::{ToSqlOutput, Value, ValueRef}, Connection, OptionalExtension, ToSql};
use std::collections::BTreeMap;

pub const HOME: i64 = 0;
pub const FEED: i64 = 1;
pub const MAP: i64 = 2;
pub const PAGE: i64 = 3;
pub const DAY: i64 = 86_400;
/// New addresses are due this long ago, so they come before every later visit.
const FRESH: i64 = 365 * DAY;
const GROUP: usize = 1_000;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS seen(id INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS links(id INTEGER PRIMARY KEY, site INTEGER NOT NULL, kind INTEGER NOT NULL, depth INTEGER NOT NULL,
  due INTEGER NOT NULL, n INTEGER NOT NULL, urls BLOB NOT NULL);
CREATE INDEX IF NOT EXISTS links_next ON links(site, kind, due);
CREATE TABLE IF NOT EXISTS visits(id INTEGER PRIMARY KEY, site INTEGER NOT NULL, kind INTEGER NOT NULL, depth INTEGER NOT NULL,
  due INTEGER NOT NULL, fails INTEGER NOT NULL DEFAULT 0, same INTEGER NOT NULL DEFAULT 0, page INTEGER, etag TEXT, modified, url BLOB);
CREATE INDEX IF NOT EXISTS visits_next ON visits(site, kind, due);";

#[derive(Clone, Debug)]
pub struct Job {
    pub id: i64, pub url: String, pub kind: i64, pub depth: i64, pub fails: i64, pub same: i64,
    pub etag: Option<String>, pub modified: Option<String>, pub page: Option<i64>,
    /// The stored page has this very address, so the visit does not repeat it.
    pub inside: bool,
}

pub struct Link { pub url: String, pub kind: i64, pub depth: i64, pub age: i64 }

pub fn key(url: &str) -> i64 {
    use sha2::{Digest, Sha256};
    (u64::from_le_bytes(Sha256::digest(url.as_bytes())[..8].try_into().unwrap()) >> 8) as i64
}

fn pack(urls: &[&str], level: i32) -> Result<Vec<u8>> { Ok(zstd::encode_all(urls.join("\n").as_bytes(), level)?) }
fn unpack(b: &[u8]) -> Result<Vec<String>> { Ok(String::from_utf8(zstd::decode_all(b)?)?.split('\n').map(str::to_owned).collect()) }

/// Queue up to `most` addresses of one site that were never seen before. Returns how many were new.
pub fn add<'a>(db: &Connection, site: i64, links: impl Iterator<Item = &'a Link>, most: usize) -> Result<usize> {
    let mut new: BTreeMap<(i64, i64), (i64, Vec<&str>)> = BTreeMap::new();
    let mut note = db.prepare_cached("INSERT OR IGNORE INTO seen(id) VALUES(?)")?;
    let mut count = 0;
    for l in links {
        if count == most { break; }
        if note.execute([key(&l.url)])? == 0 { continue; }
        count += 1;
        // Newest first. Pages found in feeds and sitemaps precede deeper links.
        new.entry((l.kind, l.depth)).or_insert((now() - FRESH + l.depth * DAY + l.age, vec![])).1.push(&l.url);
    }
    for ((kind, depth), (due, urls)) in new {
        // Fill up the latest group first, because larger groups pack better.
        let open: Option<(i64, Vec<u8>)> = db.prepare_cached("SELECT id,urls FROM links WHERE site=?1 AND kind=?2 AND depth=?3 AND n<?4 ORDER BY due DESC LIMIT 1")?
            .query_row(params![site, kind, depth, GROUP as i64], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let old = match &open { Some(o) => unpack(&o.1)?, None => vec![] };
        let (into, rest) = urls.split_at(if open.is_some() { (GROUP - old.len().min(GROUP)).min(urls.len()) } else { 0 });
        if let (Some((id, _)), false) = (&open, into.is_empty()) {
            let all: Vec<&str> = old.iter().map(String::as_str).chain(into.iter().copied()).collect();
            db.prepare_cached("UPDATE links SET n=?,urls=? WHERE id=?")?.execute(params![all.len() as i64, pack(&all, if all.len() == GROUP { 19 } else { 3 })?, id])?;
        }
        let packed: Vec<Vec<u8>> = rest.par_chunks(GROUP).map(|g| pack(g, if g.len() == GROUP { 19 } else { 3 })).collect::<Result<_>>()?;
        for (i, (g, b)) in rest.chunks(GROUP).zip(packed).enumerate() {
            db.prepare_cached("INSERT INTO links(site,kind,depth,due,n,urls) VALUES(?,?,?,?,?,?)")?
                .execute(params![site, kind, depth, due + (into.len() + i * GROUP) as i64, g.len() as i64, b])?;
        }
    }
    Ok(count)
}

/// Move the first addresses of the next group into rows of their own.
fn take(db: &Connection, site: i64, kind: i64, want: usize, out: &mut Vec<Job>) -> Result<()> {
    while out.len() < want {
        let Some((id, depth, due, b)) = db.prepare_cached("SELECT id,depth,due,urls FROM links WHERE site=? AND kind=? ORDER BY due LIMIT 1")?
            .query_row([site, kind], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, Vec<u8>>(3)?))).optional()? else { return Ok(()) };
        let urls = unpack(&b)?;
        let (now, later) = urls.split_at((want - out.len()).min(urls.len()));
        for url in now {
            let job = Job { id: key(url), url: url.clone(), kind, depth, fails: 0, same: 0, etag: None, modified: None, page: None, inside: false };
            db.prepare_cached("INSERT OR IGNORE INTO visits(id,site,kind,depth,due,url) VALUES(?,?,?,?,?,?)")?.execute(params![job.id, site, kind, depth, due, squeeze::pack_line(url)])?;
            out.push(job);
        }
        if later.is_empty() { db.prepare_cached("DELETE FROM links WHERE id=?")?.execute([id])?; } else {
            let later: Vec<&str> = later.iter().map(String::as_str).collect();
            db.prepare_cached("UPDATE links SET due=?,n=?,urls=? WHERE id=?")?.execute(params![due + now.len() as i64, later.len() as i64, pack(&later, 3)?, id])?;
        }
    }
    Ok(())
}

/// The next addresses of a site. Entry points come first, because they lead to
/// new pages, then addresses never fetched, then repeat visits.
pub fn due(db: &Connection, site: i64, want: usize, page_url: impl Fn(i64) -> Result<Option<String>>) -> Result<Vec<Job>> {
    let mut out = Vec::new();
    let old = now() - FRESH / 2;
    for kind in [HOME, FEED, MAP, PAGE] {
        for (from, to) in [(0, old), (old, now() + 1)] {
            if from == old { take(db, site, kind, want, &mut out)?; }
            let mut q = db.prepare_cached("SELECT id,depth,fails,same,etag,modified,page,url FROM visits WHERE site=? AND kind=? AND due>=? AND due<? ORDER BY due LIMIT ?")?;
            // Rows that were just taken from a group are in the older range, which is already read.
            let rows = q.query_map(params![site, kind, from, to, want.saturating_sub(out.len()) as i64], |r| Ok((
                Job { id: r.get(0)?, url: String::new(), kind, depth: r.get(1)?, fails: r.get(2)?, same: r.get(3)?, etag: r.get(4)?, modified: date_text(r.get_ref(5)?), page: r.get(6)?, inside: false },
                r.get::<_, Option<Vec<u8>>>(7)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for (mut job, url) in rows {
                job.inside = url.is_none();
                job.url = match (url, job.page) {
                    (Some(b), _) => squeeze::unpack_line(&b)?,
                    (None, Some(p)) => match page_url(p)? { Some(u) => u, None => { forget(db, job.id)?; continue } },
                    (None, None) => { forget(db, job.id)?; continue }
                };
                out.push(job);
            }
        }
        if out.len() >= want { break; }
    }
    Ok(out)
}

/// An address that can no longer be read may be found again.
fn forget(db: &Connection, id: i64) -> Result<()> {
    db.execute("DELETE FROM visits WHERE id=?", [id])?;
    db.execute("DELETE FROM seen WHERE id=?", [id])?;
    Ok(())
}

/// Record the result of a visit and when to come back.
pub fn done(db: &Connection, j: &Job, due: i64) -> Result<()> {
    let url = (!j.inside).then(|| squeeze::pack_line(&j.url));
    db.prepare_cached("UPDATE visits SET due=?,fails=?,same=?,page=?,etag=?,modified=?,url=? WHERE id=?")?
        .execute(params![due, j.fails, j.same, j.page, j.etag, j.modified.as_deref().map(Date), url, j.id])?;
    Ok(())
}

/// Known addresses per site, counting pages only.
pub fn queued(db: &Connection) -> Result<Vec<(i64, usize)>> {
    let mut q = db.prepare("SELECT site,sum(n) FROM (SELECT site,sum(n) n FROM links WHERE kind=3 GROUP BY site UNION ALL SELECT site,count(*) FROM visits WHERE kind=3 GROUP BY site) GROUP BY site")?;
    let v = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    Ok(v)
}
pub const COUNT: &str = "(SELECT coalesce(sum(n),0) FROM links)+(SELECT count(*) FROM visits)";

/// Web dates are kept as seconds whenever that gives back the same text.
struct Date<'a>(&'a str);
impl ToSql for Date<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match seconds(self.0).filter(|&s| date(s) == self.0) { Some(s) => ToSqlOutput::Owned(Value::Integer(s)), None => ToSqlOutput::Borrowed(ValueRef::Text(self.0.as_bytes())) })
    }
}
fn date_text(v: ValueRef) -> Option<String> { match v { ValueRef::Integer(s) => Some(date(s)), ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()), _ => None } }

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Days since 1970 for a calendar date. Years start in March, so leap days come last.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let (y, m) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * m + 2) / 5 + d - 1 - 719_468
}

/// "Wed, 21 Oct 2015 07:28:00 GMT"
fn seconds(s: &str) -> Option<i64> {
    let p: Vec<&str> = s.split([' ', ':']).collect();
    let [_, d, m, y, h, min, sec, _] = p[..] else { return None };
    let month = MONTHS.iter().position(|x| *x == m)? as i64 + 1;
    let n = |x: &str| x.parse::<i64>().ok().filter(|x| (0..=9999).contains(x));
    Some(days(n(y)?, month, n(d)?) * DAY + n(h)? * 3_600 + n(min)? * 60 + n(sec)?)
}

fn date(s: i64) -> String {
    let (day, t) = (s.div_euclid(DAY), s.rem_euclid(DAY));
    let z = day + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + (m <= 2) as i64;
    let week = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][day.rem_euclid(7) as usize];
    format!("{week}, {d:02} {} {y:04} {:02}:{:02}:{:02} GMT", MONTHS[m as usize - 1], t / 3_600, t / 60 % 60, t % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_come_back() {
        assert_eq!(seconds("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480));
        for s in (-3_000_000_000..9_000_000_000i64).step_by(86_399_977) { assert_eq!(seconds(&date(s)), Some(s)); }
        for s in ["Thu, 29 Feb 2024 23:59:59 GMT", "Tue, 01 Mar 2000 00:00:00 GMT", "soon", "Wed, 1 Jan 2020 1:2:3 GMT"] {
            let v = match Date(s).to_sql().unwrap() { ToSqlOutput::Owned(Value::Integer(n)) => date(n), _ => s.to_owned() };
            assert_eq!(v, s);
        }
    }

    #[test]
    fn every_address_is_visited_once_and_in_order() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        let link = |i: usize, kind, depth| Link { url: format!("https://a.org/news/{i}"), kind, depth, age: i as i64 };
        let first: Vec<Link> = (0..2_300).map(|i| link(i, PAGE, 1)).collect();
        assert_eq!(add(&db, 4, first.iter(), 9_999).unwrap(), 2_300);
        assert_eq!(add(&db, 4, first[..9].iter().chain(&[link(9_000, PAGE, 2), link(9_001, HOME, 0)]), 2).unwrap(), 2);
        let last: Vec<Link> = (2_300..4_000).map(|i| link(i, PAGE, 1)).collect();
        for l in last.chunks(170) { add(&db, 4, l.iter(), 9_999).unwrap(); }
        assert_eq!(queued(&db).unwrap(), [(4, 4_001)]);
        let mut got = Vec::new();
        loop {
            let jobs = due(&db, 4, 50, |_| Ok(Some("https://a.org/stored".into()))).unwrap();
            if jobs.is_empty() { break; }
            for mut j in jobs {
                got.push(j.url.clone());
                (j.fails, j.modified) = (1, Some("Wed, 21 Oct 2015 07:28:00 GMT".into()));
                if got.len() == 3 { (j.page, j.inside) = (Some(7), true); }
                done(&db, &j, now() + 999).unwrap();
            }
        }
        assert_eq!(got.len(), 4_002);
        for (i, u) in got[..3].iter().enumerate() { db.execute("UPDATE visits SET due=? WHERE id=?", [now() - 9 + i as i64, key(u)]).unwrap(); }
        assert_eq!(got[0], "https://a.org/news/9001");
        assert_eq!(got[1..].iter().filter(|u| *u == "https://a.org/news/9000").count(), 1);
        let order: Vec<usize> = got[1..].iter().filter_map(|u| u.rsplit('/').next()?.parse().ok()).filter(|n| *n < 4_000).collect();
        assert_eq!((order.len(), order.windows(2).find(|w| w[0] >= w[1])), (4_000, None));
        let again = due(&db, 4, 50, |_| Ok(Some("https://a.org/stored".into()))).unwrap();
        assert_eq!(again.iter().map(|j| (j.url.as_str(), j.fails, j.modified.as_deref())).collect::<Vec<_>>(), [
            ("https://a.org/news/9001", 1, Some("Wed, 21 Oct 2015 07:28:00 GMT")), ("https://a.org/news/0", 1, Some("Wed, 21 Oct 2015 07:28:00 GMT")), ("https://a.org/stored", 1, Some("Wed, 21 Oct 2015 07:28:00 GMT"))]);
        assert_eq!(queued(&db).unwrap(), [(4, 4_001)]);
    }
}
