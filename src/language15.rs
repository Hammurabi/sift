//! Language-aware slot allocation and explicitly requested lexical expansion.
//! Keep the index's unicode61 keys intact. Additional spellings are query
//! alternatives and never imply that the original text was present.
use crate::tokenize;
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

const TERMS: usize = 16_384;
const ALTERNATIVES: usize = 6;
const MAX_ALIASES: usize = 128 << 10;
const MAX_CHARS: usize = 40;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Script {
    Arabic, Armenian, Bengali, Cyrillic, Devanagari, Ethiopic,
    Georgian, Greek, Han, Hangul, Hebrew, Kana, Khmer, Latin,
    Malayalam, Myanmar, Tamil, Telugu, Thai, Other, Numeric,
}

fn script(c: char) -> Script {
    use Script::*;
    match c as u32 {
        0x0041..=0x024f | 0x1e00..=0x1eff | 0xab30..=0xab6f => Latin,
        0x0370..=0x03ff | 0x1f00..=0x1fff => Greek,
        0x0400..=0x052f | 0xa640..=0xa69f => Cyrillic,
        0x0530..=0x058f => Armenian,
        0x0590..=0x05ff => Hebrew,
        0x0600..=0x06ff | 0x0750..=0x077f | 0x0870..=0x08ff |
        0xfb50..=0xfdff | 0xfe70..=0xfeff => Arabic,
        0x0900..=0x097f => Devanagari,
        0x0980..=0x09ff => Bengali,
        0x0b80..=0x0bff => Tamil,
        0x0c00..=0x0c7f => Telugu,
        0x0d00..=0x0d7f => Malayalam,
        0x0e00..=0x0e7f => Thai,
        0x1000..=0x109f => Myanmar,
        0x10a0..=0x10ff | 0x1c90..=0x1cbf => Georgian,
        0x1200..=0x139f => Ethiopic,
        0x1780..=0x17ff => Khmer,
        0x3040..=0x30ff | 0x31f0..=0x31ff => Kana,
        0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff |
        0x20000..=0x323af => Han,
        0x1100..=0x11ff | 0x3130..=0x318f | 0xac00..=0xd7af => Hangul,
        _ => Other,
    }
}

fn family(s: &str) -> Script {
    s.chars().find(|c| c.is_alphabetic()).map_or(Script::Numeric, script)
}

fn prior(tag: &str) -> Option<Script> {
    use Script::*;
    let tag = tag.split(['-', '_']).next()?.to_ascii_lowercase();
    Some(match tag.as_str() {
        "ar" | "fa" | "ur" | "ps" | "ckb" => Arabic,
        "hy" => Armenian, "bn" => Bengali, "am" => Ethiopic,
        "ru" | "uk" | "bg" | "be" | "mk" => Cyrillic,
        "hi" | "ne" | "mr" => Devanagari,
        "ka" => Georgian, "el" => Greek, "zh" => Han, "ko" => Hangul,
        "he" | "yi" => Hebrew, "ja" => Kana, "km" => Khmer,
        "ml" => Malayalam, "my" => Myanmar, "ta" => Tamil,
        "te" => Telugu, "th" => Thai,
        "en" | "de" | "fr" | "it" | "es" | "pt" | "nl" | "tr" | "pl" |
        "vi" | "id" | "ro" | "cs" | "sv" | "fi" | "da" | "hu" => Latin,
        _ => return None,
    })
}

pub(crate) fn select_for(db: &Connection, words: &mut Vec<(String,u64)>, limit: usize) -> Result<()> {
    let mut hints = BTreeMap::<Script,u64>::new();
    let mut stmt = db.prepare("SELECT lang,count(*) FROM docs GROUP BY lang")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(key) = prior(row.get_ref(0)?.as_str()?) {
            *hints.entry(key).or_default() += u64::try_from(row.get::<_,i64>(1)?)?;
        }
    }
    if hints.is_empty() { select(words,limit); }
    else { allocate(words,limit,&hints); }
    Ok(())
}

pub(crate) fn select(words: &mut Vec<(String,u64)>, limit: usize) {
    allocate(words,limit,&BTreeMap::new());
}

#[derive(Default)]
struct Pool {
    ranks: Vec<usize>,
    mass: u64,
    used: usize,
}

