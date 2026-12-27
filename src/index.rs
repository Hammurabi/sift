//! Passage search over all segments, and the writer that adds to them.
//! The text itself lives in the page store.

use crate::{embed::{code, Embedder, Scorer}, segment::{length, merge, Builder, Cursor, Doc, Entry, Segment, DONE, HEADING, TEXT, TITLE}, words::words};
use anyhow::Result;
use rayon::prelude::*;
use rusqlite::{params, Connection};
use std::{cmp::Reverse, collections::{BinaryHeap, HashMap, HashSet}, path::{Path, PathBuf}, sync::{atomic::{AtomicU32, Ordering::Relaxed}, Arc, RwLock}, thread::JoinHandle};

/// Retrieval modes exist so that quality can be compared, not only assumed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode { Hybrid, Keywords, Filter, Vectors }

#[derive(Debug, Clone)]
pub struct Hit {
    /// Segment and passage inside it.
    pub at: (u32, u32),
    pub page: u64, pub part: u32, pub kind: u8, pub trust: u64, pub score: f32,
}

const SHORTLIST: usize = 4_000;
const KEYWORDS: usize = 1_000;
/// The best word matches that set how close in meaning the other passages must be.
const FLOOR_FROM: usize = 50;
/// Share of the hybrid score that comes from matching words.
pub const WORDS: f32 = 0.5;
/// Weight of a match in each field, and the share that weaker fields still add.
const BOOST: [f32; 3] = [0.8, 0.8, 1.0];
const TIE: f32 = 0.3;
const K1: f32 = 1.2;
const B: f32 = 0.75;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS segments(seq INTEGER PRIMARY KEY, file TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sites(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, trust INTEGER NOT NULL);";

/// The segments of one commit, oldest first. A page counts only in its newest segment.
#[derive(Default)]
pub struct Snapshot { seqs: Vec<i64>, segments: Vec<Arc<Segment>>, alive: Vec<Vec<u64>>, living: Vec<u32>, sites: Arc<HashMap<u32, (String, u64)>> }

/// Limits on which pages a search may return, applied inside the index so that
/// a narrow filter still finds every match rather than a few of the best overall.
#[derive(Default)]
pub struct Scope {
    /// Sites allowed, or all.
    pub sites: Option<HashSet<u32>>,
    /// Words, or groups of words, that a page must hold, and those it must not.
    pub must: Vec<Vec<String>>,
    pub not: Vec<Vec<String>>,
}

impl Scope {
    pub fn is_empty(&self) -> bool { self.sites.is_none() && self.must.is_empty() && self.not.is_empty() }
}

/// Pages of one segment that hold every one of these words, in any field.
fn holding(seg: &Segment, words: &[String]) -> Vec<u64> {
    let mut all: Option<Vec<u64>> = None;
    for w in words {
        let mut has = vec![0u64; seg.ids.len().div_ceil(64)];
        for e in seg.find(w) {
            let mut c = seg.cursor(&e);
            while c.page() != DONE { let p = c.page() as usize; has[p / 64] |= 1 << (p % 64); c.next(); }
        }
        all = Some(match all { None => has, Some(mut a) => { a.iter_mut().zip(&has).for_each(|(x, y)| *x &= y); a } });
    }
    all.unwrap_or_default()
}

impl Snapshot {
    fn new(list: Vec<(i64, Arc<Segment>)>, sites: HashMap<u32, (String, u64)>) -> Self {
        let mut s = Self { sites: Arc::new(sites), ..Default::default() };
        for (seq, seg) in list { s.seqs.push(seq); s.segments.push(seg); }
        let mut seen = vec![0u64; s.segments.iter().flat_map(|x| x.ids.iter().chain(&x.removed)).max().map_or(0, |m| *m as usize / 64 + 1)];
        for seg in s.segments.iter().rev() {
            let mut alive = vec![0u64; seg.ids.len().div_ceil(64)];
            let mut n = 0;
            for (i, &id) in seg.ids.iter().enumerate() {
                let (w, b) = (id as usize / 64, 1 << (id % 64));
                if seen[w] & b == 0 { seen[w] |= b; alive[i / 64] |= 1 << (i % 64); n += 1; }
            }
            for &id in &seg.removed { seen[id as usize / 64] |= 1 << (id % 64); }
            s.alive.push(alive);
            s.living.push(n);
        }
        s.alive.reverse();
        s.living.reverse();
        s
    }
    fn is_alive(&self, seg: usize, page: u32) -> bool { self.alive[seg][page as usize / 64] >> (page % 64) & 1 == 1 }
    pub fn segments(&self) -> &[Arc<Segment>] { &self.segments }
    pub fn site(&self, id: u32) -> Option<&(String, u64)> { self.sites.get(&id) }
    /// Every site with a page table number: name and trust.
    pub fn sites(&self) -> impl Iterator<Item = (u32, &(String, u64))> { self.sites.iter().map(|(k, v)| (*k, v)) }

    /// The same pages, less those the scope leaves out.
    fn narrowed(&self, scope: &Scope) -> Self {
        let alive = self.segments.par_iter().zip(&self.alive).map(|(seg, alive)| {
            let mut a = alive.clone();
            if let Some(ok) = &scope.sites {
                let runs = seg.site_runs();
                for (k, &(site, first)) in runs.iter().enumerate() {
                    if ok.contains(&site) { continue; }
                    for p in first..runs.get(k + 1).map_or(seg.ids.len() as u32, |x| x.1) { a[p as usize / 64] &= !(1 << (p % 64)); }
                }
            }
            for w in &scope.must { a.iter_mut().zip(holding(seg, w)).for_each(|(x, y)| *x &= y); }
            for w in &scope.not { if !w.is_empty() { a.iter_mut().zip(holding(seg, w)).for_each(|(x, y)| *x &= !y); } }
            a
        }).collect::<Vec<_>>();
        let living = alive.iter().map(|a| a.iter().map(|w| w.count_ones()).sum()).collect();
        Self { seqs: self.seqs.clone(), segments: self.segments.clone(), alive, living, sites: self.sites.clone() }
    }
    pub fn passages(&self) -> u64 {
        self.segments.iter().zip(&self.alive).zip(&self.living).map(|((s, a), n)| {
            if *n as usize == s.ids.len() { return s.passages() as u64; }
            (0..s.ids.len()).filter(|p| a[p / 64] >> (p % 64) & 1 == 1).map(|p| (s.starts[p + 1] - s.starts[p]) as u64).sum()
        }).sum()
    }
}

pub struct Index { dir: PathBuf, now: RwLock<Arc<Snapshot>> }

impl Index {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self { dir: dir.to_owned(), now: RwLock::default() })
    }
    pub fn snapshot(&self) -> Arc<Snapshot> { self.now.read().unwrap().clone() }

    /// Reload if another process has committed since.
    pub fn refresh(&self, db: &Connection) -> Result<()> {
        let seen: Vec<String> = db.prepare_cached("SELECT file FROM segments ORDER BY seq")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        if self.snapshot().segments.iter().map(|s| name(&s.path)).eq(seen) { Ok(()) } else { self.reload(db) }
    }

    /// Take over the segments listed in the page table. Files already open are reused.
    pub fn reload(&self, db: &Connection) -> Result<()> {
        let rows = || db.prepare_cached("SELECT seq,file FROM segments ORDER BY seq")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<Vec<(i64, String)>>>();
        for attempt in 0.. {
            let list = rows()?;
            let sites = db.prepare_cached("SELECT id,name,trust FROM sites")?.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))))?.collect::<rusqlite::Result<_>>()?;
            let old: HashMap<PathBuf, Arc<Segment>> = self.snapshot().segments.iter().map(|s| (s.path.clone(), s.clone())).collect();
            let open = list.iter().map(|(seq, f)| {
                let path = self.dir.join(f);
                Ok((*seq, match old.get(&path) { Some(s) => s.clone(), None => Arc::new(Segment::open(&path)?) }))
            }).collect::<Result<Vec<_>>>();
            match open {
                Ok(v) => { *self.now.write().unwrap() = Arc::new(Snapshot::new(v, sites)); return Ok(()); }
                // Another process may have just merged the files this list names.
                Err(e) if attempt >= 3 || rows()? == list => return Err(e),
                Err(_) => {}
            }
        }
        unreachable!()
    }
}

