//! Build the literal score columns for a bounded Balanced publication.
//! The tape is local to this build. Tokenize each field once, then remap
//! the codes to a smaller alphabet. A zero always interrupts adjacency.
use crate::{language15, store::Document, tokenize};
use anyhow::{ensure, Result};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, hash_map::RandomState};
use std::hash::BuildHasher;

type Rows = Vec<(u32, u32)>;
type Columns = BTreeMap<String, Rows>;
type Gram = [u16; 3]; // [0, b, c] or [a, b, c]
const MAX_TERMS: usize = 21_504;
const MAX_TOKENS: usize = 40_000_000;
const MAX_WORDS: usize = 2_000_000;
const MAX_CANDIDATES: usize = 1_700_000;
const HEAD: usize = 6_144;
const ARABIC: usize = 12_288;
const PHRASES: usize = 1_536;
const WEIGHTS: [u32; 3] = [5, 25, 2];

// A block per field lets us discard the original source immediately.
// Codes 0..127 cost one byte, the next 16K two, and the remaining codes
// three. Bounds on vocabulary size keep every block independently readable.
#[derive(Default)]
struct Tape {
    fields: Vec<Box<[u8]>>,
    count: usize,
    lengths: Vec<u32>,
    visible: Vec<usize>,
    shown: Vec<[usize;2]>,
}

fn put_code(buf: &mut Vec<u8>, mut code: u32) {
    debug_assert!(code <= MAX_WORDS as u32);
    while code >= 128 {
        buf.push((code as u8) | 128);
        code >>= 7;
    }
    buf.push(code as u8);
}

fn codes(mut data: &[u8]) -> impl Iterator<Item=u32> + '_ {
    std::iter::from_fn(move || {
        let first = *data.first()?;
        data = &data[1..];
        if first < 128 {return Some(u32::from(first));}
        let second = data[0];
        data = &data[1..];
        let lo = u32::from(first & 127) | (u32::from(second & 127) << 7);
        if second < 128 {return Some(lo);}
        let third = data[0];
        data = &data[1..];
        Some(lo | (u32::from(third) << 14))
    })
}

// Intern bytes, not individual String allocations. Only a 32-bit
// ordinal occupies each slot. A random hash picks the initial probe,
// and a full byte comparison resolves collisions. Slots may move on
// growth, but codes always follow insertion order and never move.
struct Pool {
    bytes: String,
    offsets: Vec<u32>,
    slots: Vec<u32>,
    hash: RandomState,
}

impl Default for Pool {
    fn default() -> Self {
        Self {bytes:String::new(),offsets:vec![0],slots:vec![0;64],hash:RandomState::new()}
    }
}

impl Pool {
    fn text(&self, code:u32) -> &str {
        let i=code as usize;
        &self.bytes[self.offsets[i-1] as usize..self.offsets[i] as usize]
    }

    fn slot(&self, word:&str) -> usize {
        let mask=self.slots.len()-1;
        let mut i=self.hash.hash_one(word) as usize & mask;
        while self.slots[i]!=0 && self.text(self.slots[i])!=word {
            i=(i+1)&mask;
        }
        i
    }

    fn get(&self, word:&str) -> Option<u32> {
        let code=self.slots[self.slot(word)];
        (code!=0).then_some(code)
    }

    fn intern(&mut self, word:&str) -> Result<u32> {
        let mut i=self.slot(word);
        if self.slots[i]!=0 {return Ok(self.slots[i]);}
        let next=self.offsets.len();
        ensure!(next<=MAX_WORDS && self.bytes.len()+word.len()<=96<<20,
                "split Atlas vocabulary");
        if next*3>self.slots.len()*2 {
            self.slots=vec![0;2*self.slots.len()];
            for code in 1..next as u32 {
                let j=self.slot(self.text(code));
                self.slots[j]=code;
            }
            i=self.slot(word);
        }
        self.bytes.push_str(word);
        self.offsets.push(self.bytes.len() as u32);
        self.slots[i]=next as u32;
        Ok(next as u32)
    }
}

#[derive(Clone,Copy)]
struct Word<'a> {
    text: &'a str,
    df: u32,
    code: u32,
}

pub(crate) fn digest(text: &str) -> [u8;32] {
    let mut hash = blake3::Hasher::new();
    for word in text.split_whitespace() {
        hash.update(word.as_bytes());
        hash.update(&[0]);
    }
    *hash.finalize().as_bytes()
}

// A streaming source is verified while the entire body is still in
// hand. Keep only the original tier and its compressed evidence. Decode
// each lead once, after selection, when cutting the final witness spans.
#[derive(Default)]
pub(crate) struct Capture {
    vocabulary: Vocabulary,
    documents: Vec<Document>,
    leads: Vec<Box<[u8]>>,
    hashes: Vec<[u8;32]>,
}

