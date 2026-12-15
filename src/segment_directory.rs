//! Exact term-to-segment directory over the immutable runs in a snapshot.
//! Membership precedes retirement masks. The live overlay adds its own DFs.
//! A cold search records the dictionary hits it was already going to read.
//! No scores, document IDs, filter choices or result pages enter this cache.
//! Publication and compaction give the whole directory a new layout token.
use super::Routes;
use crate::matcher::Atom;
use anyhow::{ensure, Result};
use rusqlite::{Connection, OptionalExtension};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

const WORDS: usize = 16;
const MAX_TERM: usize = 256;
const MIN_BYTES: usize = 8192;
const MAX_SEGMENTS: usize = 4_194_304;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Epoch {
    store: [u8; 16],
    layout: i64,
    budget: usize,
}

#[derive(Clone, Copy)]
struct Segment {
    id: i64,
    slots: u32,
    tokens: u32,
}

fn segment(row: &rusqlite::Row<'_>) -> Result<Segment> {
    let seg = Segment { id: row.get(0)?, slots: row.get(1)?, tokens: row.get(2)? };
    ensure!((1..=65_536).contains(&seg.slots) &&
            (seg.slots..=4_194_304).contains(&seg.tokens), "invalid segment statistics");
    Ok(seg)
}

struct Directory {
    segments: Box<[Segment]>,
    totals: (u64, u64),
}

// A single dense membership bit per segment also bounds a cold build.
// At publication convert short lists to strictly increasing ordinals.
enum List {
    Sparse(Box<[u32]>),
    Dense(Box<[u64]>),
}

impl List {
    fn from_bits(bits: Vec<u64>) -> Self {
        let n: usize = bits.iter().map(|m| m.count_ones() as usize).sum();
        if n < bits.len() * 2 {
            let mut ids = Vec::with_capacity(n);
            for (i, mut mask) in bits.into_iter().enumerate() {
                while mask != 0 {
                    ids.push((i as u32) * 64 + mask.trailing_zeros());
                    mask &= mask - 1;
                }
            }
            Self::Sparse(ids.into_boxed_slice())
        } else {
            Self::Dense(bits.into_boxed_slice())
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Sparse(ids) => ids.len() * 4,
            Self::Dense(bits) => bits.len() * 8,
        }
    }

    fn contains(&self, ordinal: usize) -> bool {
        match self {
            Self::Sparse(ids) => ids.binary_search(&(ordinal as u32)).is_ok(),
            Self::Dense(bits) => bits[ordinal / 64] & (1u64 << (ordinal % 64)) != 0,
        }
    }

    // Seek once for a sparse term. Dense masks advance by machine words.
    fn next_from(&self, start: usize) -> Option<usize> {
        match self {
            Self::Sparse(ids) => ids.get(ids.partition_point(|&v| (v as usize) < start))
                .map(|&v| v as usize),
            Self::Dense(bits) => {
                let mut i = start / 64;
                let mut word = bits.get(i)? & (u64::MAX << (start % 64));
                while word == 0 {
                    i += 1;
                    word = *bits.get(i)?;
                }
                Some(64 * i + word.trailing_zeros() as usize)
            }
        }
    }
}

struct Cache {
    epoch: Epoch,
    dir: Option<Rc<Directory>>,
    lists: HashMap<Rc<str>, Rc<List>>,
    fifo: VecDeque<Rc<str>>,
    charged: usize,
}

thread_local! {
    static CACHE: RefCell<Option<Cache>> = const { RefCell::new(None) };
}

impl Cache {
    fn build(db: &Connection, epoch: Epoch) -> Result<Self> {
        let mut cache = Self {
            epoch, dir: None, lists: HashMap::new(), fifo: VecDeque::new(), charged: 0,
        };
        // At most half the budget for the segment array. Reserve one
        // quarter for constructing up to 16 masks and temporary storage.
        let limit = (epoch.budget / (2 * std::mem::size_of::<Segment>())).min(MAX_SEGMENTS);
        let mut count = db.prepare_cached("SELECT count(*) FROM packed_segments")?;
        let n = count.query_row([], |r| r.get::<_, i64>(0))? as usize;
        if n == 0 || n > limit {
            // Remember an over-budget layout to avoid retrying on each query.
            return Ok(cache);
        }
        let mut records = Vec::with_capacity(n);
        let mut totals = (0, 0);
        let mut stmt = db.prepare_cached("SELECT seg,slots,tokens FROM packed_segments ORDER BY hi")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let entry = segment(row)?;
            totals.0 += u64::from(entry.slots);
            totals.1 += u64::from(entry.tokens);
            records.push(entry);
        }
        ensure!(records.len() == n, "segment count changed inside snapshot");
        cache.dir = Some(Rc::new(Directory { segments: records.into_boxed_slice(), totals }));
        Ok(cache)
    }

    fn insert(&mut self, word: &str, list: List) {
        if self.lists.contains_key(word) { return; }
        // Conservative allowance for hash-table slack, FIFO, keys and Rc headers.
        let charge = list.bytes() + word.len() + 256;
        let limit = self.epoch.budget / 4;
        if charge > limit { return; }
        while self.charged + charge > limit {
            let Some(old) = self.fifo.pop_front() else { return };
            let Some(value) = self.lists.remove(&old) else { continue };
            self.charged -= value.bytes() + old.len() + 256;
        }
        let key = Rc::<str>::from(word);
        self.lists.insert(key.clone(), Rc::new(list));
        self.fifo.push_back(key);
        self.charged += charge;
    }
}