/// Smallest group of neighbours worth merging, and the most pages merged into one.
const FAN: usize = 8;
const LARGEST: u32 = 2_000_000;
type Merged = (Vec<i64>, PathBuf);

/// Adds pages. Nothing is visible before the page table commits.
pub struct IndexWriter {
    index: Arc<Index>, open: Builder, budget: usize, serial: u64, stale: Vec<PathBuf>,
    merging: Option<JoinHandle<Result<Merged>>>, _lock: std::fs::File,
}

impl IndexWriter {
    pub fn open(index: Arc<Index>, db: &Connection, ram_mb: usize) -> Result<Self> {
        use fs4::fs_std::FileExt;
        let lock = std::fs::File::create(index.dir.join("lock"))?;
        anyhow::ensure!(FileExt::try_lock_exclusive(&lock).unwrap_or(false), "the index is already open for writing, stop the other SIFT process first");
        index.reload(db)?;
        // A crash can leave files that no commit ever named.
        let known: HashSet<PathBuf> = index.snapshot().segments.iter().map(|s| s.path.clone()).collect();
        let mut serial = 0;
        for f in std::fs::read_dir(&index.dir)?.flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "seg")) {
            serial = serial.max(f.file_stem().and_then(|s| s.to_str()?.parse().ok()).unwrap_or(0));
            if !known.contains(&f) { let _ = std::fs::remove_file(f); }
        }
        Ok(Self { index, open: Builder::default(), budget: ram_mb.clamp(64, 64_000) << 20, serial, stale: vec![], merging: None, _lock: lock })
    }

    fn fresh(&mut self) -> (u64, PathBuf) { self.serial += 1; (self.serial, self.index.dir.join(format!("{}.seg", self.serial))) }

    /// Add a page, replacing any earlier version of it.
    pub fn put(&mut self, db: &Connection, page: u32, site: u32, doc: Doc) -> Result<()> {
        self.open.add(page, site, doc);
        if self.open.bytes > self.budget { self.flush(db)?; }
        Ok(())
    }
    pub fn remove(&mut self, page: u32) { self.open.remove(page); }

    fn flush(&mut self, db: &Connection) -> Result<()> {
        if self.open.is_empty() { return Ok(()); }
        let (_, path) = self.fresh();
        std::mem::take(&mut self.open).write(&path)?;
        db.execute("INSERT INTO segments(seq,file) SELECT coalesce(max(seq),0)+1,? FROM segments", [name(&path)])?;
        Ok(())
    }

    /// Write everything into the open transaction. Call `committed` after it commits.
    pub fn prepare(&mut self, db: &Connection) -> Result<()> {
        self.flush(db)?;
        if self.merging.as_ref().is_some_and(|m| m.is_finished()) { self.adopt(db)?; }
        Ok(())
    }

    fn adopt(&mut self, db: &Connection) -> Result<()> {
        let Some(m) = self.merging.take() else { return Ok(()) };
        let (seqs, path) = m.join().map_err(|_| anyhow::anyhow!("merging the index crashed"))??;
        for s in &seqs {
            let old: String = db.query_row("SELECT file FROM segments WHERE seq=?", [s], |r| r.get(0))?;
            self.stale.push(self.index.dir.join(old));
            db.execute("DELETE FROM segments WHERE seq=?", [s])?;
        }
        db.execute("INSERT INTO segments(seq,file) VALUES(?,?)", params![seqs.last(), name(&path)])?;
        Ok(())
    }

    /// Show the new state to searches, drop replaced files and start the next merge.
    pub fn committed(&mut self, db: &Connection) -> Result<()> {
        self.index.reload(db)?;
        // Windows refuses while a search still reads a file, so try again later.
        self.stale.retain(|p| std::fs::remove_file(p).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound));
        if self.merging.is_some() { return Ok(()); }
        let now = self.index.snapshot();
        let Some(r) = choose(&now.segments.iter().zip(&now.living).map(|(s, n)| (s.ids.len() as u32, *n)).collect::<Vec<_>>()) else { return Ok(()) };
        let (_, path) = self.fresh();
        self.merging = Some(std::thread::spawn(move || {
            let from: Vec<_> = r.clone().map(|i| (&*now.segments[i], &now.alive[i][..])).collect();
            merge(&path, &from, r.start == 0)?;
            Ok((now.seqs[r].to_vec(), path))
        }));
        Ok(())
    }

    /// Wait for a running merge and include it. False if there was none.
    pub fn settle(&mut self, db: &Connection) -> Result<bool> { let some = self.merging.is_some(); self.adopt(db)?; Ok(some) }
}

