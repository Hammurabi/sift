//! Short display records. A WET title can often be reconstructed exactly
//! from its excerpt. Otherwise try compressing small, adjacent records as
//! columns, but keep the ordinary per-document frames when they win.
//! Neither representation changes the text fed to the positional index.
use crate::{store, text_codec};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

const DERIVED: u8 = 0xe8;
const JOINT: u8 = 0xec;
const GROUP: u8 = 0xe9;
const WIDTH: usize = 8;
const MIN_GROUP: usize = 4;
const MAX_STORED_GROUP: usize = 3600;
const SPAN: i64 = 2 * WIDTH as i64;
const TITLE: usize = 1024;
const DISPLAY: usize = 1536;
const MAX_GROUP: usize = 1 + WIDTH * (12 + TITLE + DISPLAY);
const CHECK: usize = 8;

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS display_groups(
        id INTEGER PRIMARY KEY, data BLOB NOT NULL
    );")?;
    Ok(())
}

fn first_line(text: &str) -> String {
    let line = text.trim_start().lines().next().unwrap_or("");
    let n = line.char_indices().nth(200).map_or(line.len(), |(n, _)| n);
    store::clean(&line[..n], TITLE)
}

fn selector(text: &str, title: &str) -> Option<u16> {
    if title.len() < 24 || title.len() > TITLE { return None; }
    if text.starts_with(title) { return Some(title.len() as u16); }
    if title == first_line(text) { return Some(u16::MAX); }
    if title == store::clean(text, 120) { return Some(0); }
    None
}

// Avoid a circular reference: the normal codec may have encoded the body
// relative to the title. Here a derived title requires an independent body.
pub(crate) fn encode<'a>(text: &str, title: &'a str, url: &str) -> Result<(&'a str, Vec<u8>)> {
    let mut frame = store::pack(text)?;
    if let Some(code) = selector(text, title) {
        let legacy = text_codec::pack(text, title, url, frame.clone())?;
        if legacy.first()==Some(&crate::entropy::TAG) && legacy.len()<frame.len() {
            frame.clone_from(&legacy);
        }
        if 3 + CHECK + frame.len() < title.len() + legacy.len() {
            let mut output = Vec::with_capacity(3 + CHECK + frame.len());
            output.push(DERIVED);
            output.extend_from_slice(&code.to_le_bytes());
            output.extend_from_slice(&frame);
            let hash = blake3::hash(&output);
            output.extend_from_slice(&hash.as_bytes()[..CHECK]);
            return Ok(("", output));
        }
        return Ok((title, legacy));
    }
    let legacy = text_codec::pack(text, title, url, frame)?;
    if crate::tokens::enabled() && !title.is_empty() && title.len() <= TITLE &&
        title.len() + text.len() < DISPLAY {
        // Include the byte split inside the checksum. The title may contain
        // newlines, multilingual text or any separator a website chooses.
        let split = char::from_u32(title.len() as u32).unwrap();
        if let Some(mut joint) = crate::entropy::encode_trial(&format!("{split}{title}{text}")) {
            if 1 + joint.len() < title.len() + legacy.len() {
                joint.insert(0, JOINT);
                return Ok(("", joint));
            }
        }
    }
    Ok((title, legacy))
}

#[derive(Debug, PartialEq)]
struct Cell {
    id: i64,
    title: String,
    text: String,
}

// A fixed-size pointer shared by all members. The first ID is a group
// key, never the owner. Deleting that document cannot orphan its peers.
fn reference(key: i64) -> [u8; 9] {
    let mut tag = [GROUP; 9];
    tag[1..].copy_from_slice(&key.to_le_bytes());
    tag
}

fn key(tag: &[u8]) -> Result<i64> {
    ensure!(tag.len() == 9 && tag[0] == GROUP, "invalid display pointer");
    let id = i64::from_le_bytes(tag[1..].try_into()?);
    ensure!(id > 0, "invalid display group");
    Ok(id)
}

// All offsets are byte lengths. The input is bounded by the group cardinality,
// the maximum title size, and the maximum eligible display size.
fn compress(cells: &[Cell]) -> Result<Vec<u8>> {
    column_frame(cells, false)
}

fn column_frame(cells: &[Cell], trial: bool) -> Result<Vec<u8>> {
    ensure!((1..=WIDTH).contains(&cells.len()), "bad display group size");
    let mut raw = Vec::new();
    raw.push(cells.len() as u8);
    for cell in cells {
        ensure!(cell.title.len() <= TITLE && cell.text.len() <= DISPLAY, "large display cell");
        raw.extend_from_slice(&cell.id.to_le_bytes());
    }
    for cell in cells { raw.extend_from_slice(&(cell.title.len() as u16).to_le_bytes()); }
    for cell in cells { raw.extend_from_slice(&(cell.text.len() as u16).to_le_bytes()); }
    for cell in cells { raw.extend_from_slice(cell.title.as_bytes()); }
    for cell in cells { raw.extend_from_slice(cell.text.as_bytes()); }
    frame(&raw, trial)
}

