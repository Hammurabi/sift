//! Transposed, blocked Bloom filters for exact dictionary probes.
//!
//! Each immutable segment divides its filter into power-of-two stripes.
//! Ordering the table by (stripe, segment) lets one range read cover *all*
//! segments of a given filter size. A query reads one stripe per segment,
//! even if the whole filter is several hundred KiB. Only a verified negative
//! can suppress a dictionary lookup. Missing, stale-version and damaged
//! filters fall through to the ordinary exact reader.
use crate::matcher::Atom;
use anyhow::Result;
use rusqlite::{params, params_from_iter, Connection};
use std::collections::HashMap;

#[path = "segment_directory.rs"]
mod directory;

const MAX_KEYS: usize = 4 * 1024 * 1024;
const LEVELS: usize = 14; // 1, 2, 4, ..., 8,192 stripes
const LINE: usize = 32; // 256 bits, addressed by one hash byte per probe
const MAX_WIDTH: usize = 512;
const TAG: usize = 16;
// Budget space for the checksum, table and secondary-index records and
// page slack. Actual page allocation depends on SQLite's B-tree occupancy.
const OVERHEAD: usize = 128;
const MAX_PROBES: usize = 262_144;

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS packed_routes(
             bucket INTEGER NOT NULL,
             seg INTEGER NOT NULL REFERENCES packed_segments(seg) ON DELETE CASCADE,
             data BLOB NOT NULL, PRIMARY KEY(bucket,seg)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS packed_routes_by_seg ON packed_routes(seg);",
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
struct Key(u64);

impl Key {
    fn of(term: &str) -> Self {
        let h = blake3::hash(term.as_bytes());
        Self(u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap()))
    }

    #[inline]
    fn stripe(self, count: usize) -> usize {
        self.0 as usize & (count - 1)
    }

    // Disjoint bucket ranges [1,2), [2,4), [4,8), ... encode the level.
    fn buckets(self) -> [i64; LEVELS] {
        std::array::from_fn(|level| {
            let count = 1usize << level;
            (count + self.stripe(count)) as i64
        })
    }

    #[inline]
    fn probes(self, width: usize) -> [(usize, u8); 3] {
        // Bits 0..13 select a stripe. Use independent bits 16..32 to
        // reduce onto a possibly non-power-of-two number of cache lines.
        let line = (((self.0 >> 16) as u16 as usize) * (width / LINE)) >> 16;
        [32, 40, 48].map(|shift| {
            let bit = (self.0 >> shift) as u8;
            (line * LINE + usize::from(bit / 8), 1u8 << (bit % 8))
        })
    }
}

fn checksum(seg: i64, bucket: i64, bits: &[u8]) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    h.update(b"SIFT-BLOOM-1");
    h.update(&seg.to_le_bytes());
    h.update(&bucket.to_le_bytes());
    h.update(bits);
    h.finalize()
}

fn excludes(seg: i64, bucket: i64, data: &[u8], key: Key) -> bool {
    if !(LINE + TAG..=MAX_WIDTH + TAG).contains(&data.len()) {
        return false;
    }
    let (bits, tag) = data.split_at(data.len() - TAG);
    if bits.len() % LINE != 0 {
        return false;
    }
    // Positives always reach the exact dictionary. Avoid computing a
    // checksum unless a valid stripe could actually eliminate work.
    key.probes(bits.len()).iter().any(|&(i, mask)| bits[i] & mask == 0)
        && tag == &checksum(seg, bucket, bits).as_bytes()[..TAG]
}