fn name(p: &Path) -> String { p.file_name().unwrap_or_default().to_string_lossy().into_owned() }

/// Which neighbours to merge next, from their page counts with and without dead pages.
/// Similar sizes are merged together, so each page is rewritten only a few times.
fn choose(size: &[(u32, u32)]) -> Option<std::ops::Range<usize>> {
    let level = |n: u32| (n.max(1_000) as f32 / 1_000.0).log(FAN as f32) as u32;
    let mut end = size.len();
    while end > 0 {
        // A run may hold smaller segments than its largest, never bigger ones.
        let top = level(size[end - 1].1);
        let (mut start, mut sum) = (end, 0);
        while start > 0 && level(size[start - 1].1) <= top && sum + size[start - 1].1 <= LARGEST { start -= 1; sum += size[start].1; }
        if end - start >= FAN { return Some(start..end); }
        end = start.min(end - 1);
    }
    // Reclaim space once a third of a segment is dead.
    (0..size.len()).find(|&i| size[i].0 >= 1_000 && size[i].1 < size[i].0 / 3 * 2).map(|i| i..i + 1)
}

/// What a query asks for: single words, and quoted phrases that must appear.
#[derive(Default)]
struct Query { words: Vec<String>, phrases: Vec<Vec<String>> }

impl Query {
    fn new(text: &str) -> Self {
        let quoted = text.matches('"').count() >= 2;
        let mut q = Self::default();
        for (i, piece) in text.split('"').enumerate() {
            let w: Vec<String> = words(piece);
            if quoted && i % 2 == 1 && w.len() > 1 { q.phrases.push(w) } else { q.words.extend(w.into_iter().take(64)) }
        }
        q
    }
}