// A single Zstd history spans all rows. Trying a stronger parser never
// requires a new decoder, a persistent dictionary or a larger read buffer.
fn frame(raw: &[u8], trial: bool) -> Result<Vec<u8>> {
    ensure!(raw.len() <= MAX_GROUP, "large display group");
    let mut frame = zstd::bulk::compress(raw, 3)?;
    if trial {
        let candidate = zstd::bulk::compress(raw, 9)?;
        if candidate.len() < frame.len() {
            frame = candidate;
        }
    }
    let hash = blake3::hash(&frame);
    frame.extend_from_slice(&hash.as_bytes()[..CHECK]);
    Ok(frame)
}

// Local dictionary of two non-overlapping affixes per column. Splits can
// bisect a Unicode scalar, so validate UTF-8 only after reconstruction.
const SITE: u8 = 0x80;

fn affixes<'a>(cells: &'a [Cell], field: fn(&Cell) -> &str) -> [&'a [u8]; 2] {
    let first=field(&cells[0]).as_bytes();
    let mut head=first.len();
    let mut tail=first.len();
    for cell in &cells[1..] {
        let value=field(cell).as_bytes();
        head=first.iter().zip(value).take(head).take_while(|(a,b)| a==b).count();
        tail=first.iter().rev().zip(value.iter().rev()).take(tail)
            .take_while(|(a,b)| a==b).count();
    }
    let shortest=cells.iter().map(|c|field(c).len()).min().unwrap();
    tail=tail.min(shortest-head);
    [&first[..head], &first[first.len()-tail..]]
}

// The group key is the first ID on initial admission. Rewrites on deletion
// always use the legacy compressor, which carries complete surviving IDs.
fn site_frame(cells: &[Cell], trial: bool) -> Result<Option<Vec<u8>>> {
    ensure!((2..=WIDTH).contains(&cells.len()),"bad site group size");
    let [th,tt]=affixes(cells,|c|&c.title);
    let [sh,st]=affixes(cells,|c|&c.text);
    if th.len()+tt.len()+sh.len()+st.len()<8 { return Ok(None); }
    let mut raw=vec![SITE | cells.len() as u8];
    raw.extend_from_slice(&cells[0].id.to_le_bytes());
    for part in [th,tt,sh,st] {
        raw.extend_from_slice(&u16::try_from(part.len())?.to_le_bytes());
        raw.extend_from_slice(part);
    }
    for c in cells {
        ensure!(c.title.len()<=TITLE && c.text.len()<=DISPLAY, "large display cell");
        let id=c.id.checked_sub(cells[0].id).context("invalid site offset")?;
        ensure!((0..SPAN).contains(&id),"invalid site span");
        raw.push(id as u8);
        for (value,head,tail) in [(c.title.as_bytes(),th,tt),(c.text.as_bytes(),sh,st)] {
            let middle=&value[head.len()..value.len()-tail.len()];
            raw.extend_from_slice(&(middle.len() as u16).to_le_bytes());
            raw.extend_from_slice(middle);
        }
    }
    ensure!(raw.len()<=MAX_GROUP,"large site group");
    Ok(Some(frame(&raw, trial)?))
}

fn expand_site(mut raw:&[u8],group:i64,n:usize)->Result<Vec<Cell>> {
    fn part<'a>(input:&mut &'a [u8])->Result<&'a [u8]> {
        let (header,body)=input.split_at_checked(2).context("missing site length")?;
        let (bytes,rest)=body.split_at_checked(u16::from_le_bytes(header.try_into()?) as usize)
            .context("short site field")?;
        *input=rest;
        Ok(bytes)
    }
    fn field(input:&mut &[u8],head:&[u8],tail:&[u8],cap:usize)->Result<String> {
        let middle=part(input)?;
        ensure!(head.len()+middle.len()+tail.len()<=cap,"large site field");
        Ok(String::from_utf8([head,middle,tail].concat())?)
    }
    ensure!(group>0 && (2..=WIDTH).contains(&n),"invalid site header");
    let (key,rest)=raw.split_at_checked(8).context("missing site key")?;
    ensure!(i64::from_le_bytes(key.try_into()?)==group,"incorrect site key");
    raw=rest;
    let (th,tt)=(part(&mut raw)?,part(&mut raw)?);
    let (sh,st)=(part(&mut raw)?,part(&mut raw)?);
    let mut cells=Vec::with_capacity(n);
    let mut previous=0;
    for i in 0..n {
        let (&offset,rest)=raw.split_first().context("missing site offset")?;
        raw=rest;
        let id=group.checked_add(i64::from(offset)).context("site id overflow")?;
        ensure!(id>previous && i64::from(offset)<SPAN && (i>0 || offset==0),"invalid site id");
        previous=id;
        let title=field(&mut raw,th,tt,TITLE)?;
        let text=field(&mut raw,sh,st,DISPLAY)?;
        cells.push(Cell{id,title,text});
    }
    ensure!(raw.is_empty(),"trailing site data");
    Ok(cells)
}