impl Capture {
    pub(crate) fn push(&mut self,mut d:Document,expected:[u8;32]) -> Result<()> {
        ensure!(digest(&d.text)==expected, "draft body identity mismatch");
        self.vocabulary.push(&d)?;
        let (tier,lead)=crate::atlas16::retained(&d);
        self.leads.push(crate::store::pack(lead)?.into_boxed_slice());
        d.text=String::new();
        d.tier=tier.to_owned();
        self.documents.push(d);
        self.hashes.push(expected);
        Ok(())
    }

    pub(crate) fn finish(self, expected:&[[u8;32]]) ->
        Result<(Vec<Document>,Vec<Box<[u8]>>,Projection)> {
        ensure!(self.hashes==expected,"streaming draft identity mismatch");
        let projected=self.vocabulary.finish()?;
        Ok((self.documents,self.leads,projected))
    }
}

pub(crate) type Edge = (u16,u16,u32);
pub(crate) type Projection = (Vec<u32>,Columns,Vec<bool>,Vec<Vec<Edge>>);

// The page alphabet consists solely of measured ordinary columns containing
// this row. Its order is independent of page IDs, shard boundaries and masks.
pub(crate) fn eligible(key:&str)->bool {
    key.len()>=4 && !key.starts_with([':', '^']) && key.chars().all(char::is_alphabetic)
}

#[path="neighbors24.rs"]
mod neighbors;

// Incremental document frequency, shared by delta and bootstrap builds.
// Positions are stable across appends. A single last-seen ordinal handles
// repeated tokens, including repeats across fields of the same document.
#[derive(Default)]
struct Vocabulary {
    ids: Pool,
    stats: Vec<(u32,u32)>,
    tape: Tape,
}

impl Vocabulary {
    fn push(&mut self, d: &Document) -> Result<()> {
        let tape = &mut self.tape;
        let i = tape.lengths.len();
        ensure!(i < 32_768, "split Atlas publication");
        let start = tape.count;
        for (f,field) in [&d.text, &d.title, &d.url].into_iter().enumerate() {
            let words = tokenize::stream_words(field)?;
            if f==0 {
                let (_,lead)=crate::atlas16::retained(d);
                let covered=if lead.is_empty() {0} else if lead.len()==d.text.len() {words.len()}
                    else {tokenize::stream_words(lead)?.len().min(words.len())};
                tape.visible.push(covered);
                let mut shown=[covered;2];
                for (i,count) in shown.iter_mut().enumerate() {
                    let mut end=display_limit(lead,i!=0);
                    if end<lead.len() {
                        while !lead.is_char_boundary(end) {end-=1;}
                        *count=tokenize::stream_words(&lead[..end])?.len()
                            .saturating_sub(1).min(covered);
                    }
                }
                tape.shown.push(shown);
            }
            ensure!(tape.count+words.len() <= MAX_TOKENS, "split Atlas token tape");
            tape.count += words.len();
            let mut field = Vec::with_capacity(words.len()*2);
            for w in words {
                if w.is_empty() || w.len() > 128 {
                    field.push(0);
                    continue;
                }
                let code=self.ids.intern(&w)?;
                if code as usize>self.stats.len() {self.stats.push((0,0));}
                let (last,df) = &mut self.stats[code as usize-1];
                if *last != i as u32 + 1 {
                    *df += 1;
                    *last = i as u32 + 1;
                }
                put_code(&mut field,code);
            }
            tape.fields.push(field.into_boxed_slice());
        }
        let length = tape.count-start;
        ensure!(length > 0, "empty Atlas document");
        tape.lengths.push(length as u32);
        Ok(())
    }

    fn finish(self) -> Result<Projection> {
        let Self {ids,stats,tape,..}=self;
        ensure!(!tape.lengths.is_empty(), "invalid Atlas vocabulary extent");
        let words=stats.into_iter().enumerate().map(|(i,(_,df))| {
            let code=i as u32+1;
            Word {text:ids.text(code),df,code}
        }).collect();
        project(tape,words,&ids)
    }
}

fn arabic(s: &str) -> bool {
    s.chars().all(char::is_alphabetic) &&
        s.chars().any(|c| matches!(c as u32,
            0x0600..=0x06ff | 0x0750..=0x077f | 0x0870..=0x08ff |
            0xfb50..=0xfdff | 0xfe70..=0xfeff))
}