fn layout(keys: usize, bytes: u64) -> Option<(usize, usize)> {
    if !(512..=MAX_KEYS).contains(&keys) || bytes < 64 * 1024 {
        return None;
    }
    // Reserve at most 7/8 byte per distinct term and ~2.1% of the
    // packed payload, including a conservative allowance per stripe.
    let budget = ((keys * 7 / 8) as u64).min(bytes / 48) as usize;
    let mut count = budget.div_ceil(MAX_WIDTH + OVERHEAD).next_power_of_two();
    let mut width = (budget / count).saturating_sub(OVERHEAD) / LINE * LINE;
    // Compare the adjacent smaller power of two as well. Fewer rows can
    // buy more useful bits after accounting for fixed per-row overhead.
    if count > 1 && width * 2 < MAX_WIDTH {
        count /= 2;
        width = MAX_WIDTH;
    }
    // Under 3.25 bits/key the false-positive rate rarely justifies the IO.
    if count > (1 << (LEVELS - 1)) || count * width * 32 < 13 * keys {
        return None;
    }
    Some((count, width))
}

pub(crate) struct Builder {
    keys: Vec<Key>,
    overflow: bool,
}

impl Builder {
    pub(crate) fn new() -> Self {
        Self { keys: Vec::new(), overflow: false }
    }

    pub(crate) fn add(&mut self, term: &str) {
        // The token limit also bounds distinct terms. If a future segment
        // format raises it, skip the entire filter rather than truncate it.
        if self.keys.len() < MAX_KEYS {
            self.keys.push(Key::of(term));
        } else {
            self.overflow = true;
        }
    }

    /// Run after publication has recorded bytes, in the same transaction.
    pub(crate) fn finish(self, db: &Connection, seg: i64) -> Result<()> {
        if self.overflow || self.keys.len() < 512 {
            return Ok(());
        }
        let bytes: i64 = db.query_row(
            "SELECT bytes FROM packed_segments WHERE seg=?",
            [seg],
            |row| row.get(0),
        )?;
        let Some((count, width)) = layout(self.keys.len(), bytes.max(0) as u64) else {
            return Ok(());
        };
        let mut stripes = vec![0u8; count * (width + TAG)];
        for key in self.keys {
            let start = key.stripe(count) * (width + TAG);
            for (i, mask) in key.probes(width) {
                stripes[start + i] |= mask;
            }
        }
        let mut insert = db.prepare_cached(
            "INSERT INTO packed_routes(bucket,seg,data) VALUES(?,?,?)",
        )?;
        for (i, data) in stripes.chunks_exact_mut(width + TAG).enumerate() {
            let bucket = (count + i) as i64;
            let hash = checksum(seg, bucket, &data[..width]);
            data[width..].copy_from_slice(&hash.as_bytes()[..TAG]);
            insert.execute(params![bucket, seg, &*data])?;
        }
        Ok(())
    }
}

fn exact_words(atom: &Atom) -> &[String] {
    let end = atom.terms.len().saturating_sub(usize::from(atom.prefix));
    &atom.terms[..end]
}

/// The negative masks belong only to the current read snapshot. A mask
/// spans up to 64 exact query words, including words inside phrases.
#[derive(Default)]
pub(crate) struct Routes<'a> {
    words: Vec<&'a str>,
    absent: HashMap<i64, u64>,
    hot: Option<directory::Snapshot>,
}

impl<'a> Routes<'a> {
    pub(crate) fn new(db: &Connection, atoms: &'a [Atom]) -> Result<Self> {
        Self::with_budget(db, atoms, crate::memory::routing_bytes())
    }