fn expand(data: &[u8], group: i64) -> Result<Vec<Cell>> {
    ensure!(data.len() > CHECK && data.len() <= MAX_GROUP + 256, "bad display frame size");
    let (frame, check) = data.split_at(data.len() - CHECK);
    ensure!(&blake3::hash(frame).as_bytes()[..CHECK] == check, "display group checksum");
    let raw = zstd::bulk::decompress(frame, MAX_GROUP)?;
    let tag = *raw.first().context("missing display group size")?;
    if tag&SITE!=0 { return expand_site(&raw[1..],group,(tag & !SITE) as usize); }
    let n=tag as usize;
    ensure!((1..=WIDTH).contains(&n) && raw.len() >= 1 + n * 12, "invalid display header");
    let mut titles = 1 + n * 12;
    let length = |column: usize, i: usize| {
        let p = 1 + n * (8 + 2 * column) + i * 2;
        u16::from_le_bytes([raw[p], raw[p+1]]) as usize
    };
    let mut texts = titles + (0..n).map(|i| length(0, i)).sum::<usize>();
    let mut cells = Vec::with_capacity(n);
    let mut previous = 0;
    for i in 0..n {
        let p = 1 + i * 8;
        let id = i64::from_le_bytes(raw[p..p+8].try_into()?);
        ensure!(id > previous && id >= group && id - group < SPAN, "invalid display id");
        previous = id;
        let tn = length(0, i);
        let sn = length(1, i);
        ensure!(tn <= TITLE && sn <= DISPLAY && texts + sn <= raw.len(), "invalid display lengths");
        // The text column starts after the sum of all title lengths.
        let title = std::str::from_utf8(&raw[titles..titles+tn])?.to_owned();
        let text = std::str::from_utf8(&raw[texts..texts+sn])?.to_owned();
        cells.push(Cell { id, title, text });
        titles += tn;
        texts += sn;
    }
    ensure!(texts == raw.len(), "trailing display data");
    Ok(cells)
}

fn fetch(db: &Connection, group: i64) -> Result<Vec<Cell>> {
    let mut stmt = db.prepare_cached("SELECT data FROM display_groups WHERE id=?")?;
    let mut rows = stmt.query([group])?;
    let row = rows.next()?.context("missing display group")?;
    expand(row.get_ref(0)?.as_blob()?, group)
}

/// Group only fresh records from this transaction. The usual writer samples
/// the first few pages. SIFT_GROUP_TRIAL=1 tries the actual frames instead.
const STAGED: [u8; 9] = [0xea; 9];

// Use the measured compressed payload including its checksum, plus every
// pointer and a conservative allowance for the SQLite group row. This is
// a local admission test, not a prediction of final B-tree page occupancy.
fn worthwhile(trial: bool, rows: usize, packed: usize, independent: usize) -> bool {
    let charged = packed + 128 + rows * STAGED.len();
    let percent = if trial { 95 } else { 75 };
    packed <= MAX_STORED_GROUP && 100 * charged <= percent * independent
}

#[derive(Default)]
pub(crate) struct Batch {
    pub(crate) books:crate::book::Batch,
    enabled: bool,
    trial: bool,
    cells: Vec<Cell>,
    frames: Vec<(bool,Vec<u8>)>,
    sites: bool,
    host: Option<String>,
    host_changes: [bool; WIDTH],
}

impl Batch {
    pub(crate) fn for_docs(docs: &[store::Document]) -> Self {
        let trial = docs.len() >= MIN_GROUP
            && std::env::var("SIFT_GROUP_TRIAL").is_ok_and(|v| v == "1");
        Self::plan(docs, trial)
    }

    fn plan(docs: &[store::Document], trial: bool) -> Self {
        if trial && docs.len() >= MIN_GROUP {
            // Same-host prefix/suffix dictionaries also work without the
            // token codec. Derived titles must be restored on fallback.
            return Self { enabled: true, trial: true, sites: true, ..Self::default() };
        }
        let mut batch = Self::default();
        if docs.len() >= WIDTH {
            batch.sites=crate::tokens::enabled();
            let mut seen = std::collections::HashSet::with_capacity(32);
            batch.enabled = docs.iter().take(32).filter_map(|d| d.text.as_bytes().get(64..112))
                .any(|sample| !seen.insert(sample));
            if batch.sites && !batch.enabled {
                // A site suffix can recur even when each body is unique.
                seen.clear();
                batch.enabled=docs.iter().take(32).filter_map(|d| {
                    let title=d.title.as_bytes();
                    title.get(title.len().checked_sub(12)?..)
                }).any(|sample| !seen.insert(sample));
            }
        }
        batch
    }