// The global head is independent of the script reserves. The bilingual
// reserve follows Atlas Focus. Use the existing square-root apportionment
// for the other scripts and return any spare seats to the global ranking.
fn alphabet<'a>(vocab: &[Word<'a>]) -> Vec<Word<'a>> {
    // Partition borrowed handles, then copy only the admitted labels.
    let mut words = vocab.iter().collect::<Vec<_>>();
    if words.len() <= MAX_TERMS {
        // The small-delta absence certificate relies on keeping *all*
        // nonempty tokenizer outputs of at most 128 bytes in this case.
        words.sort_unstable_by(|a,b| a.text.cmp(b.text));
        return words.into_iter().cloned().collect();
    }
    let priority = |w: &Word| w.df * if w.text.chars().all(char::is_alphabetic) {4} else {1};
    let order = |a:&Word,b:&Word| priority(b).cmp(&priority(a))
        .then(b.df.cmp(&a.df)).then(a.text.cmp(b.text));
    words.select_nth_unstable_by(HEAD,|a,b|order(a,b));
    let mut rest = words.split_off(HEAD);
    let mut rtl = rest.iter().filter(|w| arabic(w.text)).collect::<Vec<_>>();
    rtl.sort_unstable_by(|a,b| b.df.cmp(&a.df)
        .then(a.text.len().cmp(&b.text.len())).then(a.text.cmp(b.text)));
    let mut selected = vec![false; words.len()+rest.len()+1];
    let reserved = rtl.len().min(ARABIC);
    for w in rtl.into_iter().take(reserved) {selected[w.code as usize] = true;}
    let mut scripts = rest.iter().filter(|w| !selected[w.code as usize]
        && !w.text.is_ascii() && w.text.chars().all(char::is_alphabetic))
        .map(|w| (w.text.to_owned(),w.df as u64)).collect::<Vec<_>>();
    language15::select(&mut scripts,MAX_TERMS-HEAD-reserved);
    let scripts = scripts.into_iter().map(|(s,_)| s).collect::<std::collections::HashSet<_>>();
    // Partition with a total tie-break so hash table iteration cannot
    // change the final vocabulary, even when many words have the same DF.
    let seats = MAX_TERMS-HEAD;
    rest.select_nth_unstable_by(seats, |a,b| {
        let admitted = |w:&Word| selected[w.code as usize] || scripts.contains(w.text);
        admitted(b).cmp(&admitted(a)).then_with(||order(a,b))
    });
    words.extend(rest.into_iter().take(seats));
    words.sort_unstable_by(|a,b| a.text.cmp(b.text));
    words.into_iter().cloned().collect()
}

fn append(rows: &mut Rows, doc: u32, weight: u32) {
    if let Some((_,w)) = rows.last_mut().filter(|(d,_)| *d==doc) { *w+=weight; }
    else { rows.push((doc,weight)); }
}

fn grams(field: &[u8], mut emit: impl FnMut(Gram)) {
    let (mut a,mut b) = (0,0);
    for code in codes(field) {
        let c = code as u16;
        if b!=0 && c!=0 {
            emit([0,b,c]);
            if a!=0 {emit([a,b,c]);}
        }
        a=b;
        b=c;
    }
}

#[path = "gram20.rs"]
mod gram20;

// Candidate estimation can affect selection only. Retained phrase
// frequencies are recomputed from all occurrences, including overlaps.
fn phrases(tape:&Tape, words:&[Word]) -> HashMap<Gram,Rows> {
    let mut counts=gram20::Counts::new(tape.count);
    let mut events = Vec::new();
    for fields in tape.fields.chunks_exact(3) {
        events.clear();
        for field in fields {
            grams(field, |g| events.push(gram20::key(g)));
        }
        events.sort_unstable();
        events.dedup();
        for &g in &events {counts.vote(g);}
    }
    drop(events);
    let small = tape.count <= 65_535;
    let limit = if small {32_768} else {PHRASES};
    let n=tape.lengths.len() as u64;
    let df=|k:u16| words[k as usize-1].df as u64;
    let mut content = vec![false];
    content.extend(words.iter().map(|w| w.text.chars().nth(2).is_some()));
    // Bound the selection workspace by k, independent of the number of
    // observed grams. The tie break is total, so each cut is lossless.
    let mut order=Vec::with_capacity(2*limit);
    for (gram @ [a,b,c],support) in counts.entries() {
        // Ratio to expected independent document support, clipped to
        // eight bits of log-lift. Square-root support limits the fraction
        // of the byte budget spent on very frequent grammatical phrases.
        let lift=if a==0 {support as u64*n/(df(b)*df(c))}
                 else {support as u64*n*n/(df(a)*df(b)*df(c))};
        let joint=gram.iter().filter(|&&k|content[k as usize]).count()>=2;
        let gain=(4+lift.max(1).ilog2().min(8)) * if joint {4} else {1};
        let value=support.isqrt()*gain * if a==0 {2} else {1};
        order.push((Reverse(value),Reverse(support),gram));
        if order.len()==2*limit {
            order.select_nth_unstable(limit);
            order.truncate(limit);
        }
    }
    if order.len()>limit {
        order.select_nth_unstable(limit);
        order.truncate(limit);
    }
    order.into_iter().map(|(_,_,gram)| (gram,Vec::new())).collect()
}