/// BM25 for one field: how length changes the weight of repeated words.
struct Lengths([f32; 256]);
impl Lengths {
    fn new(tokens: u64, passages: u64) -> Self {
        let average = tokens as f32 / passages as f32;
        Self(std::array::from_fn(|i| K1 * (1.0 - B + B * length(i as u8) as f32 / average)))
    }
    #[inline] fn part(&self, times: u32, norm: u8) -> f32 { times as f32 / (times as f32 + self.0[norm as usize]) }
}

/// One query word with its weight per field and its lists in every segment.
struct Term { weight: [f32; 3], idf: f32, most: f32, entries: Vec<Vec<Entry>> }

struct Stats { lengths: [Lengths; 3] }

/// Combine the fields of one word: the best counts fully, the others a little.
#[inline] fn fields(x: [f32; 3]) -> f32 {
    let best = x[0].max(x[1]).max(x[2]);
    best + (x[0] + x[1] + x[2] - best) * TIE
}

/// Keeps the best passages and shares the score to beat between threads.
struct Best<'a> { heap: BinaryHeap<Reverse<(Order, Reverse<(u32, u32)>)>>, keep: usize, beat: &'a AtomicU32 }
#[derive(PartialEq, Clone, Copy)] struct Order(f32);
impl Eq for Order {}
impl PartialOrd for Order { fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(o)) } }
impl Ord for Order { fn cmp(&self, o: &Self) -> std::cmp::Ordering { self.0.total_cmp(&o.0) } }

impl Best<'_> {
    #[inline] fn beat(&self) -> f32 { f32::from_bits(self.beat.load(Relaxed)) }
    #[inline] fn add(&mut self, score: f32, at: (u32, u32)) {
        let x = Reverse((Order(score), Reverse(at)));
        if self.heap.len() < self.keep { self.heap.push(x); } else {
            let mut low = self.heap.peek_mut().unwrap();
            if x < *low { *low = x; } else { return; }
        }
        if self.heap.len() == self.keep {
            // Scores are never negative, so their bits sort like the numbers.
            self.beat.fetch_max(self.heap.peek().unwrap().0.0.0.to_bits(), Relaxed);
        }
    }
}

/// Lists of one word in one segment, walked together.
struct Walk<'a> { term: &'a Term, lists: Vec<(usize, Cursor<'a>)> }

impl Walk<'_> {
    #[inline] fn page(&self) -> u32 { self.lists.iter().map(|l| l.1.page()).min().unwrap_or(DONE) }
    fn seek(&mut self, p: u32) { for l in &mut self.lists { l.1.seek(p); } }
    #[inline] fn pass(&mut self, p: u32) { for l in &mut self.lists { if l.1.page() == p { l.1.next(); } } }
}

/// Room for the scores of one page.
#[derive(Default)]
struct Page { total: Vec<f32>, text: Vec<f32>, heads: Vec<f32> }

impl Page {
    fn begin(&mut self, n: usize) { self.total.clear(); self.total.resize(n, 0.0); }

    /// Add one word's score to every passage of page `p`.
    fn add(&mut self, seg: &Segment, stats: &Stats, p: u32, w: &mut Walk) {
        let (from, n) = (seg.starts[p as usize], self.total.len());
        // Most matches are in the text alone and touch only a few passages.
        if w.lists.iter().all(|(f, c)| *f == TEXT || c.page() != p) {
            let c = &mut w.lists.last_mut().unwrap().1;
            for &(x, times) in c.posts() { if let Some(t) = self.total.get_mut(x as usize) { *t += w.term.weight[TEXT] * stats.lengths[TEXT].part(times, seg.norm(from + x)); } }
            return;
        }
        let (mut title, mut heads, mut text) = (0.0, false, false);
        for (f, c) in &mut w.lists {
            if c.page() != p { continue; }
            let (weight, lengths) = (w.term.weight[*f], &stats.lengths[*f]);
            match *f {
                TITLE => title = weight * lengths.part(c.posts()[0].1, seg.title_norm(p)),
                HEADING => {
                    let (a, b) = (seg.run(from), seg.run(from + n as u32));
                    self.heads.clear();
                    self.heads.resize((b - a) as usize, 0.0);
                    for &(run, times) in c.posts() { if let Some(h) = self.heads.get_mut(run as usize) { *h = weight * lengths.part(times, seg.heading_norm(a + run)); } }
                    heads = true;
                }
                _ => {
                    self.text.clear();
                    self.text.resize(n, 0.0);
                    for &(x, times) in c.posts() { if let Some(t) = self.text.get_mut(x as usize) { *t = weight * lengths.part(times, seg.norm(from + x)); } }
                    text = true;
                }
            }
        }
        let mut run = usize::MAX;
        for i in 0..n {
            if heads && seg.starts_heading(from + i as u32) { run = run.wrapping_add(1); }
            let x = fields([title, if heads { self.heads.get(run).copied().unwrap_or(0.0) } else { 0.0 }, if text { self.text[i] } else { 0.0 }]);
            self.total[i] += x;
        }
    }
}