    fn eligible(&self, title: &str, text: &str) -> bool {
        self.enabled && (1..=TITLE).contains(&title.len()) && (128..=DISPLAY).contains(&text.len())
    }

    // Insert the final pointer-sized value now. Writing the entire excerpt
    // and shrinking it later would strand space in SQLite's earlier pages.
    pub(crate) fn stage<'a>(&self, title: &str, stored: &'a str, text: &str, packed: &'a [u8])
        -> (&'a str, &'a [u8]) {
        if self.eligible(if self.sites { title } else { stored }, text) { ("", &STAGED) }
        else { (stored, packed) }
    }

    pub(crate) fn add(&mut self, db: &Connection, id: i64, titles: (&str,&str),
                      text: &str, frame: Vec<u8>, host:&str) -> Result<()> {
        let (title,stored)=titles;
        if !self.eligible(if self.sites { title } else { stored }, text) { return Ok(()); }
        if self.cells.first().is_some_and(|c| id - c.id >= SPAN) {
            self.finish(db)?;
        }
        if self.sites {
            let i = self.cells.len();
            self.host_changes[i] = i != 0 && self.host.as_deref() != Some(host);
            if i == 0 || self.host_changes[i] { self.host = Some(host.to_owned()); }
        }
        self.cells.push(Cell { id, title: title.into(), text: text.into() });
        self.frames.push((!stored.is_empty(),frame));
        if self.cells.len() == WIDTH { self.finish(db)?; }
        Ok(())
    }

    pub(crate) fn finish(&mut self, db: &Connection) -> Result<()> {
        self.books.finish(db)?;
        if self.cells.is_empty() { return Ok(()); }
        let cells = std::mem::take(&mut self.cells);
        let frames = std::mem::take(&mut self.frames);
        self.write_group(db, &cells, &frames, &self.host_changes[..cells.len()])
    }

    fn write_group(&self, db: &Connection, cells: &[Cell], frames: &[(bool, Vec<u8>)],
                   changes: &[bool]) -> Result<()> {
        let first = cells[0].id;
        let last = cells.last().unwrap().id;
        let bytes: usize = cells.iter().zip(frames)
            .map(|(c,(plain,f))| if *plain { c.title.len()+f.len() } else { f.len() }).sum();
        if cells.len() >= MIN_GROUP {
            let mut data = column_frame(cells, self.trial)?;
            // A change at the very first row belongs to the previous group.
            if self.sites && !changes[1..].contains(&true) {
                if let Some(site)=site_frame(cells, self.trial)?.filter(|v| v.len()<data.len()) {
                    data=site;
                }
            }
            if worthwhile(self.trial, cells.len(), data.len(), bytes) {
                // A later document in this batch may already have replaced
                // or evicted one of these rows. Never retain withdrawn data.
                let live: i64 = db.prepare_cached(
                    "SELECT count(*) FROM docs WHERE id BETWEEN ? AND ? AND body=?"
                )?.query_row(params![first, last, &STAGED[..]], |r| r.get(0))?;
                if live == cells.len() as i64 {
                    db.prepare_cached("INSERT INTO display_groups(id,data) VALUES(?,?)")?
                        .execute(params![first, data])?;
                    let changed = db.prepare_cached(
                        "UPDATE docs SET body=? WHERE id BETWEEN ? AND ? AND body=?"
                    )?.execute(params![&reference(first)[..], first, last, &STAGED[..]])?;
                    ensure!(changed == cells.len(), "display group publication failed");
                    return Ok(());
                }
            } else if self.trial && cells.len() == 2 * MIN_GROUP {
                // Eight long passages can exceed the no-overflow cap even
                // when either half would pay for its own row and pointers.
                for start in [0, MIN_GROUP] {
                    let r = start..start + MIN_GROUP;
                    self.write_group(db, &cells[r.clone()], &frames[r.clone()], &changes[r])?;
                }
                return Ok(());
            }
        }
        // Unprofitable groups and partial replacements stay independent.
        let mut stmt = db.prepare_cached("UPDATE docs SET title=?,body=? WHERE id=? AND body=?")?;
        for (c, (plain,data)) in cells.iter().zip(frames) {
            let stored = if *plain { c.title.as_str() } else { "" };
            stmt.execute(params![stored, data, c.id, &STAGED[..]])?;
        }
        Ok(())
    }
}

/// A reader and its one-entry cache belong to one read snapshot only.
#[derive(Default)]
pub(crate) struct Reader {
    books: crate::book::Reader,
    active: i64,
    cells: Vec<Cell>,
    references: usize,
}