    fn with_budget(db: &Connection, atoms: &'a [Atom], budget: usize) -> Result<Self> {
        let mut routes = Self::default();
        if !atoms.iter().any(|a| !exact_words(a).is_empty())
            || !db.prepare_cached(
                "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='packed_routes'",
            )?.exists([])?
            || !db.prepare_cached("SELECT 1 FROM packed_segments LIMIT 1 OFFSET 3")?.exists([])?
        {
            return Ok(routes);
        }
        // A known term needs neither a Bloom probe nor a fresh SQL scan.
        // Only single-word atoms can populate the exact directory. The
        // general evaluator may still use ordinary dictionary probes.
        routes.hot = directory::Snapshot::open(db, atoms, budget)?;
        let mut words: Vec<_> = atoms.iter().enumerate()
            .filter(|(i, _)| !routes.hot.as_ref().is_some_and(|s| s.knows(*i)))
            .flat_map(|(_, a)| exact_words(a))
            .map(String::as_str).take(64).collect();
        if words.is_empty() || !db.prepare_cached("SELECT 1 FROM packed_routes LIMIT 1")?.exists([])? {
            return Ok(routes);
        }
        words.sort_unstable();
        words.dedup();
        routes.words = words;
        // One cached range query per word, independent of segment count.
        let mut query = db.prepare_cached(
            "SELECT bucket,seg,data FROM packed_routes
             WHERE bucket IN (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )?;
        // Even a query across millions of segments has a bounded set
        // of transient negative masks. Leave at least 7/8 of the worker
        // budget for the directory, cached lists and in-flight masks.
        // Quitting early only causes more exact lookups.
        let mut remaining = MAX_PROBES.min(budget / (8 * 64));
        'words: for (index, word) in routes.words.iter().enumerate() {
            let key = Key::of(word);
            let mut rows = query.query(params_from_iter(key.buckets()))?;
            while let Some(row) = rows.next()? {
                if remaining == 0 {
                    break 'words;
                }
                remaining -= 1;
                let (Ok(bucket), Ok(seg), Ok(data)) = (
                    row.get::<_, i64>(0), row.get::<_, i64>(1),
                    row.get_ref(2)?.as_blob(),
                ) else { continue };
                if excludes(seg, bucket, data, key) {
                    *routes.absent.entry(seg).or_default() |= 1 << index;
                }
            }
        }
        Ok(routes)
    }

    #[inline]
    pub(crate) fn may_contain(&self, seg: i64, term: &str) -> bool {
        let Some(&negative) = self.absent.get(&seg) else { return true };
        match self.words.binary_search(&term) {
            Ok(i) => negative & (1 << i) == 0,
            Err(_) => true,
        }
    }