pub(super) struct Snapshot {
    epoch: Epoch,
    dir: Rc<Directory>,
    lists: Vec<Option<Rc<List>>>,
}

impl Snapshot {
    pub(super) fn knows(&self, i: usize) -> bool {
        self.lists[i].is_some()
    }

    pub(super) fn open(db: &Connection, atoms: &[Atom], budget: usize) -> Result<Option<Self>> {
        if budget < MIN_BYTES || db.is_autocommit() || !(1..=WORDS).contains(&atoms.len())
            || atoms.iter().any(|a| a.prefix || a.terms.len() != 1 || a.terms[0].len() > MAX_TERM)
        {
            return Ok(None);
        }
        let epoch = if let Some(token) = crate::segments::current(db) {
            Epoch { store: token.store, layout: token.layout, budget }
        } else {
            if !db.prepare_cached(
                "SELECT 1 FROM sqlite_schema WHERE name='sift_epoch' AND type='table'"
            )?.exists([])? { return Ok(None); }
            let Some((store, layout)) = db.prepare_cached(
                "SELECT store,layout FROM sift_epoch WHERE id=1 AND length(store)=16"
            )?.query_row([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))).optional()?
            else { return Ok(None) };
            let Ok(store) = store.try_into() else { return Ok(None) };
            Epoch { store, layout, budget }
        };
        CACHE.with(|cell| {
            let mut current = cell.borrow_mut();
            if current.as_ref().is_none_or(|c| c.epoch != epoch) {
                *current = None;
                *current = Some(Cache::build(db, epoch)?);
            }
            let cache = current.as_ref().unwrap();
            let Some(dir) = cache.dir.clone() else { return Ok(None) };
            let lists = atoms.iter().map(|a| cache.lists.get(a.terms[0].as_str()).cloned()).collect();
            Ok(Some(Self { epoch, dir, lists }))
        })
    }
}

/// A positive bit records a dictionary hit before field or document
/// filtering. A failed scan never publishes a partially populated mask.
pub(crate) struct Probe {
    allowed: u64,
    hits: u64,
}

impl Probe {
    pub(crate) fn may_contain(&self, i: usize) -> bool {
        self.allowed & (1u64 << i) != 0
    }

    pub(crate) fn hit(&mut self, i: usize) {
        self.hits |= 1u64 << i;
    }
}