// Keep the global head. Divide the remaining seats among script pools by
// sqrt(mass) / (1 + seats), comparing squared ratios with exact integers.
// Prefer repeated words. A pool may reserve a few singletons when sparse.
fn allocate(words: &mut Vec<(String,u64)>, limit: usize, hints: &BTreeMap<Script,u64>) {
    words.retain(|(word,df)| *df>0 && !word.is_empty() && word.len()<=128 &&
                 word.chars().all(char::is_alphanumeric));
    words.sort_unstable_by(|a,b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let n=limit.min(TERMS).min(words.len());
    if n==words.len() { return; }
    let head=n-n/4;
    if head==n { words.truncate(n); return; }

    let mut pools=BTreeMap::<Script,Pool>::new();
    for (i,(word,df)) in words.iter().enumerate().skip(head) {
        let group=family(word);
        if matches!(group,Script::Numeric) || word.chars().any(|c| c.is_numeric()) { continue; }
        let p=pools.entry(group).or_default();
        if p.ranks.len()>=n-head { continue; }
        p.ranks.push(i);
        p.mass+=1+u64::from(df.ilog2());
    }
    for (group,p) in &mut pools {
        let docs=hints.get(group).copied().unwrap_or(0);
        // Keep the high-frequency global Latin head from taking most
        // fallback slots while allowing non-ASCII Latin keys in this pool.
        let scale=if *group==Script::Latin {1} else {4};
        p.mass*=scale*(8+u64::from(docs.saturating_add(1).ilog2()));
    }
    let mut keep=vec![false;words.len()];
    keep[..head].fill(true);
    let mut filled=head;
    let mut singles=0;
    while filled<n {
        let next=pools.iter().filter(|(_,p)| {
            p.used<p.ranks.len() && (words[p.ranks[p.used]].1>1 || singles<(n/64).max(1))
        }).max_by(|(ka,a),(kb,b)| {
            let lhs=a.mass as u128 * (1+b.used as u128).pow(2);
            let rhs=b.mass as u128 * (1+a.used as u128).pow(2);
            lhs.cmp(&rhs).then_with(||kb.cmp(ka))
        }).map(|(k,_)|*k);
        let Some(key)=next else { break; };
        let p=pools.get_mut(&key).unwrap();
        let rank=p.ranks[p.used];
        p.used+=1;
        keep[rank]=true;
        singles+=usize::from(words[rank].1==1);
        filled+=1;
    }
    // Return unused seats to the global order. Preserve that order for
    // downstream frequency cutoffs and deterministic pair tie breaks.
    for slot in &mut keep[head..] {
        if filled==n { break; }
        if !*slot { *slot=true; filled+=1; }
    }
    let mut flags=keep.into_iter();
    words.retain(|_|flags.next().unwrap());
}

fn mark(c: char) -> bool {
    matches!(c as u32,0x0300..=0x036f | 0x0610..=0x061a | 0x0640 | 0x064b..=0x065f |
        0x0670 | 0x06d6..=0x06dc | 0x06df..=0x06e4 | 0x06e7..=0x06e8 | 0x06ea..=0x06ed)
}

// Additional folds after unicode61. Never rewrite the term stored in SQLite.
fn fold(s: &str) -> String {
    let mut out=String::with_capacity(s.len());
    for c in s.chars().flat_map(char::to_lowercase) {
        if mark(c) { continue; }
        match c {
            'أ'|'إ'|'آ'|'ٱ' => out.push('ا'),
            'ى'|'ی' => out.push('ي'),
            'ک' => out.push('ك'),
            '٠'..='٩' => out.push((b'0'+(c as u32-'٠' as u32) as u8) as char),
            '۰'..='۹' => out.push((b'0'+(c as u32-'۰' as u32) as u8) as char),
            'ß' => out.push_str("ss"), 'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"), 'ł' => out.push('l'),
            'ς' => out.push('σ'),
            _ => out.push(c),
        }
    }
    out
}

fn arabic_root(mut s:&str) -> &str {
    for prefix in ["وبال","وكال","فبال","فكال","وال","فال","ولل","فلل","بال","كال","لل","ال"] {
        if let Some(rest)=s.strip_prefix(prefix) {
            if rest.chars().count()>=3 { s=rest; break; }
        }
    }
    for endings in [&["هما","كما","هم","كم","نا","ها","هن","كن"][..],
                    &["ات","ون","ين","ان","ة"][..]] {
        for &suffix in endings {
            if let Some(rest)=s.strip_suffix(suffix) {
                if rest.chars().count()>=3 { s=rest; break; }
            }
        }
    }
    s
}

fn token(raw:&str)->Result<Option<String>> {
    if raw.is_empty() || raw.len()>128 ||
        !raw.chars().all(|c|c.is_alphanumeric() || mark(c)) { return Ok(None); }
    // SQLite treats Arabic vowel marks as separators. Removing them only
    // after tokenization would turn a single user word into a phrase.
    let clean:String=raw.chars().filter(|&c| (c as u32)<0x0610 || !mark(c)).collect();
    let mut terms=tokenize::words(&clean)?;
    if terms.len()!=1 {return Ok(None);}
    Ok(terms.pop().filter(|s|s.len()<=128 && !s.is_empty()))
}

type Aliases = BTreeMap<String,Vec<String>>;

fn parse_aliases(data:&[u8])->Result<Aliases> {
    ensure!(data.len()<=MAX_ALIASES,"alias file exceeds 128 KiB");
    let source:Aliases=serde_json::from_slice(data)?;
    ensure!(source.len()<=4096,"too many alias keys");
    let mut result=Aliases::new();
    for (name,values) in source {
        let key=fold(&token(&name)?.context("alias key must be a word")?);
        ensure!(!key.is_empty() && !result.contains_key(&key),"duplicate or empty folded alias key");
        ensure!(!values.is_empty() && values.len()<=ALTERNATIVES,"expected 1..6 aliases per key");
        let mut targets=Vec::new();
        for v in values {
            let term=token(&v)?.context("alias must be a single word")?;
            if !targets.contains(&term) {targets.push(term);}
        }
        result.insert(key,targets);
    }
    Ok(result)
}

fn aliases()->Result<&'static Aliases> {
    static CACHE: std::sync::OnceLock<Aliases> = std::sync::OnceLock::new();
    if let Some(m)=CACHE.get() {return Ok(m);}
    let loaded=if let Some(path)=std::env::var_os("SIFT_ENTITY_ALIASES") {
        let mut bytes=Vec::new();
        std::fs::File::open(path)?.take((MAX_ALIASES+1) as u64).read_to_end(&mut bytes)?;
        parse_aliases(&bytes)?
    } else {Aliases::new()};
    Ok(CACHE.get_or_init(||loaded))
}