// Allocate the supplementary dictionary to language in salient passages.
// For each frequent topic, find the most saturated rows without using
// queries or judged examples. Scale BM25's length penalty by a constant.
fn salient(tape:&Tape,vocab:&[Word],head:&[u32])->(Vec<Vec<u32>>,Vec<Vec<u32>>) {
    let n=tape.lengths.len();
    let mut anchors=vec![0u32;vocab.len()+1];
    let mut lists=vec![(0u32,Rows::new())];
    for w in vocab {
        let k=w.code as usize;
        if head[k]!=0 && w.df as usize >= (n/512).max(16)
            && w.text.chars().nth(2).is_some() && w.text.chars().all(char::is_alphabetic) {
            anchors[k]=lists.len() as u32;
            lists.push((w.code,Rows::new()));
        }
    }
    let avg=tape.count as u64/n as u64;
    let norm=|id:u32|avg+3*tape.lengths[id as usize] as u64;
    let leaders=|rows:&mut Rows| {
        if rows.len()>16 {
            rows.select_nth_unstable_by(16,|&(a,x),&(b,y)|
                (u64::from(y)*norm(a)).cmp(&(u64::from(x)*norm(b))).then(a.cmp(&b)));
            rows.truncate(16);
        }
    };
    for (f,field) in tape.fields.iter().enumerate() {
        let doc=(f/3) as u32;
        for word in codes(field) {
            let slot=anchors[word as usize] as usize;
            if slot==0 {continue;}
            let rows=&mut lists[slot].1;
            // Cut only between documents, after all three fields have
            // contributed. Any row below rank 16 can never return.
            if rows.len()==32 && rows[31].0!=doc {leaders(rows);}
            append(rows,doc,WEIGHTS[f%3]);
        }
    }
    let mut chosen=vec![vec![];n];
    let mut secondary=vec![vec![];n];
    for (code,mut rows) in lists {
        if code==0 {continue;}
        leaders(&mut rows);
        let target=if vocab[code as usize-1].df as usize >= (n/100).max(16) {
            &mut chosen
        } else {&mut secondary};
        for (i,_) in rows {target[i as usize].push(code);}
    }
    for row in chosen.iter_mut().chain(secondary.iter_mut()) {row.sort_unstable();}
    (chosen,secondary)
}

// Include the opening snippet even if a title or URL supplied the score.
// Allow context at both ends of a term and a small clipping-boundary halo.
fn windows(tokens:&[u32],visible:usize,words:&[u32],mut emit:impl FnMut(&[u32])) {
    if words.is_empty() {return;}
    let cap=(visible+2).max(48).min(tokens.len());
    emit(&tokens[..cap.min(64)]);
    for &word in words {
        if let Some(i)=tokens[..cap].iter().position(|&w|w==word) {
            let lo=i.saturating_sub(24).min(cap.saturating_sub(64));
            emit(&tokens[lo..(lo+72).min(cap)]);
        }
    }
}