    #[inline]
    pub(crate) fn may_match(&self, seg: i64, atom: &Atom) -> bool {
        exact_words(atom).iter().all(|word| self.may_contain(seg, word))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(terms: Vec<String>) -> Atom {
        Atom { terms, field: None, prefix: false }
    }

    fn fixture(segments: i64) -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE packed_segments(seg INTEGER PRIMARY KEY, bytes INTEGER NOT NULL);",
        )?;
        init(&db)?;
        for seg in 1..=segments {
            db.execute("INSERT INTO packed_segments VALUES(?,200000)", [seg])?;
            let mut builder = Builder::new();
            for i in 0..2048 {
                builder.add(&format!("doc{seg}word{i}"));
            }
            builder.add("العربية");
            builder.add("東京");
            builder.finish(&db, seg)?;
        }
        Ok(db)
    }

    #[test]
    fn stripe_layout_bounds_and_levels() {
        assert!(layout(500, 1_000_000).is_none());
        assert!(layout(50_000, 100_000).is_none());
        assert!(layout(MAX_KEYS + 1, u64::MAX).is_none());
        for keys in [512, 1024, 4789, 20_000, 100_000, 500_000, MAX_KEYS] {
            let bytes = keys as u64 * 1000;
            let (count, width) = layout(keys, bytes).unwrap();
            assert!(count.is_power_of_two());
            assert!((LINE..=MAX_WIDTH).contains(&width));
            assert_eq!(width % LINE, 0);
            assert!(count * (width + OVERHEAD) <= keys * 7 / 8);
            assert!((count * (width + OVERHEAD)) as u64 <= bytes / 48);
            let key = Key::of("solar");
            let expected = (count + key.stripe(count)) as i64;
            assert!(key.buckets().contains(&expected));
        }
    }

    #[test]
    fn exact_words_never_lost_and_cross_segment_misses_skip() -> Result<()> {
        let db = fixture(8)?;
        let mut skipped = 0;
        for start in (0..2048).step_by(64) {
            let words = (start..start + 64).map(|i| format!("doc4word{i}")).collect();
            let atoms = [atom(words)];
            let routes = Routes::new(&db, &atoms)?;
            assert!(routes.may_match(4, &atoms[0]));
            for word in &atoms[0].terms {
                assert!(routes.may_contain(4, word));
                assert!(routes.may_contain(0, word));
                for seg in 1..=8 {
                    if seg != 4 && !routes.may_contain(seg, word) {
                        skipped += 1;
                    }
                }
            }
        }
        assert!(skipped > 2048 * 7 * 2 / 3);
        let atoms = [
            atom(vec!["العربية".into(), "東京".into()]),
            Atom { prefix: true, field: None, terms: vec!["東京".into(), "doc".into()] },
            atom(vec!["doc".into()]),
        ];
        let routes = Routes::new(&db, &atoms)?;
        for seg in 1..=8 {
            assert!(routes.may_match(seg, &atoms[0]));
            // "doc" occurs as a complete word in the query set but is
            // only a prefix in this phrase. Its Bloom result is irrelevant.
            assert!(routes.may_match(seg, &atoms[1]));
            assert!(routes.may_contain(seg, "unprobed"));
        }
        Ok(())
    }

    #[test]
    fn missing_corrupt_and_legacy_routes_fall_back_to_exact_search() -> Result<()> {
        let atoms = [atom((0..32).map(|n| format!("nowhere{n}")).collect())];
        for db in [Connection::open_in_memory()?, fixture(3)?] {
            assert!(Routes::new(&db, &atoms)?.may_match(1, &atoms[0]));
        }
        let db = fixture(8)?;
        assert!(!Routes::new(&db, &atoms)?.may_match(1, &atoms[0]));
        db.execute_batch(
            "UPDATE packed_routes SET data=zeroblob(length(data)) WHERE seg=1;
             DELETE FROM packed_routes WHERE seg=2;
             UPDATE packed_routes SET data=x'00' WHERE seg=3;
             DELETE FROM packed_segments WHERE seg=4;",
        )?;
        let routes = Routes::new(&db, &atoms)?;
        for seg in 1..=4 {
            assert!(routes.may_match(seg, &atoms[0]));
        }
        assert!(!db.prepare("SELECT 1 FROM packed_routes WHERE seg=4")?.exists([])?);
        assert!(!routes.may_match(5, &atoms[0]));
        Ok(())
    }

    #[test]
    fn tag_binds_filter_to_segment_and_bucket() {
        let k = Key::of("missing");
        let mut data = vec![0; LINE];
        let hash = checksum(3, 1, &data);
        data.extend_from_slice(&hash.as_bytes()[..TAG]);
        assert!(excludes(3, 1, &data, k));
        assert!(!excludes(4, 1, &data, k));
        assert!(!excludes(3, 2, &data, k));
        data[0] ^= 1;
        assert!(!excludes(3, 1, &data, k));
    }

    #[test]
    #[ignore = "release diagnostic of sparse candidate rejection"]
    fn measure_routing() -> Result<()> {
        use std::time::Instant;
        let db = fixture(128)?;
        let bytes: i64 = db.query_row(
            "SELECT sum(length(data)) FROM packed_routes", [], |r| r.get(0),
        )?;
        let start = Instant::now();
        let mut misses = 0;
        for n in 0..1024 {
            let terms = [atom(vec![format!("doc7word{n}")])];
            let routes = Routes::new(&db, &terms)?;
            assert!(routes.may_match(7, &terms[0]));
            misses += (1..=128).filter(|&seg| !routes.may_match(seg, &terms[0])).count();
        }
        println!("ROUTING segments=128 probes=1024 stripe_bytes={bytes} missed_skipped_pct={:.2} probes_per_sec={:.0}",
            100.0 * misses as f64 / (127.0 * 1024.0), 1024.0 / start.elapsed().as_secs_f64());
        Ok(())
    }
}
