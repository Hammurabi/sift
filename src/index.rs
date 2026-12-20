//! Passage index: words and embedding codes, keyed by page id and position.
//! The text itself lives in the page store.

use crate::{embed::{code, Code, Embedder, Scorer}, html::Passage, words::Words};
use anyhow::{ensure, Context, Result};
use rayon::prelude::*;
use std::{collections::HashMap, path::Path, sync::{Arc, Mutex}};
use tantivy::{
    collector::TopDocs, columnar::Column, directory::MmapDirectory, index::SegmentId, query::{BooleanQuery, BoostQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, TermQuery},
    schema::{Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, FAST, INDEXED},
    store::{Compressor, ZstdCompressor}, DocAddress, Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy,
    Searcher, TantivyDocument, Term,
};

#[derive(Clone, Copy)]
struct Fields { page: Field, part: Field, kind: Field, trust: Field, codes: [Field; 4], title: Field, heading: Field, text: Field }

pub struct Passages { index: Index, reader: IndexReader, f: Fields, filters: Mutex<HashMap<SegmentId, Arc<Vec<u64>>>> }

/// Retrieval modes exist so that quality can be compared, not only assumed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode { Hybrid, Keywords, Filter, Vectors }

#[derive(Debug, Clone)]
pub struct Hit { pub at: DocAddress, pub page: u64, pub part: u64, pub kind: u64, pub trust: u64, pub score: f32 }

const SHORTLIST: usize = 4_000;
const KEYWORDS: usize = 1_000;