// Boundary-padded ordered bigrams on Unicode scalars. Keep multiplicity,
// so repeated letters cannot inflate overlap with an unrelated short word.
fn grams(s:&[char])->Vec<(char,char)> {
    let mut result=Vec::with_capacity(s.len()+1);
    let mut prev='\0';
    for &c in s {
        result.push((prev,c));
        prev=c;
    }
    result.push((prev,'\0'));
    result.sort_unstable();
    result
}

fn shared(a:&[(char,char)],b:&[(char,char)])->usize {
    let (mut i,mut j,mut n)=(0,0,0);
    while i<a.len() && j<b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i+=1,
            std::cmp::Ordering::Greater => j+=1,
            std::cmp::Ordering::Equal => { n+=1; i+=1; j+=1; }
        }
    }
    n
}

// Banded optimal string alignment distance. One adjacent transposition
// modifies at most three padded bigrams. Fail this bound before doing DP.
fn edits(a:&[char],b:&[char],k:usize)->usize {
    if a.len().abs_diff(b.len())>k || a.len().max(b.len())>MAX_CHARS {return k+1;}
    let mut prev2=[k+1; MAX_CHARS+1];
    let mut prev=prev2;
    for (j,v) in prev.iter_mut().enumerate().take(k+1) { *v=j; }
    for i in 1..=a.len() {
        let mut row=[k+1;MAX_CHARS+1];
        row[0]=i.min(k+1);
        for j in i.saturating_sub(k).max(1)..=b.len().min(i+k) {
            row[j]=(row[j-1]+1).min(prev[j]+1)
                .min(prev[j-1]+usize::from(a[i-1]!=b[j-1]));
            if i>=2 && j>=2 && a[i-1]==b[j-2] && a[i-2]==b[j-1] {
                row[j]=row[j].min(prev2[j-2]+1);
            }
        }
        prev2=prev;
        prev=row;
    }
    prev[b.len()]
}