/// A phrase as one scoring unit.
struct Phrase { terms: Vec<usize>, weight: f32 }

/// Everything a search needs to know about its words.
struct Plan<'a> { snap: &'a Snapshot, stats: Stats, terms: Vec<Term>, words: Vec<usize>, phrases: Vec<Phrase> }

impl<'a> Plan<'a> {
    fn new(snap: &'a Snapshot, q: &Query) -> Self {
        let passages: u64 = snap.segments.iter().map(|s| s.passages() as u64).sum();
        let stats = Stats { lengths: std::array::from_fn(|f| Lengths::new(snap.segments.iter().map(|s| s.totals[f]).sum(), passages)) };
        let mut unique: Vec<&String> = q.words.iter().chain(q.phrases.iter().flatten()).collect();
        unique.sort();
        unique.dedup();
        let idf = |df: u64| { let x = ((passages - df.min(passages)) as f32 + 0.5) / (df as f32 + 0.5); (1.0 + x).ln() };
        let terms: Vec<Term> = unique.par_iter().map(|w| {
            let entries: Vec<Vec<Entry>> = snap.segments.iter().map(|s| s.find(w)).collect();
            let mut df = [0u64; 3];
            for (s, es) in snap.segments.iter().zip(&entries) { for e in es { df[e.field] += e.passages(s) as u64; } }
            let weight = std::array::from_fn(|f| if df[f] == 0 { 0.0 } else { idf(df[f]) * (1.0 + K1) * BOOST[f] });
            Term { weight, idf: idf(df[TEXT]), most: fields(weight), entries }
        }).collect();
        let at = |w: &String| unique.binary_search(&w).unwrap();
        let phrases = q.phrases.iter().map(|p| {
            let t: Vec<usize> = p.iter().map(at).collect();
            let sum: f32 = t.iter().map(|&i| terms[i].idf).sum();
            Phrase { weight: sum * (1.0 + K1), terms: t }
        }).collect();
        Self { words: q.words.iter().map(at).collect(), phrases, stats, terms, snap }
    }