impl Passages {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let words = |record| TextOptions::default().set_indexing_options(TextFieldIndexing::default().set_tokenizer("words").set_index_option(record));
        let mut s = Schema::builder();
        s.add_u64_field("page", INDEXED | FAST);
        s.add_u64_field("part", FAST);
        s.add_u64_field("kind", FAST);
        s.add_u64_field("trust", FAST);
        for i in 0..4 { s.add_u64_field(&format!("code{i}"), FAST); }
        s.add_text_field("title", words(IndexRecordOption::WithFreqs));
        s.add_text_field("heading", words(IndexRecordOption::WithFreqs));
        s.add_text_field("text", words(IndexRecordOption::WithFreqsAndPositions));
        let schema = s.build();
        ensure!(!dir.join("meta.json").exists() || Index::open_in_dir(dir)?.schema() == schema, "this folder was made by an earlier 0.27 alpha, choose a new --dir");
        // Nothing is stored here, but tantivy still keeps a few bytes for every passage.
        let settings = IndexSettings { docstore_compression: Compressor::Zstd(ZstdCompressor { compression_level: None }), docstore_blocksize: 32_768, ..Default::default() };
        let index = Index::builder().schema(schema).settings(settings).open_or_create(MmapDirectory::open(dir)?).context("open passage index")?;
        index.tokenizers().register("words", Words::default());
        let schema = index.schema();
        let g = |n: &str| schema.get_field(n);
        let f = Fields { page: g("page")?, part: g("part")?, kind: g("kind")?, trust: g("trust")?, codes: [g("code0")?, g("code1")?, g("code2")?, g("code3")?],
            title: g("title")?, heading: g("heading")?, text: g("text")? };
        let reader = index.reader_builder().reload_policy(ReloadPolicy::OnCommitWithDelay).try_into()?;
        Ok(Self { index, reader, f, filters: Mutex::default() })
    }

    pub fn writer(&self, ram_mb: usize) -> Result<IndexWriter> {
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 4).min((ram_mb / 32).max(1));
        self.index.writer_with_num_threads(threads, ram_mb.clamp(64, 8_000) << 20)
            .context("the index is already open for writing, stop the other SIFT process first")
    }

    /// Replace every passage of a page. The delete also clears leftovers from
    /// a crash that happened before the page table was committed.
    pub fn put(&self, w: &IndexWriter, page: u64, title: &str, trust: u64, passages: &[(Passage, Code)]) -> Result<()> {
        self.remove(w, page);
        for (part, (p, code)) in passages.iter().enumerate() {
            let mut d = TantivyDocument::new();
            d.add_u64(self.f.page, page);
            d.add_u64(self.f.part, part as u64);
            d.add_u64(self.f.kind, p.kind as u64);
            d.add_u64(self.f.trust, trust);
            for (f, c) in self.f.codes.iter().zip(code) { d.add_u64(*f, *c); }
            d.add_text(self.f.title, title);
            d.add_text(self.f.heading, &p.heading);
            d.add_text(self.f.text, &p.text);
            w.add_document(d)?;
        }
        Ok(())
    }

    pub fn remove(&self, w: &IndexWriter, page: u64) { w.delete_term(Term::from_field_u64(self.f.page, page)); }
    pub fn reload(&self) -> Result<()> { self.reader.reload()?; Ok(()) }
    pub fn count(&self) -> u64 { self.reader.searcher().num_docs() }
    pub fn searcher(&self) -> Searcher { self.reader.searcher() }

    fn terms(&self, text: &str) -> Vec<String> {
        use tantivy::tokenizer::{TokenStream, Tokenizer};
        let mut w = Words::default();
        let mut s = w.token_stream(text);
        let mut out = Vec::new();
        while s.advance() { out.push(s.token().text.clone()); }
        out
    }

    fn query(&self, text: &str) -> (Option<BooleanQuery>, bool) {
        let mut parts: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let mut exact = false;
        let quoted = text.matches('"').count() >= 2;
        for (i, piece) in text.split('"').enumerate() {
            let terms = self.terms(piece);
            if quoted && i % 2 == 1 && terms.len() > 1 {
                exact = true;
                parts.push((Occur::Must, Box::new(PhraseQuery::new(terms.iter().map(|t| Term::from_field_text(self.f.text, t)).collect()))));
                continue;
            }
            for t in terms.into_iter().take(64) {
                let one = |f, boost, freq| -> Box<dyn Query> {
                    Box::new(BoostQuery::new(Box::new(TermQuery::new(Term::from_field_text(f, &t), freq)), boost))
                };
                let any = DisjunctionMaxQuery::with_tie_breaker(vec![
                    one(self.f.title, 0.8, IndexRecordOption::WithFreqs), one(self.f.heading, 0.8, IndexRecordOption::WithFreqs),
                    one(self.f.text, 1.0, IndexRecordOption::WithFreqs)], 0.3);
                parts.push((Occur::Should, Box::new(any)));
            }
        }
        ((!parts.is_empty()).then(|| BooleanQuery::new(parts)), exact)
    }

    /// First code word of every passage in a segment, kept in memory.
    fn filter(&self, s: &tantivy::SegmentReader) -> Result<Arc<Vec<u64>>> {
        if let Some(v) = self.filters.lock().unwrap().get(&s.segment_id()) { return Ok(v.clone()); }
        let column = s.fast_fields().u64("code0")?.first_or_default_col(0);
        let mut v = vec![0; s.max_doc() as usize];
        if !v.is_empty() { column.get_range(0, &mut v); }
        let v = Arc::new(v);
        self.filters.lock().unwrap().insert(s.segment_id(), v.clone());
        Ok(v)
    }

    /// The passages whose 64-bit code differs least from the query's.
    fn nearest(&self, s: &Searcher, want: u64, keep: usize) -> Result<Vec<DocAddress>> {
        {
            let live: std::collections::HashSet<_> = s.segment_readers().iter().map(|r| r.segment_id()).collect();
            self.filters.lock().unwrap().retain(|id, _| live.contains(id));
        }
        let mut jobs = Vec::new();
        for (i, r) in s.segment_readers().iter().enumerate() {
            let codes = self.filter(r)?;
            for start in (0..codes.len()).step_by(1 << 20) { jobs.push((i as u32, start, codes.clone())); }
        }
        let alive = |seg: u32, d: usize| s.segment_reader(seg).alive_bitset().is_none_or(|b| b.is_alive(d as u32));
        let part = |j: &(u32, usize, Arc<Vec<u64>>)| j.1..(j.1 + (1 << 20)).min(j.2.len());
        // Count distances first, then collect only those under the cutoff.
        let counts = jobs.par_iter().map(|j| {
            let mut n = [0usize; 65];
            for c in &j.2[part(j)] { n[(c ^ want).count_ones() as usize] += 1; }
            n
        }).reduce(|| [0; 65], |mut a, b| { a.iter_mut().zip(b).for_each(|(x, y)| *x += y); a });
        let (mut total, mut cutoff) = (0, 64);
        for (d, n) in counts.iter().enumerate() { total += n; if total >= keep { cutoff = d as u32; break; } }
        let mut near: Vec<(u32, DocAddress)> = jobs.par_iter().flat_map_iter(|j| {
            part(j).filter_map(|d| { let x = (j.2[d] ^ want).count_ones(); (x <= cutoff && alive(j.0, d)).then(|| (x, DocAddress::new(j.0, d as u32))) }).collect::<Vec<_>>()
        }).collect();
        near.sort_unstable();
        near.truncate(keep);
        Ok(near.into_iter().map(|x| x.1).collect())
    }

    pub fn search(&self, s: &Searcher, model: &Embedder, text: &str, mode: Mode) -> Result<Vec<Hit>> {
        let vector = model.embed(text);
        let usable = vector.iter().any(|x| *x != 0.0);
        let (words, exact) = self.query(text);
        let mut scores: HashMap<DocAddress, f32> = HashMap::new();
        if let (Some(q), true) = (&words, matches!(mode, Mode::Hybrid | Mode::Keywords)) {
            for (v, at) in s.search(q, &TopDocs::with_limit(KEYWORDS).order_by_score())? { scores.insert(at, v); }
        }
        let best = scores.values().copied().fold(0f32, f32::max);
        scores.values_mut().for_each(|v| *v /= best.max(1e-9));
        // Quoted phrases are a requirement, so only exact matches qualify.
        if usable && mode != Mode::Keywords && !exact {
            for at in self.nearest(s, code(&vector)[0], SHORTLIST)? { scores.entry(at).or_insert(0.0); }
        }
        let columns: Vec<([Column<u64>; 4], Column<u64>, Column<u64>, Column<u64>, Column<u64>)> = s.segment_readers().iter().map(|r| {
            let f = r.fast_fields();
            Ok(([f.u64("code0")?, f.u64("code1")?, f.u64("code2")?, f.u64("code3")?], f.u64("page")?, f.u64("part")?, f.u64("kind")?, f.u64("trust")?))
        }).collect::<tantivy::Result<_>>()?;
        let scorer = Scorer::new(&vector);
        let query = code(&vector);
        let mut hits: Vec<Hit> = scores.into_iter().map(|(at, lexical)| {
            let (codes, page, part, kind, trust) = &columns[at.segment_ord as usize];
            let get = |c: &Column<u64>| c.first(at.doc_id).unwrap_or(0);
            let c: Code = [get(&codes[0]), get(&codes[1]), get(&codes[2]), get(&codes[3])];
            let meaning = scorer.score(&c);
            let score = match mode {
                Mode::Keywords => lexical,
                Mode::Filter => 1.0 - (c[0] ^ query[0]).count_ones() as f32 / 64.0,
                Mode::Vectors => meaning,
                Mode::Hybrid => WORDS * lexical + (1.0 - WORDS) * meaning.max(0.0),
            };
            Hit { at, page: get(page), part: get(part), kind: get(kind), trust: get(trust), score }
        }).collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.at.cmp(&b.at)));
        Ok(hits)
    }
}

/// Share of the hybrid score that comes from matching words.
pub const WORDS: f32 = 0.5;

/// Passages of one page, best first, with the page's combined score.
pub struct Group { pub page: u64, pub score: f32, pub hits: Vec<Hit> }

/// A page scores by its best passage, plus a shrinking share of the next ones.
pub fn group(hits: Vec<Hit>, trusted: bool) -> Vec<Group> {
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