pub(crate) fn expand(db:&Connection,word:&str)->Result<Vec<String>> {
    alternatives(db,word,aliases()?)
}

fn alternatives(db:&Connection,word:&str,aliases:&Aliases)->Result<Vec<String>> {
    let Some(original)=token(word)? else {return Ok(Vec::new());};
    let key=fold(&original);
    if key.is_empty() {return Ok(Vec::new());}
    let mut output=aliases.get(&key).cloned().unwrap_or_default();
    output.retain(|v|v!=&original);
    // If unicode61 split or changed the marked literal, the unmarked
    // spelling is an additional retrieval candidate in its own right.
    if word.chars().any(|c| (c as u32)>=0x0610 && mark(c)) {
        let indexed=tokenize::words(word)?;
        if indexed.len()!=1 || indexed[0]!=original {
            output.insert(0,original.clone());
            output.truncate(ALTERNATIVES);
        }
    }
    if output.len()==ALTERNATIVES ||
       !db.prepare_cached("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='packed_champions'")?.exists([])? {
        return Ok(output);
    }
    // A hit on an ordinary ASCII term suppresses spelling corrections.
    // Avoid a full vocabulary scan when there is no alias or fold to seek.
    if word.is_ascii() && key==original && word.bytes().all(|b|b.is_ascii_alphabetic()) &&
       db.prepare_cached("SELECT 1 FROM packed_champions c JOIN sift_mutation m
            ON m.id=1 AND m.visible=c.generation WHERE c.term=?")?.exists([&original])? {
        return Ok(output);
    }
    if word.is_ascii() && key==original && crate::compile15::rare_exact(db,&original)? {
        return Ok(output);
    }
    let script=family(&key);
    let root=(script==Script::Arabic).then(||arabic_root(&key));
    let chars:Vec<_>=key.chars().collect();
    let k=if chars.len()>=8 {2} else {1};
    let qgrams=grams(&chars);
    let typo=(4..=MAX_CHARS).contains(&chars.len()) && chars.iter().all(|c|c.is_alphabetic());
    let mut near=BTreeSet::new();
    let mut matches=BTreeSet::new();
    let mut exact=false;
    // Keep references inside the same query snapshot as the ranking code.
    // The ^phrase and auxiliary !, $, @ and empty keys are not words.
    let mut stmt=db.prepare_cached(
        "SELECT c.term FROM packed_champions c JOIN sift_mutation m
            ON m.id=1 AND m.visible=c.generation
         WHERE c.term GLOB '[0-9a-zA-Z]*' OR c.term >= char(128)
         ORDER BY c.term LIMIT 16384")?;
    let mut rows=stmt.query([])?;
    while let Some(row)=rows.next()? {
        let term=row.get_ref(0)?.as_str()?;
        if term==original {exact=true; continue;}
        if term.len()>128 || !term.chars().all(char::is_alphanumeric) ||
           family(term)!=script {continue;}
        let candidate=fold(term);
        if key==candidate {
            matches.insert((0,term.to_owned()));
        } else if root.is_some_and(|s|s==arabic_root(&candidate)) {
            matches.insert((1,term.to_owned()));
        } else if typo && !exact && matches.is_empty() && output.is_empty() &&
                  candidate.chars().all(char::is_alphabetic) {
            let other:Vec<_>=candidate.chars().collect();
            if chars.len().abs_diff(other.len())>k || other.len()>MAX_CHARS {continue;}
            let grams=grams(&other);
            let overlap=shared(&qgrams,&grams);
            if overlap==0 || overlap+3*k<qgrams.len().max(grams.len()) {continue;}
            let distance=edits(&chars,&other,k);
            if distance>k {continue;}
            let similarity=2000*overlap/(qgrams.len()+grams.len());
            near.insert((distance,Reverse(similarity),term.to_owned()));
            if near.len()>2 {near.pop_last();}
        }
        if matches.len()>ALTERNATIVES {matches.pop_last();}
    }

    for (_,v) in matches {
        if output.len()==ALTERNATIVES {break;}
        if !output.contains(&v) {output.push(v);}
    }
    if !exact && output.is_empty() {
        output.extend(near.into_iter().map(|(_,_,word)|word));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn db()->Result<Connection> {
        let db=Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE docs(lang TEXT);
            INSERT INTO docs VALUES('ar-IQ'),('en'),('ru'),('zh_Hans');
            CREATE TABLE packed_champions(term TEXT PRIMARY KEY, generation INTEGER, universe INTEGER DEFAULT 100);
            CREATE TABLE sift_mutation(id INTEGER PRIMARY KEY, visible INTEGER);
            INSERT INTO sift_mutation VALUES(1,7);")?;
        for term in ["search","beach","sear","speech","strasse","إيمان",
                     "جامعة","الجامعات","بغداد","خبر","الخبر","123","أخبار","إخبار",
                     "العراق","^left right","!1","$1","@1",""] {
            db.execute("INSERT INTO packed_champions(term,generation) VALUES(?,7)",[term])?;
        }
        Ok(db)
    }

    #[test]
    fn keeps_global_head_and_allocates_tail_deterministically()->Result<()> {
        let db=db()?;
        let mut words=vec![("время".to_owned(),4),("本日".to_owned(),3),("كتاب".to_owned(),2),
                           ("한국".to_owned(),1),("!!!".to_owned(),1000)];
        for c in 'a'..='z' { words.push((format!("base{c}"),10)); }
        let mut copy=words.clone();
        words.reverse();
        select_for(&db,&mut words,24)?;
        select_for(&db,&mut copy,24)?;
        assert_eq!(copy,words);
        assert_eq!(words.len(),24);
        assert!(words[..18].iter().all(|x|x.1==10));
        for w in ["время","كتاب","本日"] { assert!(words.iter().any(|(s,_)|s==w)); }
        select(&mut copy,0);
        assert!(copy.is_empty());
        Ok(())
    }

    #[test]
    fn unicode_marks_clitics_and_folded_queries()->Result<()> {
        let db=db()?;
        let ask=|q|alternatives(&db,q,&Aliases::new());
        assert_eq!(ask("Straße")?,["strasse"]);
        assert_eq!(ask("ايمان")?,["إيمان"]);
        assert_eq!(ask("١٢٣")?,["123"]);
        assert_eq!(fold("أَخْـبَار"),"اخبار");
        assert_eq!(ask("خَبَر")?.first().map(String::as_str),Some("خبر"));
        assert_eq!(fold("Σςσ"),"σσσ");
        let choices=ask("وبالجامعات")?;
        assert!(choices.contains(&"جامعة".to_owned()) && choices.contains(&"الجامعات".to_owned()));
        assert!(ask("بالخبر")?.contains(&"خبر".to_owned()));
        assert!(ask("inurl:search")?.is_empty());
        assert!(ask("phrase pair")?.is_empty());
        Ok(())
    }

    #[test]
    fn typo_candidates_require_a_live_dictionary_and_a_miss()->Result<()> {
        let db=db()?;
        let ask=|q|alternatives(&db,q,&Aliases::new());
        for miss in ["searhc","serch","searrch","seurch"] {
            assert_eq!(ask(miss)?.first().map(String::as_str),Some("search"));
        }
        assert!(ask("search")?.is_empty());
        assert!(ask("sar")?.is_empty());
        assert!(ask("sear1")?.is_empty());
        assert!(ask("unrelated")?.is_empty());
        db.execute("UPDATE sift_mutation SET visible=8",[])?;
        assert!(ask("searhc")?.is_empty());
        Ok(())
    }

    #[test]
    fn directed_aliases_bound_targets_and_reject_query_syntax()->Result<()> {
        let map=parse_aliases(r#"{"Iraq":["العراق","عراق"],"baghdad":["بغداد"]}"#.as_bytes())?;
        assert_eq!(alternatives(&db()?,"IRAQ",&map)?,["العراق","عراق"]);
        assert!(parse_aliases(br#"{"x":["word*"]}"#).is_err());
        assert!(parse_aliases(br#"{"x":["a","b","c","d","e","f","g"]}"#).is_err());
        assert!(parse_aliases(br#"{"A":["B"],"a":["C"]}"#).is_err());
        assert!(parse_aliases(&vec![0;MAX_ALIASES+1]).is_err());
        Ok(())
    }
}