// Each search thread has a small two-way cache for immutable token frames.
// Never key by row ID, URL or checksum alone. A hit requires exact equality
// of the complete frame and stored title, including across databases and edits.
// Integrity checks, group pointers and URL-relative formats bypass this path.
struct Cached {
    frame: Box<[u8]>,
    key: Box<str>,
    title: Box<str>,
    text: Box<str>,
}
type Pair = [Option<Cached>; 2];
thread_local! {
    static HOT: std::cell::RefCell<Vec<Pair>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl Reader {
    pub(crate) fn search(&mut self, db:&Connection, id:i64, packed:&[u8], title:&str, url:&str)
        -> Result<(String,String)> {
        const SLOT:usize=4096;
        let start = match packed.first() {
            Some(&crate::book::TAG) => {
                ensure!(title.is_empty(),"unexpected document book title");
                return crate::book::display(db,id,packed);
            }
            Some(&JOINT) => 5,
            Some(&DERIVED) if packed.get(3)==Some(&crate::entropy::TAG) => 7,
            Some(&crate::entropy::TAG) => 4,
            _ => return self.decode(db,id,packed,title,url),
        };
        let n=crate::memory::display_cache()/(2*SLOT);
        if n==0 || packed.len()<start+4 { return self.decode(db,id,packed,title,url); }
        let hash=u32::from_le_bytes(packed[start..start+4].try_into()?) as usize;
        HOT.with(|hot| {
            let mut cache=hot.borrow_mut();
            if cache.len()!=n { cache.resize_with(n,Default::default); }
            let pair=&mut cache[hash%n];
            for i in 0..2 {
                if let Some(entry)=&pair[i] {
                    if &*entry.frame==packed && &*entry.key==title {
                        let hit=(entry.title.to_string(),entry.text.to_string());
                        if i!=0 {pair.swap(0,1);}
                        return Ok(hit);
                    }
                }
            }
            let result=self.decode(db,id,packed,title,url)?;
            if packed.len()+title.len()+result.0.len()+result.1.len()+128<=SLOT {
                pair.swap(0,1);
                pair[0]=Some(Cached {frame:packed.into(),key:title.into(),
                    title:result.0.as_str().into(),text:result.1.as_str().into()});
            }
            Ok(result)
        })
    }

    pub(crate) fn decode(&mut self, db: &Connection, id: i64, packed: &[u8],
                         title: &str, url: &str) -> Result<(String, String)> {
        match packed.first() {
            Some(&crate::leaf19::TAG) => {
                ensure!(packed.len()==1 && title.is_empty(),"invalid compact display");
                let (title,body,_)=crate::leaf19::load(db,id)?;
                Ok((title,body))
            }
            Some(&crate::book::TAG) => {
                ensure!(title.is_empty(),"unexpected document book title");
                self.books.get(db,id,packed)
            }
            Some(&JOINT) => {
                ensure!(title.is_empty(), "unexpected joint title");
                let both = crate::entropy::decode(&packed[1..])?;
                let split = both.chars().next().context("missing field boundary")?;
                let n = split as usize;
                let data = &both[split.len_utf8()..];
                ensure!((1..=TITLE).contains(&n) && data.is_char_boundary(n), "invalid joint title");
                Ok((data[..n].to_owned(), data[n..].to_owned()))
            }
            Some(&DERIVED) => {
                ensure!(title.is_empty() && packed.len() > CHECK + 3, "bad derived title");
                let (data, hash) = packed.split_at(packed.len() - CHECK);
                ensure!(&blake3::hash(data).as_bytes()[..CHECK] == hash,
                        "derived display checksum");
                let text = if data[3]==crate::entropy::TAG { crate::entropy::decode(&data[3..])? }
                           else { store::unpack(&data[3..])? };
                let title = match u16::from_le_bytes([data[1],data[2]]) {
                    u16::MAX => first_line(&text),
                    0 => store::clean(&text, 120),
                    n => text.get(..n as usize).context("invalid display prefix")?.to_owned(),
                };
                ensure!((24..=TITLE).contains(&title.len()), "invalid derived title");
                Ok((title, text))
            }
            Some(&GROUP) => {
                ensure!(title.is_empty(), "unexpected display title");
                let group = key(packed)?;
                if self.active != group {
                    self.cells = fetch(db, group)?;
                    self.active = group;
                }
                let cell = self.cells.iter().find(|c| c.id == id).context("missing display cell")?;
                self.references += 1;
                Ok((cell.title.clone(), cell.text.clone()))
            }
            _ => Ok((title.into(), text_codec::unpack(packed, title, url)?)),
        }
    }

    // Called after validating every live pointer above. Equality also rules
    // out unreferenced groups and stale members left behind after deletion.
    pub(crate) fn verify(&self, db: &Connection) -> Result<()> {
        self.books.verify(db)?;
        let mut stmt = db.prepare("SELECT id,data FROM display_groups")?;
        let mut rows = stmt.query([])?;
        let mut total = 0;
        while let Some(row) = rows.next()? {
            total += expand(row.get_ref(1)?.as_blob()?, row.get(0)?)?.len();
        }
        ensure!(total == self.references, "orphaned display cells");
        Ok(())
    }
}

// Recompress only the affected small group and leave every other pointer
// intact. This runs before the main DELETE, in the same writer transaction.
pub(crate) fn forget(db: &Connection, url: &str) -> Result<()> {
    crate::leaf19::forget(db,url)?;
    crate::book::forget(db,url)?;
    let member: Option<(i64, Vec<u8>)> = db.prepare_cached(
        concat!("SELECT id,body FROM docs WHERE ", store::urls::predicate!("?1"),
                " AND substr(body,1,1)=x'e9'")
    )?.query_row([url], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    if let Some((id, tag)) = member {
        let group = key(&tag)?;
        let mut cells = fetch(db, group)?;
        let index = cells.iter().position(|c| c.id == id).context("missing display cell")?;
        cells.remove(index);
        if cells.is_empty() {
            db.prepare_cached("DELETE FROM display_groups WHERE id=?")?.execute([group])?;
        } else {
            db.prepare_cached("UPDATE display_groups SET data=? WHERE id=?")?
                .execute(params![compress(&cells)?, group])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{query::{search, Search}, store::{Document, Outcome, Store}};

    #[test]
    fn check_title_derivation_and_legacy_frames() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let mut reader = Reader::default();
        let title = "A guide to the 2026 oceanographic survey of the northern Pacific".repeat(3);
        for text in [
            format!("{title}\nThe observation results"),
            format!(" \t{}\t\t  {}\r\nThe observation results", title, title),
            "مسح المحيطات ونتائج الرحلة والموارد ".repeat(17),
        ] {
            for title in [first_line(&text), store::clean(&text, 120)] {
                let (stored, mut data) = encode(&text, &title, "https://example.org")?;
                assert!(stored.is_empty());
                assert_eq!(data[0], DERIVED);
                let decoded = reader.decode(&db, 1, &data, stored, "https://example.org")?;
                assert_eq!(decoded, (title.clone(), text.clone()));
                data[1] ^= 1;
                assert!(reader.decode(&db, 1, &data, stored, "").is_err());
                let old = text_codec::pack(&text, &title, "", store::pack(&text)?)?;
                assert_eq!(reader.decode(&db, 1, &old, &title, "")?, (title, text.clone()));
            }
        }
        Ok(())
    }

    fn story(i: usize) -> Document {
        Document {
            url: format!("https://example.org/stations/{i}"),
            title: format!("Annual station report {i} for the coastal water survey"),
            text: format!("station{i} {}", "The coastal water survey examined the effect of water temperature on the shoreline habitat over twelve months. Average readings were checked against field notes from earlier visits by the same team. ".repeat(4)),
            timestamp: 1_780_000_000,
            tier: "passage".into(),
            ..Document::default()
        }
    }

    fn title(db: &Connection, i: usize) -> Result<String> {
        let page = search(db, &Search {
            q: format!("station{i}"), lexical: true, ..Search::default()
        })?;
        Ok(page["results"][0]["title"].as_str().context("missing title")?.to_owned())
    }

    #[test]
    fn trial_charges_pointers_table_and_minimum_savings() {
        // For eight documents the charge adds 128 + 8*9 = 200 bytes.
        assert!(worthwhile(true, 8, 750, 1000));
        assert!(!worthwhile(true, 8, 751, 1000));
        assert!(!worthwhile(false, 8, 750, 1000));
        assert!(worthwhile(false, 8, 550, 1000));
        assert!(!worthwhile(false, 8, 551, 1000));
        assert!(!worthwhile(true, 8, 3601, 12000));
        assert!(worthwhile(true, 4, 786, 1000));
        assert!(!worthwhile(true, 4, 787, 1000));
    }

    fn trial_table() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        init(&db)?;
        db.execute_batch("CREATE TABLE docs(
            id INTEGER PRIMARY KEY, url TEXT, title TEXT NOT NULL, body BLOB NOT NULL
        )")?;
        Ok(db)
    }

    fn stage_trial(db: &Connection, docs: &[Document]) -> Result<Batch> {
        let mut batch = Batch::plan(docs, true);
        for (i, d) in docs.iter().enumerate() {
            let (stored, data) = encode(&d.text, &d.title, &d.url)?;
            let (title, body) = batch.stage(&d.title, stored, &d.text, &data);
            assert_eq!(body, &STAGED[..]);
            db.execute("INSERT INTO docs(url,title,body) VALUES(?,?,?)",
                       params![d.url, title, body])?;
            let host = if i < 4 { "first.example" } else { "second.example" };
            batch.add(db, db.last_insert_rowid(), (&d.title, stored), &d.text, data, host)?;
        }
        Ok(batch)
    }

    #[test]
    fn trial_without_sample_splits_long_groups_and_survives_deletion() -> Result<()> {
        let db = trial_table()?;
        // Four independent high-entropy paragraphs, each with a near-copy.
        // Every 48-byte gate sample differs. The eight-row frame exceeds the
        // cap but both four-row frames fit, with a different host per half.
        let docs: Vec<_> = (0..WIDTH).map(|i| {
            let mut d = story(i);
            let mut bytes = vec![0u8; DISPLAY];
            let mut h = blake3::Hasher::new();
            h.update(&[(i / 2) as u8]);
            h.finalize_xof().fill(&mut bytes);
            for b in &mut bytes { *b = b'!' + *b % 90; }
            bytes[72] = b'A' + i as u8;
            d.text = String::from_utf8(bytes).unwrap();
            d.title = format!("record{i}");
            d
        }).collect();
        assert!(!Batch::plan(&docs, false).enabled);
        assert!(!Batch::plan(&docs[..3], true).enabled);
        stage_trial(&db, &docs)?.finish(&db)?;
        let mut reader = Reader::default();
        for (i, d) in docs.iter().enumerate() {
            let id = (i + 1) as i64;
            let tag: Vec<u8> = db.query_row("SELECT body FROM docs WHERE id=?", [id], |r| r.get(0))?;
            assert_eq!(key(&tag)?, if i < 4 { 1 } else { 5 });
            let (title, text) = reader.decode(&db, id, &tag, "", &d.url)?;
            assert_eq!(title, d.title);
            assert_eq!(text, d.text);
        }
        reader.verify(&db)?;
        forget(&db, &docs[0].url)?;
        db.execute("DELETE FROM docs WHERE id=1", [])?;
        let peers = fetch(&db, 1)?;
        assert_eq!(peers.len(), 3);
        assert_eq!(peers[0].text, docs[1].text);
        assert_eq!(fetch(&db, 5)?.len(), 4);
        Ok(())
    }

    #[test]
    fn trial_preserves_fallback_frames_after_inflight_update() -> Result<()> {
        let db = trial_table()?;
        let mut docs: Vec<_> = (0..MIN_GROUP).map(story).collect();
        docs[0].title = store::clean(&docs[0].text, 120);
        let mut batch = stage_trial(&db, &docs)?;
        let replacement = store::pack("replacement")?;
        db.execute("UPDATE docs SET title='new',body=? WHERE id=2", [&replacement])?;
        batch.finish(&db)?;
        assert!(!db.prepare("SELECT 1 FROM display_groups")?.exists([])?);
        for (i, d) in docs.iter().enumerate() {
            let id = (i + 1) as i64;
            let (title, data): (String, Vec<u8>) = db.query_row(
                "SELECT title,body FROM docs WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if id == 2 {
                assert_eq!(title, "new");
                assert_eq!(data, replacement);
            } else {
                let (stored, expected) = encode(&d.text, &d.title, &d.url)?;
                assert_eq!(title, stored);
                assert_eq!(data, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn group_survives_first_deletion_updates_repacking_and_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(tmp.path(), None)?;
        assert_eq!(store.put_batch((0..WIDTH).map(story).collect())?,
            vec![Outcome::Indexed; WIDTH]);
        let first = store.db.query_row("SELECT id FROM display_groups", [], |r| r.get::<_, i64>(0))?;
        assert_eq!(fetch(&store.db, first)?.len(), WIDTH);
        for i in 0..WIDTH { assert_eq!(title(&store.db, i)?, story(i).title); }
        store.pack()?;
        assert!(store.remove(&story(0).url)?);
        let mut change = story(1);
        change.text = "station1 Updated water survey".into();
        change.title = "Updated report".into();
        change.timestamp += 1;
        assert_eq!(store.put(change)?, Outcome::Updated);
        assert_eq!(title(&store.db, 1)?, "Updated report");
        let members = fetch(&store.db, first)?;
        assert_eq!(members.len(), WIDTH - 2);
        assert!(members.iter().all(|c| c.id >= first + 2));
        store.pack()?;
        store.check()?;
        drop(store);
        let mut store = Store::open(tmp.path(), None)?;
        for i in 2..WIDTH {
            assert_eq!(title(&store.db, i)?, story(i).title);
            assert!(store.block(&story(i).url)?);
        }
        assert!(!store.db.prepare("SELECT 1 FROM display_groups")?.exists([])?);
        store.check()
    }

    #[test]
    fn mixed_tiers_and_inflight_replacements_never_expose_staging() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(tmp.path(), None)?;
        let mut docs: Vec<_> = (0..12).map(story).collect();
        docs[2].tier = "full".into();
        docs[2].text.push_str(&"A long full document ".repeat(110));
        docs[3].title = "First headline".into();
        let mut replacement = story(3);
        replacement.text.push_str(" A correction.");
        replacement.timestamp += 1;
        docs.insert(5, replacement);
        let outcomes = store.put_batch(docs)?;
        assert_eq!(outcomes[5], Outcome::Updated);
        assert_eq!(title(&store.db, 3)?, story(3).title);
        assert_eq!(title(&store.db, 2)?, story(2).title);
        assert!(!store.db.prepare("SELECT 1 FROM docs WHERE body=?")?
            .exists([&STAGED[..]])?);
        store.check()?;
        // A failed sidecar write must roll back both the document rows and
        // the transient placeholders, even on a subsequent writer connection.
        store.db.execute_batch(
            "CREATE TRIGGER reject_group BEFORE INSERT ON display_groups BEGIN
             SELECT RAISE(ABORT,'no group'); END;"
        )?;
        assert!(store.put_batch((20..28).map(story).collect()).is_err());
        drop(store);
        let reopened = Store::open(tmp.path(), None)?;
        assert_eq!(reopened.stats()?["documents"], 12);
        reopened.check()
    }

    #[test]
    fn joint_fields_preserve_splits_and_reject_corruption() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let title = "مدن العراق | Cities";
        let text = "A report from the university about the waterways of southern Iraq.";
        let pair = format!("{}{title}{text}", char::from_u32(title.len() as u32).unwrap());
        let mut frame = crate::entropy::encode_trial(&pair).unwrap();
        frame.insert(0, JOINT);
        let mut reader = Reader::default();
        assert_eq!(reader.decode(&db, 1, &frame, "", "")?, (title.to_owned(), text.to_owned()));
        assert!(reader.decode(&db, 1, &frame, "duplicate", "").is_err());
        for _ in 0..2 {
            assert_eq!(reader.search(&db, 1, &frame, "", "")?, (title.to_owned(), text.to_owned()));
        }
        assert!(reader.search(&db,1,&frame,"changed","").is_err());
        let end=frame.len()-1;
        frame[end] ^= 1;
        assert!(reader.search(&db,1,&frame,"","").is_err());
        frame[end] ^= 1;
        frame[6] ^= 1;
        assert!(reader.decode(&db, 1, &frame, "", "").is_err());
        Ok(())
    }

    #[test]
    fn site_dictionary_roundtrips_unicode_and_bounds_every_field() -> Result<()> {
        // The Arabic letters share a UTF-8 leading byte. The common prefix
        // deliberately finishes between the bytes of the character.
        let cells: Vec<_>=(0..WIDTH).map(|i| Cell {
            id: 40+i as i64*2,
            title: format!("Station {}{i} | Research desk", if i%2==0 {"ع"} else {"غ"}),
            text: format!("{} {i} {}", "Latest survey ".repeat(12), "آخر الأخبار".repeat(8)),
        }).collect();
        let site=site_frame(&cells, false)?.unwrap();
        assert_eq!(expand(&site,40)?,cells);
        let mut trial = site_frame(&cells, true)?.unwrap();
        assert!(trial.len() <= site.len());
        assert_eq!(expand(&trial, 40)?, cells);
        assert!(expand(&trial, 41).is_err());
        trial[0] ^= 1;
        assert!(expand(&trial, 40).is_err());
        assert!(frame(&vec![0; MAX_GROUP + 1], true).is_err());
        assert!(expand(&site,41).is_err());
        let raw=zstd::bulk::decompress(&site[..site.len()-CHECK],MAX_GROUP)?;
        for cut in 1..raw.len() {
            assert!(expand_site(&raw[1..cut],40,WIDTH).is_err());
        }
        assert_eq!(expand(&compress(&cells[1..])?,40)?,cells[1..]);
        Ok(())
    }

    #[test]
    fn changed_and_truncated_group_payloads_fail_closed() -> Result<()> {
        let data = compress(&[Cell { id: 1, title: "t".into(), text: "body".into() }])?;
        for cut in 0..data.len() {
            assert!(expand(&data[..cut], 1).is_err());
        }
        assert!(expand(&data, 2).is_err());
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(tmp.path(), None)?;
        store.put_batch((0..WIDTH).map(story).collect())?;
        assert_eq!(store.db.execute("UPDATE display_groups SET data=zeroblob(length(data))", [])?, 1);
        assert!(store.check().is_err());
        assert!(title(&store.db, 2).is_err());
        assert!(store.remove(&story(0).url).is_err());
        Ok(())
    }
}