impl Routes<'_> {
    pub(crate) fn totals(&self, db: &Connection) -> Result<(u64, u64)> {
        if let Some(hot) = &self.hot { return Ok(hot.dir.totals); }
        let (slots, tokens): (i64, i64) = db.prepare_cached(
            "SELECT coalesce(sum(slots),0),coalesce(sum(tokens),0) FROM packed_segments"
        )?.query_row([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        ensure!(slots >= 0 && tokens >= slots, "invalid directory totals");
        Ok((slots as u64, tokens as u64))
    }

    fn allowed(&self, seg: i64, atoms: &[Atom]) -> u64 {
        if self.absent.is_empty() { return (1u64 << atoms.len()) - 1; }
        let mut allowed = 0;
        for (i, atom) in atoms.iter().enumerate() {
            if self.may_contain(seg, &atom.terms[0]) { allowed |= 1u64 << i; }
        }
        allowed
    }

    // Always use the union, even for conjunctions. Global document
    // frequencies need every segment containing any exact query term.
    pub(crate) fn scan(&self, db: &Connection, atoms: &[Atom],
                       mut visit: impl FnMut(i64, usize, u64, &mut Probe) -> Result<()>)
                       -> Result<(u64, u64)> {
        ensure!((1..=WORDS).contains(&atoms.len()), "unsupported directory query");
        let mut run = |entry: Segment, allowed: u64| -> Result<u64> {
            let mut probe = Probe { allowed, hits: 0 };
            if allowed != 0 {
                visit(entry.id, entry.slots as usize, u64::from(entry.tokens), &mut probe)?;
            }
            Ok(probe.hits)
        };
        let Some(hot) = &self.hot else {
            let mut totals = (0, 0);
            let mut stmt = db.prepare_cached(
                "SELECT seg,slots,tokens FROM packed_segments ORDER BY hi"
            )?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let entry = segment(row)?;
                totals.0 += u64::from(entry.slots);
                totals.1 += u64::from(entry.tokens);
                run(entry, self.allowed(entry.id, atoms))?;
            }
            return Ok(totals);
        };
        let dir = &hot.dir;
        if hot.lists.iter().all(Option::is_some) {
            // Merge at most 16 sorted cursors. No directory traversal
            // for an absent word, no per-segment SQL for sparse unions.
            let mut next = [usize::MAX; WORDS];
            for (i, list) in hot.lists.iter().flatten().enumerate() {
                next[i] = list.next_from(0).unwrap_or(usize::MAX);
            }
            loop {
                let ordinal = *next[..atoms.len()].iter().min().unwrap();
                if ordinal == usize::MAX { break; }
                let mut allowed = 0;
                for (i, list) in hot.lists.iter().flatten().enumerate() {
                    if next[i] == ordinal {
                        allowed |= 1u64 << i;
                        next[i] = list.next_from(ordinal + 1).unwrap_or(usize::MAX);
                    }
                }
                run(dir.segments[ordinal], allowed)?;
            }
        } else {
            let words = dir.segments.len().div_ceil(64);
            let mut build: Vec<_> = hot.lists.iter().map(|v| v.is_none().then(|| vec![0u64; words])).collect();
            for (ord, &entry) in dir.segments.iter().enumerate() {
                let mut allowed = self.allowed(entry.id, atoms);
                for (i, known) in hot.lists.iter().enumerate() {
                    if known.as_ref().is_some_and(|list| !list.contains(ord)) {
                        allowed &= !(1u64 << i);
                    }
                }
                let hits = run(entry, allowed)?;
                for (i, builder) in build.iter_mut().enumerate() {
                    if hits & (1u64 << i) != 0 {
                        if let Some(bits) = builder { bits[ord / 64] |= 1u64 << (ord % 64); }
                    }
                }
            }
            CACHE.with(|cell| {
                let mut current = cell.borrow_mut();
                if let Some(cache) = current.as_mut().filter(|c| c.epoch == hot.epoch) {
                    for (word, bits) in atoms.iter().zip(build) {
                        if let Some(bits) = bits {
                            cache.insert(&word.terms[0], List::from_bits(bits));
                        }
                    }
                }
            });
        }
        Ok(dir.totals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn fixture(n: usize) -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE sift_epoch(id INTEGER PRIMARY KEY, store BLOB, layout INTEGER);
             INSERT INTO sift_epoch VALUES(1, randomblob(16), 1);
             CREATE TABLE packed_segments(seg INTEGER PRIMARY KEY, hi INTEGER UNIQUE, slots, tokens);
             CREATE TABLE packed_state(id INTEGER PRIMARY KEY, pending, stale);
             INSERT INTO packed_state VALUES(1, 0, 0);"
        )?;
        crate::routing::init(&db)?;
        db.execute(
            "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<?1)
             INSERT INTO packed_segments SELECT 2*i,?1+1-i,10,100 FROM seq", [n as i64],
        )?;
        Ok(db)
    }

    fn exact(s: &str) -> Atom {
        Atom { terms: vec![s.into()], field: None, prefix: false }
    }

    // Simulates exact dictionary probes. Reverse seal order ensures that
    // queries use snapshot ordinals, not an assumption about segment IDs.
    fn examine(db: &Connection, words: &[Atom], budget: usize, n: usize) -> Result<Vec<usize>> {
        let routes = Routes::with_budget(db, words, budget)?;
        let mut probes = vec![0; words.len()];
        let mut hits = vec![0; words.len()];
        let mut last = i64::MAX;
        let totals = routes.scan(db, words, |seg, slots, tokens, probe| {
            assert!(seg < last);
            last = seg;
            assert_eq!((slots, tokens), (10, 100));
            for (i, a) in words.iter().enumerate() {
                let present = match a.terms[0].as_str() {
                    "rare" => seg == 6,
                    "dense" => seg % 4 == 0,
                    _ => false,
                };
                if probe.may_contain(i) {
                    probes[i] += 1;
                    if present {
                        probe.hit(i);
                        hits[i] += 1;
                    }
                }
            }
            Ok(())
        })?;
        for (i, a) in words.iter().enumerate() {
            assert_eq!(hits[i], match a.terms[0].as_str() {
                "rare" => 1,
                "dense" => n / 2,
                _ => 0,
            });
        }
        assert_eq!(totals, (10 * n as u64, 100 * n as u64));
        assert_eq!(routes.totals(db)?, totals);
        Ok(probes)
    }

    #[test]
    fn exact_union_skips_empty_and_sparse_segments_without_changing_totals() -> Result<()> {
        let db = fixture(135)?;
        let tx = db.unchecked_transaction()?;
        let words = [exact("rare"), exact("missing"), exact("dense")];
        let run = |atoms: &[Atom]| examine(&tx, atoms, 65536, 135);
        assert_eq!(run(&words[..2])?, [135, 135]);
        assert_eq!(run(&words[..2])?, [1, 0]);
        assert_eq!(run(&words)?, [1, 0, 135]);
        assert_eq!(run(&words)?, [1, 0, 67]);
        assert_eq!(run(&[exact("dense"), exact("rare"), exact("rare")])?, [67, 1, 1]);
        assert_eq!(run(&[exact("missing")])?, [0]);
        assert_eq!(examine(&tx, &words, 0, 135)?, [135; 3]);
        assert_eq!(examine(&tx, &[exact(&"z".repeat(MAX_TERM + 1))], 65536, 135)?, [135]);
        let mut prefix = exact("rare");
        prefix.prefix = true;
        assert!(Routes::with_budget(&tx, &[prefix], 65536)?.hot.is_none());
        Ok(())
    }

    #[test]
    fn failed_scan_dropped_and_changes_invalidate_membership() -> Result<()> {
        let db = fixture(12)?;
        let tx = db.unchecked_transaction()?;
        let words = [exact("rare")];
        let routes = Routes::with_budget(&tx, &words, 65536)?;
        let failed = routes.scan(&tx, &words, |_, _, _, _| anyhow::bail!("interrupted"));
        assert!(failed.is_err());
        let run = || examine(&tx, &words, 65536, 12);
        assert_eq!(run()?, [12]);
        assert_eq!(run()?, [1]);
        tx.execute_batch("UPDATE sift_epoch SET layout=-2")?;
        assert_eq!(run()?, [12]);
        assert_eq!(run()?, [1]);
        tx.execute_batch("UPDATE sift_epoch SET store=randomblob(16)")?;
        assert_eq!(run()?, [12]);
        tx.execute_batch("UPDATE packed_state SET stale=1")?;
        assert_eq!(run()?, [1]);
        tx.execute_batch("UPDATE packed_state SET pending=15")?;
        assert_eq!(run()?, [1]);
        Ok(())
    }

    #[test]
    fn large_directory_bypasses_cache_and_small_cache_evicts() -> Result<()> {
        let db = fixture(257)?;
        let tx = db.unchecked_transaction()?;
        let words = [exact("rare")];
        assert_eq!(examine(&tx, &words, MIN_BYTES, 257)?, [257]);
        assert_eq!(examine(&tx, &words, MIN_BYTES, 257)?, [257]);
        let run = |atoms: &[Atom]| examine(&tx, atoms, 16_384, 257);
        assert_eq!(run(&words)?, [257]);
        assert_eq!(run(&words)?, [1]);
        for i in 0..32 { run(&[exact(&format!("empty{i}"))])?; }
        assert_eq!(run(&words)?, [257]);
        assert_eq!(run(&words)?, [1]);
        Ok(())
    }

    #[test]
    #[ignore = "release diagnostic for segment traversal, excludes postings and scoring"]
    fn measure_routing_directory() -> Result<()> {
        for n in [16usize, 256, 4096] {
            let db = fixture(n)?;
            let tx = db.unchecked_transaction()?;
            let words = [exact("rare"), exact("missing")];
            for budget in [0, 1024 * 1024] {
                assert_eq!(examine(&tx, &words, budget, n)?, [n; 2]);
                let timer = Instant::now();
                let mut probes = 0usize;
                for _ in 0..128 {
                    probes += examine(&tx, &words, budget, n)?.iter().sum::<usize>();
                }
                let micros = timer.elapsed().as_secs_f64() * 1e6 / 128.;
                assert_eq!(probes, if budget == 0 { 256 * n } else { 128 });
                println!("ROUTING_DIRECTORY segments={n} budget={budget} probes/query={} traversal_us={micros:.2}", probes / 128);
            }
        }
        Ok(())
    }
}