    fn walk(&self, seg: usize, t: usize) -> Walk<'_> {
        let s = &self.snap.segments[seg];
        Walk { term: &self.terms[t], lists: self.terms[t].entries[seg].iter().map(|e| (e.field, s.cursor(e))).collect() }
    }

    /// Page ranges that threads can work on separately.
    fn jobs(&self) -> Vec<(usize, u32, u32)> {
        let mut jobs = Vec::new();
        for (i, s) in self.snap.segments.iter().enumerate() {
            let n = s.ids.len() as u32;
            let step = (n / (2 * rayon::current_num_threads() as u32) + 1).max(512);
            jobs.extend((0..n).step_by(step as usize).map(|a| (i, a, (a + step).min(n))));
        }
        jobs
    }

    /// The best passages by words alone.
    fn keywords(&self, keep: usize) -> Vec<(f32, (u32, u32))> {
        let beat = AtomicU32::new(0);
        self.best(keep, |i, from, to| {
            let mut best = Best { heap: BinaryHeap::new(), keep, beat: &beat };
            self.range(i, from, to, &mut best);
            best
        })
    }

    /// Run every job and keep the best of all of them.
    fn best<'b>(&self, keep: usize, job: impl Fn(usize, u32, u32) -> Best<'b> + Sync) -> Vec<(f32, (u32, u32))> {
        let mut all: Vec<(f32, (u32, u32))> = self.jobs().into_par_iter().flat_map_iter(|(i, from, to)| {
            job(i, from, to).heap.into_iter().map(|Reverse((s, Reverse(at)))| (s.0, at)).collect::<Vec<_>>()
        }).collect();
        all.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        all.truncate(keep);
        all
    }

    fn range(&self, i: usize, from: u32, to: u32, best: &mut Best) {
        let seg = &*self.snap.segments[i];
        let mut walks: Vec<Walk> = self.words.iter().map(|&t| self.walk(i, t)).filter(|w| !w.lists.is_empty()).collect();
        if walks.is_empty() { return; }
        // From least to most valuable. Words that cannot reach the score to beat
        // even together are only looked up on pages that hold a better word.
        let mut order: Vec<usize> = (0..walks.len()).collect();
        order.sort_by(|&a, &b| walks[a].term.most.total_cmp(&walks[b].term.most));
        let sums: Vec<f32> = order.iter().scan(0.0, |s, &w| { *s += walks[w].term.most; Some(*s * 1.0001) }).collect();
        for w in &mut walks { w.seek(from); }
        let mut room = Page::default();
        let mut weak = 0;
        loop {
            let beat = best.beat();
            while weak < order.len() && sums[weak] < beat { weak += 1; }
            if weak == order.len() { return; }
            let p = order[weak..].iter().map(|&w| walks[w].page()).min().unwrap();
            if p >= to { return; }
            let strong: f32 = order[weak..].iter().filter(|&&w| walks[w].page() == p).map(|&w| walks[w].term.most).sum();
            let most = strong * 1.0001 + if weak > 0 { sums[weak - 1] } else { 0.0 };
            if most >= beat && self.snap.is_alive(i, p) {
                room.begin((seg.starts[p as usize + 1] - seg.starts[p as usize]) as usize);
                for k in (0..order.len()).rev() {
                    // The words left over can add no more than this.
                    if k < weak && room.total.iter().fold(0f32, |a, &b| a.max(b)) * 1.0001 + sums[k] < beat { break; }
                    let w = &mut walks[order[k]];
                    if k < weak { w.seek(p); }
                    if w.page() == p { room.add(seg, &self.stats, p, w); }
                }
                for (x, &score) in room.total.iter().enumerate() { if score > 0.0 && score >= beat { best.add(score, (i as u32, seg.starts[p as usize] + x as u32)); } }
            }
            for &w in &order[weak..] { walks[w].pass(p); }
        }
    }

    /// The best passages that hold every quoted phrase.
    fn quoted(&self, keep: usize) -> Vec<(f32, (u32, u32))> {
        let mut need: Vec<usize> = self.phrases.iter().flat_map(|p| p.terms.iter().copied()).collect();
        need.sort();
        need.dedup();
        // Start from the rarest word.
        need.sort_by_key(|&t| Reverse(Order(self.terms[t].idf)));
        let beat = AtomicU32::new(0);
        self.best(keep, |i, from, to| {
            let mut best = Best { heap: BinaryHeap::new(), keep, beat: &beat };
            let seg = &*self.snap.segments[i];
            let mut lists: Vec<Cursor> = need.iter().filter_map(|&t| self.terms[t].entries[i].iter().find(|e| e.field == TEXT)).map(|e| seg.cursor(e)).collect();
            if lists.len() < need.len() { return best; }
            let phrases: Vec<(Vec<usize>, f32)> = self.phrases.iter().map(|p| (p.terms.iter().map(|t| need.iter().position(|x| x == t).unwrap()).collect(), p.weight)).collect();
            let mut others: Vec<Walk> = self.words.iter().map(|&t| self.walk(i, t)).filter(|w| !w.lists.is_empty()).collect();
            let (mut room, mut p, mut units) = (Page::default(), from, Vec::new());
            'pages: loop {
                for l in &mut lists {
                    l.seek(p);
                    let at = l.page();
                    if at >= to { return best; }
                    if at > p { p = at; continue 'pages; }
                }
                let first = seg.starts[p as usize];
                units.clear();
                if self.snap.is_alive(i, p) { units.extend(lists[0].posts().iter().map(|x| (x.0, 0f32))); }
                for l in &mut lists[1..] { let posts = l.posts(); units.retain(|u| posts.binary_search_by_key(&u.0, |x| x.0).is_ok()); }
                units.retain_mut(|(u, score)| phrases.iter().all(|(terms, weight)| {
                    let times = together(&mut lists, terms, *u);
                    *score += weight * self.stats.lengths[TEXT].part(times, seg.norm(first + *u));
                    times > 0
                }));
                if !units.is_empty() {
                    room.begin((seg.starts[p as usize + 1] - first) as usize);
                    for w in &mut others { w.seek(p); if w.page() == p { room.add(seg, &self.stats, p, w); } }
                    for &(u, score) in &units { best.add(score + room.total[u as usize], (i as u32, first + u)); }
                }
                p += 1;
            }
        })
    }
}