// A word or adjacent pair whose occurrences are all visible can be
// answered from the document frame. Spend the supplement where an exposed
// lexical feature has support outside that frame. No query log is needed.
fn bridges(tape:&Tape,vocab:&[Word],pool:&Pool,head:&[u32],chosen:&[Vec<u32>],
           secondary:&[Vec<u32>],shown:&[usize])->Columns {
    let n=vocab.len()+1;
    let mut info=vec![0u8;n];
    for w in vocab {
        let i=w.code as usize;
        if w.text.chars().all(char::is_alphabetic) {
            info[i]=w.text.chars().count() as u8;
        }
    }
    // Source snippets can begin or end inside a compound. If a
    // boundary fragment is itself a vocabulary word, count only the
    // *standalone* occurrences, never the fragment as a match.
    let fragment=|text:&str|pool.get(text).filter(|&v|info[v as usize]>=5);
    let mut fragments=HashMap::<u32,(Vec<u32>,Vec<u32>)>::new();
    let mut presence=vec![0u8;n];
    #[derive(Default)]
    struct Support {
        flags: u8,
        last: u32,
        df: u32,
    }
    let mut pairs=HashMap::<[u32;2],Support>::new();
    let mut seen=vec![false;n];
    let mut tokens=Vec::new();
    for (f,field) in tape.fields.iter().enumerate() {
        if f%3==0 {
            tokens.clear();
            tokens.extend(codes(field));
            let visible=tape.visible[f/3];
            for &k in &tokens[shown[f/3]..] {presence[k as usize]|=2;}
            // A pair exposed in any source passage can also occur in
            // the discarded suffix of a different document. Keep flags
            // separate for topic neighborhoods and the wider vocabulary.
            for pair in tokens[..visible].windows(2) {
                if info[pair[0] as usize]>=5 && info[pair[1] as usize]>=5 && pairs.len()<850_000 {
                    if head[pair[0] as usize]==0 || head[pair[1] as usize]==0 {continue;}
                    let flag=4;
                    pairs.entry([pair[0],pair[1]]).or_default().flags|=flag;
                }
            }
            windows(&tokens,visible,&chosen[f/3],|slice|{
                let mut last=0;
                for &word in slice {
                    let k=word as usize;
                    presence[k]|=1;
                    if info[k]>5 && info[k]<=32 && !seen[k] {
                        seen[k]=true;
                        let mut parts=(vec![],vec![]);
                        let label=pool.text(word);
                        for (i,_) in label.char_indices().skip(1) {
                            if let Some(v)=fragment(&label[..i]) {
                                presence[v as usize]|=1;
                                parts.0.push(v);
                            }
                            if let Some(v)=fragment(&label[i..]) {
                                presence[v as usize]|=1;
                                parts.1.push(v);
                            }
                        }
                        if !parts.0.is_empty() || !parts.1.is_empty() {
                            fragments.insert(word,parts);
                        }
                    }
                    if info[k]>=5 && info[last]>=5 && pairs.len()<1_000_000 {
                        pairs.entry([last as u32,word]).or_default().flags|=2;
                        if let Some((prefixes,_))=fragments.get(&word) {
                            for &v in prefixes {pairs.entry([last as u32,v]).or_default().flags|=2;}
                        }
                        if let Some((_,suffixes))=fragments.get(&(last as u32)) {
                            for &v in suffixes {pairs.entry([v,word]).or_default().flags|=2;}
                        }
                    }
                    last=k;
                }
            });
        }
    }
    drop(fragments);
    // Keep medium-frequency topics separate. They may contribute a
    // missing adjacency, but must never displace a primary witness, word
    // or pair. A cell is nominated only where a display cut hides it.
    // The following support pass verifies the entire corpus, including
    // the opposite side of the display cut and both non-body fields.
    const EXTRA:u8=16;
    const NEAR:u8=32;
    let capacity=(pairs.len()+tape.lengths.len()*6).min(1_100_000);
    seen.fill(false);
    let mut next=Vec::<usize>::new();
    for (doc,topics) in secondary.iter().enumerate() {
        if topics.is_empty() || shown[doc]>=tape.visible[doc] {continue;}
        tokens.clear();
        tokens.extend(codes(&tape.fields[doc*3]).take(tape.visible[doc]));
        next.clear();
        for &t in topics {seen[t as usize]=true;}
        for (i,&word) in tokens.iter().enumerate() {
            if std::mem::take(&mut seen[word as usize]) {next.push(i);}
        }
        for &t in topics {seen[t as usize]=false;}
        let mut left=0;
        for i in shown[doc].max(1)..tokens.len() {
            while left+1<next.len() && next[left+1].abs_diff(i)<next[left].abs_diff(i) {left+=1;}
            let Some(&center)=next.get(left) else {break;};
            if center.abs_diff(i)>24 {continue;}
            let a=tokens[i-1];
            let b=tokens[i];
            if info[a as usize]<5 || info[b as usize]<5 {continue;}
            let near=if center.abs_diff(i)<=6 {NEAR} else {0};
            if pairs.len()<capacity {
                pairs.entry([a,b]).or_default().flags |= EXTRA | near;
            } else if let Some(s)=pairs.get_mut(&[a,b]) {s.flags |= EXTRA | near;}
        }
    }
    drop(tokens);
    drop(next);
    drop(seen);
    // Retain one support counter per distinct pair. Materializing all
    // postings here would allocate a separate vector even for each
    // singleton. Replay only the winning pairs after the global cutoff.
    for (f,field) in tape.fields.iter().enumerate() {
        let doc=(f/3) as u32+1;
        let mut last=0u32;
        for (i,word) in codes(field).enumerate() {
            if info[last as usize]>=4 && info[word as usize]>=4 {
                if let Some(s)=pairs.get_mut(&[last,word]) {
                    if f%3==0 && i>=shown[f/3] {s.flags|=1;}
                    if f%3==0 && i>=tape.visible[f/3] {s.flags|=8;}
                    if s.last!=doc {s.last=doc; s.df+=1;}
                }
            }
            last=word;
        }
    }
    // A word is worth a column here if it is both visible and missing
    // elsewhere. Retain uncommon long content words across scripts.
    let mut frequency=vec![0u32;n];
    for w in vocab {frequency[w.code as usize]=w.df;}
    let mut singles=(1..n).filter(|&i|head[i]==0 && presence[i]==3 && info[i]>=9)
        .map(|i|i as u32).collect::<Vec<_>>();
    drop(presence);
    let limit=(tape.lengths.len()*7/2).clamp(16_384,96_000);
    if singles.len()>limit {
        singles.select_nth_unstable_by_key(limit,|&id|
            (Reverse(frequency[id as usize]),Reverse(info[id as usize]),id));
        singles.truncate(limit);
    }
    let limit=(tape.lengths.len()*3).clamp(16_384,96_000);
    let mut choices=Vec::with_capacity(2*limit);
    let mut bonus=Vec::new();
    let mut remaining=5*tape.lengths.len();
    // At most `limit` candidates can already belong to the base set.
    // Every new key costs at least six, so bound the additional sort.
    let bonus_limit=limit+remaining/6;
    for (pair @ [a,b],support) in pairs {
        let flag=support.flags;
        if flag&1==0 {continue;}
        let outside=flag&8!=0;
        let local=flag&2!=0;
        if flag&EXTRA!=0 && support.df<16 {
            // Charge vocabulary references, weighted postings and likely
            // cross-range duplication. This is a selection estimate only.
            // Publication charges the complete resulting encoded file.
            let refs=head[a as usize]!=0 && head[b as usize]!=0;
            let key=if refs {4} else {pool.text(a).len()+pool.text(b).len()+2};
            let df=support.df as usize;
            let cost=key*df.min(5)+df*2;
            let gain=(1+df.min(4))*if flag&NEAR!=0 {3} else {1};
            bonus.push((Reverse(gain*1024/cost),pair,cost));
            if bonus.len()==bonus_limit*2 {
                bonus.select_nth_unstable(bonus_limit);
                bonus.truncate(bonus_limit);
            }
        }
        if flag&(2|4)==0 {continue;}
        // Favor rare collocations of independently popular words. A
        // repeated collocation with unseen occurrences gets first claim.
        let product=u64::from(frequency[a as usize])*u64::from(frequency[b as usize]);
        let shortest=info[a as usize].min(info[b as usize]);
        let longest=info[a as usize].max(info[b as usize]);
        let gain=product/u64::from(support.df);
        let class=if support.df>=8 && outside {6}
            else if support.df>1 && (outside || local) {4}
            else if local && shortest>=7 && longest>=9 {3}
            else if outside || local {2} else {1};
        choices.push((Reverse(class),Reverse(gain),pair));
        if choices.len()==2*limit {
            choices.select_nth_unstable(limit);
            choices.truncate(limit);
        }
    }
    if choices.len()>limit {
        choices.select_nth_unstable(limit);
        choices.truncate(limit);
    }
    let mut singles=singles.into_iter()
        .map(|id|(id,Rows::with_capacity(frequency[id as usize] as usize))).collect::<HashMap<_,_>>();
    drop(frequency);
    let mut pairs=choices.into_iter().map(|(_,_,key)|(key,Rows::new())).collect::<HashMap<_,_>>();
    // A total ordering makes the byte cut independent of hash seeding.
    bonus.sort_unstable();
    for (_,key,cost) in bonus {
        if remaining<6 {break;}
        if cost<=remaining {
            if let std::collections::hash_map::Entry::Vacant(slot)=pairs.entry(key) {
                slot.insert(Rows::new());
                remaining-=cost;
            }
        }
    }
    for (f,field) in tape.fields.iter().enumerate() {
        let (doc,w)=((f/3) as u32,WEIGHTS[f%3]);
        let mut last=0u32;
        for word in codes(field) {
            if let Some(rows)=singles.get_mut(&word) {append(rows,doc,w);}
            if info[last as usize]>=4 && info[word as usize]>=4 {
                if let Some(rows)=pairs.get_mut(&[last,word]) {append(rows,doc,w);}
            }
            last=word;
        }
    }
    let mut out=Columns::new();
    for (word,rows) in singles {out.insert(pool.text(word).to_owned(),rows);}
    for ([a,b],rows) in pairs {
        out.insert(format!("^{} {}",pool.text(a),pool.text(b)),rows);
    }
    out
}

// Compare byte costs, leaving room for scripts that need more
// UTF-8 bytes per character. The evidence selector adds disjoint ranges.
pub(crate) fn display_limit(text:&str,topical:bool)->usize {
    let sample=&text.as_bytes()[..text.len().min(384)];
    if sample.iter().filter(|c|!c.is_ascii()).count()*6>sample.len() {return text.len();}
    if topical {512} else {128}
}

pub(crate) fn columns(docs:&[Document]) -> Result<Projection> {
    let mut vocab=Vocabulary::default();
    for d in docs {vocab.push(d)?;}
    vocab.finish()
}

fn project(mut tape:Tape,words:Vec<Word>,pool:&Pool) -> Result<Projection> {
    ensure!(!words.is_empty(),"no indexable Atlas terms");
    let mut map=vec![0u32;words.len()+1];
    let (words,all)=if tape.count<=65_535 {
        let mut words=words;
        words.sort_unstable_by(|a,b|a.text.cmp(b.text));
        (words,None)
    } else {(alphabet(&words),Some(words))};
    for (i,w) in words.iter().enumerate() {map[w.code as usize]=(i+1) as u32;}
    let (chosen,secondary)=all.as_ref().map(|v|salient(&tape,v,&map)).unwrap_or_default();
    // Reserve longer previews for documents that are leaders of
    // multiple topics. Keep a short lead on the remaining pages.
    let salient=chosen.iter().map(|a|a.len()>=3).collect::<Vec<_>>();
    let shown=salient.iter().zip(&tape.shown)
        .map(|(&strong,counts)|counts[usize::from(strong)]).collect::<Vec<_>>();
    let mut out=all.as_ref().map(|v|bridges(&tape,v,pool,&map,&chosen,&secondary,&shown)).unwrap_or_default();

    let adjacent=if all.is_some() && tape.lengths.len()>=512 {
        neighbors::measure(&tape,&words,&out,pool,&shown)?
    } else {Vec::new()};
    drop(all);
    ensure!(out.len()<=380_000,"split Atlas projected vocabulary");
    // Project one field at a time. Even exact deltas fit u16 because
    // the complete-vocabulary path only accepts <= 65,535 tokens.
    ensure!(words.len()<=u16::MAX as usize, "split Atlas projected alphabet");
    for field in &mut tape.fields {
        let mut projected=Vec::with_capacity(field.len());
        for code in codes(field) {put_code(&mut projected,map[code as usize]);}
        *field=projected.into_boxed_slice();
    }
    drop(map);
    let mut phrases=phrases(&tape,&words);
    let mut lists=words.iter().map(|w|Rows::with_capacity(w.df as usize)).collect::<Vec<_>>();
    for (i,field) in tape.fields.iter().enumerate() {
        let weight=WEIGHTS[i%3];
        let doc=(i/3) as u32;
        for k in codes(field) {
            if k!=0 {append(&mut lists[k as usize-1],doc,weight);}
        }
        grams(field,|g| {
            if let Some(rows)=phrases.get_mut(&g) {append(rows,doc,weight);}
        });
    }
    drop(tape.fields);
    for (g,rows) in phrases {
        let mut key=String::from("^");
        for k in g {
            if k==0 {continue;}
            if key.len()!=1 {key.push(' ');}
            key.push_str(words[k as usize-1].text);
        }
        out.insert(key,rows);
    }
    // Readers reconstruct field-only lists from titles and URLs. The
    // ordinary columns above already include their exact scoring weights.
    for (w,rows) in words.into_iter().zip(lists) {
        ensure!(rows.len()==w.df as usize,"invalid Atlas word support");
        // Very short Latin tokens and pure counters can be reconstructed
        // from the retained display as partial matches. They still occupy
        // positions in the phrase tape, including in three-word literals.
        if !salient.is_empty() && w.text.is_ascii() &&
            (w.text.len()<3 || w.text.bytes().all(|c|c.is_ascii_digit())) {continue;}
        out.insert(w.text.to_owned(),rows);
    }
    Ok((tape.lengths,out,salient,adjacent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_preserves_unicode_labels_and_ordinals() -> Result<()> {
        let mut pool=Pool::default();
        for i in 1..=10_000 {
            assert_eq!(pool.intern(&format!("مدار{i}"))?,i);
        }
        for i in (1..=10_000).rev() {
            let label=format!("مدار{i}");
            assert_eq!(pool.intern(&label)?,i);
            assert_eq!(pool.get(&label),Some(i));
            assert_eq!(pool.text(i),label);
        }
        assert_eq!(pool.get("مدار"),None);
        Ok(())
    }

    #[test]
    fn tape_codes_preserve_field_breaks_and_all_widths() {
        let input=[0,1,127,128,16_383,16_384,65_535,65_536,MAX_WORDS as u32];
        let mut bytes=Vec::new();
        for code in input {put_code(&mut bytes,code);}
        assert_eq!(bytes.len(),3+4+12);
        assert_eq!(codes(&bytes).collect::<Vec<_>>(),input);
        let mut found=Vec::new();
        grams(&bytes[..10],|gram|found.push(gram));
        assert_eq!(found.last(),Some(&[128,16_383,16_384]));
        assert!(!found.contains(&[0,0,1]));
    }

    #[test]
    fn topic_cutoff_waits_for_title_and_url_scores() -> Result<()> {
        let mut vocab=Vocabulary::default();
        for i in 0..80 {
            let mut d=Document {text:"orbit".into(),..Document::default()};
            if i>=64 {d.title="orbit".into();}
            vocab.push(&d)?;
        }
        let words=[Word {text:"orbit",code:1,df:80}];
        let (chosen,secondary)=salient(&vocab.tape,&words,&[0,1]);
        assert!(secondary.iter().all(Vec::is_empty));
        assert!(chosen[..64].iter().all(Vec::is_empty));
        assert!(chosen[64..].iter().all(|v|v.as_slice()==[1]));
        Ok(())
    }

    #[test]
    fn hidden_pairs_replay_all_fields_and_preserve_primary_choices() -> Result<()> {
        let mut v=Vocabulary::default();
        v.push(&Document {
            text:"orbit forest forest forest".into(),
            title:"forest forest".into(),
            url:"forest forest".into(),
            ..Document::default()
        })?;
        v.push(&Document {text:"forest forest".into(),..Document::default()})?;
        for _ in 2..40 {v.push(&Document {text:"orbit".into(),..Document::default()})?;}
        let vocab=[Word {code:1,df:39,text:"orbit"},Word {code:2,df:2,text:"forest"}];
        let primary=vec![Vec::<u32>::new();40];
        let mut secondary=primary.clone();
        let map=[0,1,0];
        let shown=[1;40];
        let base=bridges(&v.tape,&vocab,&v.ids,&map,&primary,&secondary,&shown);
        assert!(!base.contains_key("^forest forest"));
        secondary[0].push(1);
        let extended=bridges(&v.tape,&vocab,&v.ids,&map,&primary,&secondary,&shown);
        assert_eq!(extended["^forest forest"],[(0,37),(1,5)]);
        assert!(!extended.contains_key("^forest orbit"));
        for (key,rows) in base {assert_eq!(extended[&key],rows);}
        Ok(())
    }

    #[test]
    fn projected_pair_replay_counts_weighted_overlaps() -> Result<()> {
        let docs=[Document {
            text:"primary primary science ".repeat(22_000),
            title:"primary primary".into(),url:"primary science".into(),
            ..Document::default()
        }];
        let (lens,cols,salient,_)=columns(&docs)?;
        assert_eq!(lens,[66_004]);
        assert_eq!(salient,[false]);
        assert_eq!(cols["primary"],[(0,220_052)]);
        assert_eq!(cols["^primary primary"],[(0,110_025)]);
        assert_eq!(cols["^primary science"],[(0,110_002)]);
        assert_eq!(cols["^primary primary science"],[(0,110_000)]);
        Ok(())
    }

    #[test]
    fn small_delta_counts_overlaps_and_stops_at_boundaries() -> Result<()> {
        let docs = [
            Document {
                text: format!("orbit orbit orbit {} north", "x".repeat(129)),
                title: "east orbit".into(),
                url: "orbit east 2024".into(),
                ..Document::default()
            },
            Document {
                text: "مدار orbit".into(),
                ..Document::default()
            },
        ];
        let (lens, cols, _, _) = columns(&docs)?;
        assert_eq!(lens, [10, 2]);
        assert_eq!(cols["orbit"], [(0, 42), (1, 5)]);
        assert_eq!(cols["مدار"], [(1, 5)]);
        assert_eq!(cols["2024"], [(0, 2)]);
        assert_eq!(cols["^orbit orbit"], [(0, 10)]);
        assert_eq!(cols["^orbit orbit orbit"], [(0, 5)]);
        assert!(!cols.contains_key("^orbit north"));
        assert!(!cols.contains_key("^north east"));
        assert!(!cols.keys().any(|k| k.starts_with(':')));
        Ok(())
    }

    #[test]
    fn script_reserve_survives_a_saturated_head() {
        let labels=(1..=MAX_TERMS).map(|i|format!("term{i}")).collect::<Vec<_>>();
        let mut words=labels.iter().enumerate().map(|(i,text)| Word {
            text, df:12, code:i as u32+1,
        }).collect::<Vec<_>>();
        words.push(Word {text: "مدار", df: 1, code: MAX_TERMS as u32 + 1});
        let retained = alphabet(&words);
        assert_eq!(retained.len(), MAX_TERMS);
        assert!(retained.iter().any(|w| w.text == "مدار"));
    }
}