/// How often the words stand next to each other, in this order, in one passage.
fn together(lists: &mut [Cursor], terms: &[usize], unit: u32) -> u32 {
    let mut starts: Vec<u32> = lists[terms[0]].places(unit).to_vec();
    for (n, &t) in terms.iter().enumerate().skip(1) {
        if starts.is_empty() { break; }
        let here = lists[t].places(unit);
        starts.retain(|s| here.binary_search(&(s + n as u32)).is_ok());
    }
    starts.len() as u32
}

/// The passages of living pages whose 64-bit code differs least from the query's.
fn nearest(s: &Snapshot, want: u64, keep: usize) -> Vec<(u32, u32)> {
    const STEP: u32 = 1 << 15;
    let jobs: Vec<(usize, u32, u32)> = s.segments.iter().enumerate().flat_map(|(i, seg)| {
        let n = seg.ids.len() as u32;
        (0..n).step_by(STEP as usize).map(move |a| (i, a, (a + STEP).min(n)))
    }).collect();
    // Passages of the living pages in a range, as runs of codes.
    let runs = |&(i, from, to): &(usize, u32, u32)| {
        let (seg, codes) = (&s.segments[i], s.segments[i].filter());
        (from..to).filter(move |&p| s.is_alive(i, p)).map(move |p| {
            let (a, b) = (seg.starts[p as usize], seg.starts[p as usize + 1]);
            (a, &codes[a as usize..b as usize])
        })
    };
    // Count distances first, then collect only those under the cutoff.
    let counts = jobs.par_iter().map(|j| {
        let mut n = [0usize; 65];
        for (_, codes) in runs(j) { for c in codes { n[(c ^ want).count_ones() as usize] += 1; } }
        n
    }).reduce(|| [0; 65], |mut a, b| { a.iter_mut().zip(b).for_each(|(x, y)| *x += y); a });
    let (mut total, mut cutoff) = (0, 64);
    for (d, n) in counts.iter().enumerate() { total += n; if total >= keep { cutoff = d as u32; break; } }
    let mut near: Vec<(u32, (u32, u32))> = jobs.par_iter().flat_map_iter(|j| {
        let i = j.0 as u32;
        runs(j).flat_map(move |(a, codes)| codes.iter().enumerate().filter_map(move |(d, c)| {
            let x = (c ^ want).count_ones();
            (x <= cutoff).then_some((x, (i, a + d as u32)))
        })).collect::<Vec<_>>()
    }).collect();
    near.sort_unstable();
    near.truncate(keep);
    near.into_iter().map(|x| x.1).collect()
}

/// Passages of one page, best first, with the page's combined score.
#[derive(Clone)]
pub struct Group { pub page: u64, pub score: f32, pub hits: Vec<Hit> }

/// Pages in order, best first.
pub fn search(s: &Snapshot, model: &Embedder, text: &str, mode: Mode, trusted: bool, scope: &Scope) -> Vec<Group> {
    let narrow;
    let s = if scope.is_empty() { s } else { narrow = s.narrowed(scope); &narrow };
    if s.living.iter().all(|n| *n == 0) { return vec![]; }
    let vector = model.embed(text);
    let usable = vector.iter().any(|x| *x != 0.0);
    let query = Query::new(text);
    let exact = !query.phrases.is_empty() && matches!(mode, Mode::Hybrid | Mode::Keywords);
    if s.segments.is_empty() { return vec![]; }
    let mut scores: HashMap<(u32, u32), f32> = HashMap::new();
    if matches!(mode, Mode::Hybrid | Mode::Keywords) {
        let plan = Plan::new(s, &query);
        let found = if exact { plan.quoted(KEYWORDS) } else { plan.keywords(KEYWORDS) };
        let best = found.first().map_or(1e-9, |x| x.0.max(1e-9));
        scores.extend(found.into_iter().map(|(v, at)| (at, v / best)));
    }
    // Quoted phrases are a requirement, so only exact matches qualify. A search none of whose
    // words occur anywhere, such as `xqzvbnmpl`, has no answer here: the passages nearest
    // in meaning to nonsense are only the least far away.
    let unknown = mode == Mode::Hybrid && scores.is_empty();
    if usable && mode != Mode::Keywords && !exact && !unknown {
        for at in nearest(s, code(&vector)[0], SHORTLIST) { scores.entry(at).or_insert(0.0); }
    }
    let scorer = Scorer::new(&vector);
    let want = code(&vector)[0];
    let mut found: Vec<((u32, u32), f32)> = scores.into_iter().collect();
    found.sort_unstable_by_key(|x| x.0);
    let scored: Vec<(Hit, f32, f32)> = found.par_chunks(128).flat_map_iter(|part| part.chunk_by(|a, b| a.0.0 == b.0.0).flat_map(|same| {
        let seg = &s.segments[same[0].0.0 as usize];
        let mut codes = seg.codes();
        same.iter().map(|&(at, words)| {
            let p = seg.page_of(at.1);
            let meaning = match mode { Mode::Keywords => 0.0, Mode::Filter => 1.0 - (seg.filter()[at.1 as usize] ^ want).count_ones() as f32 / 64.0, _ => scorer.score(&codes.get(at.1)) };
            (Hit { at, page: seg.ids[p as usize] as u64, part: at.1 - seg.starts[p as usize], kind: seg.kind(at.1), trust: s.site(seg.site(p)).map_or(50, |x| x.1), score: blend(mode, words, meaning) }, words, meaning)
        }).collect::<Vec<_>>()
    }).collect::<Vec<_>>()).collect();
    let floor = if mode == Mode::Hybrid { meaning_floor(&scored) } else { f32::MIN };
    let mut hits: Vec<Hit> = scored.into_iter().filter(|(_, words, meaning)| *words > 0.0 || *meaning >= floor).map(|x| x.0).collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.at.cmp(&b.at)));
    group(hits, trusted)
}

/// How close in meaning a passage that holds none of the words must be to be shown: as close
/// as all but the weakest tenth of the best word matches. Real paraphrases, such as photosynthesis
/// for "how plants make food", clear it; the nearest passages to a search the index barely
/// knows do not, because only the passages that hold its words are about it. On judged
/// questions (BEIR SciFact) a stricter floor, such as the median, began to lose answers.
fn meaning_floor(scored: &[(Hit, f32, f32)]) -> f32 {
    let mut by_words: Vec<(f32, f32)> = scored.iter().filter(|x| x.1 > 0.0).map(|x| (x.1, x.2)).collect();
    if by_words.is_empty() { return f32::MIN; }
    by_words.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    let mut top: Vec<f32> = by_words.into_iter().take(FLOOR_FROM).map(|x| x.1).collect();
    top.sort_unstable_by(f32::total_cmp);
    top[(top.len() - 1) / 10]
}

fn blend(mode: Mode, words: f32, meaning: f32) -> f32 {
    match mode { Mode::Keywords => words, Mode::Filter | Mode::Vectors => meaning, Mode::Hybrid => WORDS * words + (1.0 - WORDS) * meaning.max(0.0) }
}

/// A page scores by its best passage, plus a shrinking share of the next ones.
fn group(hits: Vec<Hit>, trusted: bool) -> Vec<Group> {
    let mut pages: HashMap<u64, Group> = HashMap::new();
    for h in hits {
        let g = pages.entry(h.page).or_insert(Group { page: h.page, score: 0.0, hits: vec![] });
        if g.hits.len() < 4 { g.score += h.score * [1.0, 0.15, 0.07, 0.03][g.hits.len()]; g.hits.push(h); }
    }
    let mut out: Vec<_> = pages.into_values().collect();
    if trusted { for g in &mut out { g.score *= 0.7 + 0.3 * g.hits[0].trust as f32 / 100.0; } }
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.page.cmp(&b.page)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn meaning_alone_must_be_as_close_as_the_word_matches() {
        let hit = || Hit { at: (0, 0), page: 0, part: 0, kind: 3, trust: 50, score: 0.0 };
        // Fifty word matches with meaning 0.02 to 1.0: the weakest tenth sets the floor.
        let mut scored: Vec<(Hit, f32, f32)> = (1..=50).map(|i| (hit(), i as f32, i as f32 / 50.0)).collect();
        scored.push((hit(), 0.0, 0.05));
        assert_eq!(meaning_floor(&scored), 0.1);
        // Only the best word matches count, however many weak ones follow.
        scored.extend((0..500).map(|_| (hit(), 0.001, -0.5)));
        assert_eq!(meaning_floor(&scored), 0.1);
        // With no word match there is no floor to set: such searches find nothing by meaning at all.
        assert_eq!(meaning_floor(&[(hit(), 0.0, 0.9)]), f32::MIN);
    }

    #[test]
    fn neighbours_of_similar_size_merge() {
        let all = |n: &[u32]| n.iter().map(|x| (*x, *x)).collect::<Vec<_>>();
        assert_eq!(choose(&all(&[900; 7])), None);
        assert_eq!(choose(&all(&[900; 8])), Some(0..8));
        assert_eq!(choose(&all(&[90_000, 900, 900, 900, 900, 900, 900, 900, 900])), Some(1..9));
        assert_eq!(choose(&all(&[1_900_000; 9])), None);
        assert_eq!(choose(&[(9_000, 2_000), (5_000, 5_000)]), Some(0..1));
        // Small leftovers do not block larger merges.
        assert_eq!(choose(&all(&[9_000, 9_000, 500, 9_000, 9_000, 9_000, 9_000, 9_000, 9_000, 500])), Some(0..9));
    }
}
