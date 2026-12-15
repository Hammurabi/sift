//! Opt-in evidence packing over at most six windows of 30 verified hits.
//! All scoring, dates, and comparisons use the retained evidence only.
use super::*;
use crate::tokens::base_encode;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) struct Request {
    pub(super) cap: usize,
    pub(super) count: usize,
    pub(super) submitted: usize,
    pub(super) queries: Vec<String>,
    pub(super) warnings: BTreeSet<String>,
    pub(super) suggest_refresh: bool,
}

// Keep the original query and any structured constraints intact. A clause
// is always copied from user input, never inferred from a retrieved page.
pub(super) fn expand(queries: &mut Vec<String>) {
    for i in 0..queries.len() {
        let q = &queries[i];
        if !q.chars().all(|c| c.is_alphanumeric() || c.is_whitespace())
            || q.split_whitespace().any(|w| matches!(w, "AND" | "OR" | "NOT"))
        {
            continue;
        }
        let words: Vec<_> = q.split_whitespace().collect();
        let parts: Vec<_> = words.split(|w| matches!(*w, "vs" | "versus" | "and" | "مقابل" | "و"))
            .map(|words| words.join(" ")).collect();
        if parts.len() < 2 || parts.iter().any(|part| terms(part).next().is_none()) {
            continue;
        }
        for part in parts {
            if queries.len() >= 6 { return; }
            if !queries.iter().any(|q| q.trim() == part) {
                queries.push(part);
            }
        }
    }
}

// Look only for indexed leads where verified retrieval found nothing.
// Deliberately bypass model services and never enqueue or fetch a URL.
fn leads(db: &Connection, mut s: Search, pool: &[Candidate], req: &Request) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    s.vector = None;
    s.lexical = true;
    s.evidence = true;
    s.evidence_only = false;
    s.explore = false;
    s.limit = s.limit.min(8);
    for (i, q) in req.queries.iter().enumerate() {
        if pool.iter().any(|c| c.query_ids.contains(&i)) { continue; }
        s.q.clone_from(q);
        let page = query::search(db, &s)?;
        let rows = page["results"].as_array().context("missing results")?;
        for hit in rows.iter().filter(|h| h["evidence"]["spans_cover_query"] != true).take(2) {
            out.push(json!({
                "id":hit["id"],"query_id":i,"url":hit["url"],"tier":hit["tier"],
                "reason":"no_verified_body_match",
            }));
            if out.len() == 8 { return Ok(out); }
        }
    }
    Ok(out)
}

#[derive(Debug)]
struct Figure {
    label: String,
    unit: String,
    value: String,
    raw: String,
    start: usize,
}

// Decimal strings preserve precision and avoid flagging 8.00 against 8.
// Skip ambiguous formatting (thousands separators, ranges, exponents).
fn decimal(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 40 { return None; }
    let mut value = String::new();
    for ch in raw.chars() {
        value.push(match ch {
            '٠'..='٩' => char::from(b'0' + (ch as u32 - '٠' as u32) as u8),
            '۰'..='۹' => char::from(b'0' + (ch as u32 - '۰' as u32) as u8),
            '0'..='9' => ch,
            '.' | '٫' if !value.is_empty() && !value.contains('.') => '.',
            _ => return None,
        });
    }
    if value.ends_with('.') { return None; }
    let (whole, fraction) = value.split_once('.').unwrap_or((&value, ""));
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    let mut result = if whole.is_empty() { "0".to_owned() } else { whole.to_owned() };
    if !fraction.is_empty() {
        result.push('.');
        result.push_str(fraction);
    }
    Some(result)
}

fn figures(evidence: &Value) -> Vec<Figure> {
    let mut out = Vec::new();
    let Some(spans) = evidence["spans"].as_array() else { return out };
    for span in spans {
        let (Some(text), Some(offset)) = (span["text"].as_str(), span["start_byte"].as_u64())
            else { continue };
        let words: Vec<_> = text.split_whitespace().collect();
        for i in 2..words.len() {
            let label = &words[i-2..i];
            if !label.iter().all(|w| w.len() <= 48 && w.chars().all(char::is_alphabetic)) {
                continue;
            }
            let trim = |c| matches!(c, ',' | '.' | ';' | ':' | '،' | '؛' | ')' | '!');
            let raw = words[i].trim_end_matches(trim);
            let (number, unit) = if let Some(n) = raw.strip_suffix(['%', '٪']) {
                (n, "%")
            } else if let Some(next) = words.get(i+1) {
                // Preserve case. A milliwatt and a megawatt are distinct.
                let unit = next.trim_end_matches(trim);
                if !matches!(unit, "MW" | "GW" | "kW" | "kWh" | "MWh" | "kg" | "km" |
                    "ms" | "GB" | "MB" | "USD" | "EUR" | "كم" | "كغ" | "%") { continue; }
                (words[i], unit)
            } else { continue };
            let Some(value) = decimal(number) else { continue };
            let start = offset as usize + (raw.as_ptr() as usize - text.as_ptr() as usize);
            out.push(Figure {
                label: label.join(" ").to_lowercase(), unit: unit.into(), value,
                raw: raw.into(), start,
            });
            if out.len() == 8 { return out; }
        }
    }
    out
}

fn differences(chosen: &[&Profile]) -> Vec<Value> {
    let mut out = Vec::new();
    let reference = |id: usize, f: &Figure| json!({
        "citation":id, "text":f.raw, "start_byte":f.start, "end_byte":f.start+f.raw.len(),
    });
    for (i, a) in chosen.iter().enumerate() {
        for (j, b) in chosen[..i].iter().enumerate() {
            let Some(query) = a.item.query_ids.iter().find(|q| b.item.query_ids.contains(q))
                else { continue };
            for left in &b.figures {
                for right in &a.figures {
                    if left.label == right.label && left.unit == right.unit && left.value != right.value {
                        out.push(json!({
                            "query_id":query, "preceding_words":left.label, "unit":left.unit,
                            "observations":[reference(j+1,left),reference(i+1,right)],
                            "status":"review_only",
                        }));
                        if out.len() == 12 { return out; }
                    }
                }
            }
        }
    }
    out
}

type Month = (String, &'static str);

struct Profile {
    item: Candidate,
    cost: usize,
    month: Option<Month>,
    shingles: BTreeSet<u64>,
    figures: Vec<Figure>,
    group: usize,
}

impl Profile {
    fn new(item: Candidate) -> Result<Self> {
        let hit = &item.hit;
        let url = hit["url"].as_str().context("missing URL")?;
        let cost = base_encode(&format!("[1] {url}\n{}", item.text)).len();
        let (time, basis) = match hit["published"].as_i64() {
            Some(t) => (t, "published"),
            None => (hit["timestamp"].as_i64().context("missing timestamp")?, "captured"),
        };
        let month = chrono::DateTime::<chrono::Utc>::from_timestamp(time, 0)
            .map(|d| (d.format("%Y-%m").to_string(), basis));
        let words: Vec<_> = item.text.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty()).take(128).map(str::to_lowercase).collect();
        let shingles = words.windows(4).map(|w| {
            let mut h = DefaultHasher::new();
            w.hash(&mut h);
            h.finish()
        }).collect();
        let figures = figures(&hit["evidence"]);
        Ok(Self { item, cost, month, shingles, figures, group: 0 })
    }

    fn similar(&self, other: &Self) -> bool {
        if self.item.text == other.item.text { return true; }
        // Preserve comparable measurements that changed in otherwise
        // similar reports. Never assign authorship from overlap.
        fn key(f: &Figure) -> (&str, &str, &str) { (&f.label, &f.unit, &f.value) }
        if !self.figures.iter().map(key).eq(other.figures.iter().map(key)) { return false; }
        let (a,b) = (&self.shingles,&other.shingles);
        let need = 5.max((3 * (a.len() + b.len())).div_ceil(8));
        need <= a.len().min(b.len()) && a.intersection(b).take(need).count() == need
    }
}

// Fixed representatives avoid chaining partially overlapping reports.
fn group(profiles: &mut [Profile]) -> Vec<usize> {
    profiles.sort_by(|a,b| b.item.rank.total_cmp(&a.item.rank));
    let mut reps: Vec<usize> = Vec::new();
    let mut hosts = Vec::new();
    for i in 0..profiles.len() {
        let id = reps.iter().position(|&j| profiles[i].similar(&profiles[j])).unwrap_or_else(|| {
            reps.push(i);
            hosts.push(BTreeSet::new());
            reps.len()-1
        });
        profiles[i].group = id;
        hosts[id].insert(profiles[i].item.domain.clone());
    }
    hosts.into_iter().map(|h| h.len()).collect()
}

pub(super) fn pack(db: &Connection, s: Search, pool: Vec<Candidate>, req: Request) -> Result<Value> {
    let mut suggestions = if req.suggest_refresh { leads(db, s, &pool, &req)? } else { vec![] };
    let mut current = Vec::new();
    // Recheck both strict hits and optional leads in one fresh snapshot
    // after retrieval. Release the reader before tokenization.
    {
        let tx = db.unchecked_transaction()?;
        let mut stmt = membership(&tx)?;
        for mut item in pool {
            let id = item.hit["id"].as_i64().context("missing document id")?;
            let date: Option<Option<i64>> = stmt.query_row([id], |r| r.get(0)).optional()?;
            let Some(published) = date else { continue };
            item.hit["published"] = json!(published);
            current.push(item);
        }
        for i in (0..suggestions.len()).rev() {
            let id = suggestions[i]["id"].as_i64().context("missing lead id")?;
            if !stmt.exists([id])? { suggestions.remove(i); }
        }
    }
    let mut profiles = current.into_iter().map(Profile::new).collect::<Result<Vec<_>>>()?;
    let groups = group(&mut profiles);
    let mut weights = BTreeMap::<&str, f64>::new();
    for p in &profiles {
        for w in &p.item.words { *weights.entry(w).or_default() += 1.0; }
    }
    for df in weights.values_mut() {
        *df = 1.0 + ((1.0 + profiles.len() as f64) / (1.0 + *df)).ln();
    }
    let mut used_hosts = BTreeSet::new();
    let mut used_groups = BTreeSet::new();
    let mut covered = BTreeSet::<usize>::new();
    let mut words = BTreeSet::<&str>::new();
    let mut timeline = BTreeMap::<Month, Vec<usize>>::new();
    let mut sources = Vec::new();
    let mut chosen = Vec::new();
    let mut context = String::new();
    let mut tokens = 0;
    let mut prefix = 0;
    while sources.len() < req.count && tokens < req.cap {
        let id = sources.len()+1;
        let mut best = None;
        let mut high = (false, false, 0.0);
        for p in &profiles {
            let item = &p.item;
            if used_hosts.contains(&item.domain) || used_groups.contains(&p.group) { continue; }
            // Ordinary Qwen4 pre-tokenizes every digit separately.
            let size = prefix + p.cost + usize::from(id >= 10);
            if size > req.cap { continue; }
            let added = size.saturating_sub(tokens).max(1);
            let mut new = 0;
            let mut submitted = false;
            for &q in &item.query_ids {
                if !covered.contains(&q) {
                    new += 1;
                    submitted |= q < req.submitted;
                }
            }
            let mut total = 0.0_f64;
            let mut unseen = 0.0;
            for w in &item.words {
                let weight = weights[w.as_str()];
                total += weight;
                if !words.contains(w.as_str()) { unseen += weight; }
            }
            let novelty = unseen / total.max(1.0_f64);
            let period = p.month.as_ref().is_some_and(|m| !timeline.contains_key(m));
            let gain = 2.0 * new as f64 + 21.0 * item.rank + novelty + 0.25 * u8::from(period) as f64;
            let score = (submitted, new > 0, gain / added as f64);
            if score > high {
                high = score;
                best = Some((p, size));
            }
        }
        let Some((p, size)) = best else { break };
        let item = &p.item;
        let url = item.hit["url"].as_str().context("missing URL")?;
        let mut chunk = format!("[{id}] {url}\n{}", item.text);
        if !context.is_empty() { context.push_str("\n\n"); }
        context.push_str(&chunk);
        // A separator may merge with trailing punctuation, but the next
        // '[' always starts a new piece. Reprice only the selected quote.
        if id < req.count && size < req.cap {
            chunk.push_str("\n\n");
            prefix += base_encode(&chunk).len();
        }
        let added = size.saturating_sub(tokens);
        tokens = size;
        chosen.push(p);
        covered.extend(item.query_ids.iter().copied());
        used_hosts.insert(item.domain.clone());
        used_groups.insert(p.group);
        words.extend(item.words.iter().map(String::as_str));
        if let Some(m) = &p.month { timeline.entry(m.clone()).or_default().push(id); }
        sources.push(json!({
            "citation":id,"url":url,"title":item.hit["title"],"timestamp":item.hit["timestamp"],
            "published":item.hit["published"],"tier":item.hit["tier"],"evidence":item.hit["evidence"],
            "span_query":item.span_query,"query_ids":item.query_ids,"rrf":item.rank,
            "host":item.domain,"copy_group":p.group+1,"group_hosts":groups[p.group],
            "added_tokens":added,
        }));
    }
    ensure!(tokens == base_encode(&context).len() && tokens <= req.cap, "context token accounting changed");
    let timeline: Vec<_> = timeline.into_iter().map(|((month,basis), citations)|
        json!({"month_utc":month,"basis":basis,"citations":citations})).collect();
    let missing: Vec<_> = (0..req.queries.len()).filter(|i| !covered.contains(i)).collect();
    Ok(json!({
        "optimized":true,"queries":req.queries,"submitted_queries":req.submitted,
        "context":context,"sources":sources,"tokens":tokens,"max_tokens":req.cap,
        "covered_query_ids":covered,"uncovered_query_ids":missing,"timeline":timeline,
        "numeric_differences":differences(&chosen),"refresh_suggestions":suggestions,
        "warnings":req.warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: usize, host: &str, text: &str, query: usize) -> Candidate {
        Candidate {
            hit: json!({
                "id":id,"timestamp":1706745600,"url":format!("https://{host}/{id}"),
                "tier":"full","title":"Report",
                "evidence":{"spans":[{"text":text,"start_byte":17,"end_byte":17+text.len()}]},
            }),
            domain: host.into(),
            text: text.into(),
            rank: 1.0 / (21+id) as f64,
            words: terms(text).collect(),
            span_query: query,
            query_ids: vec![query],
        }
    }

    fn run(pool: Vec<Candidate>, cap: usize, count: usize) -> Result<Value> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE docs(id INTEGER PRIMARY KEY);
            CREATE TABLE skim_publication(id INTEGER PRIMARY KEY, published INTEGER);
            INSERT INTO skim_publication VALUES(1,1704067200);")?;
        for p in &pool {
            db.execute("INSERT INTO docs VALUES(?)", [p.hit["id"].as_i64().unwrap()])?;
        }
        let request = Request {
            cap, count, submitted: 2, queries: vec!["solar".into(),"wind".into()],
            warnings: BTreeSet::new(), suggest_refresh: false,
        };
        pack(&db, Search::default(), pool, request)
    }

    #[test]
    fn decomposition_preserves_constraints_and_never_recurses() {
        let mut queries = vec!["solar vs wind".into(), "solar".into(),
            "site:example.org solar and wind".into(), "rain OR wind and snow".into(),
            "بغداد مقابل الموصل".into()];
        expand(&mut queries);
        assert_eq!(queries.len(), 6);
        assert_eq!(queries[5], "wind");
        let mut constrained = vec!["\"solar and wind\"".into(), "sun AND moon and sky".into(),
            "title:sun and sky".into(), "solar and -gas".into()];
        expand(&mut constrained);
        assert_eq!(constrained.len(), 4);
    }

    #[test]
    fn exact_budget_includes_newlines_unicode_and_two_digit_labels() -> Result<()> {
        let pool = || (1..=12).map(|id| candidate(id, &format!("host{id}.test"),
            &format!("Café {id} طاقة 光伏发电{}!", "…".repeat(id)), 0)).collect();
        let out = run(pool(), 4096, 12)?;
        let sources = out["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 12);
        let n = base_encode(out["context"].as_str().unwrap()).len();
        assert_eq!(out["tokens"], n);
        assert_eq!(sources.iter().map(|s| s["added_tokens"].as_u64().unwrap()).sum::<u64>(), n as u64);
        assert_eq!(run(pool(), n, 12)?["context"], out["context"]);
        assert_eq!(run(pool(), n-1, 12)?["sources"].as_array().unwrap().len(), 11);
        assert_eq!(run(pool(), 1, 12)?["sources"], json!([]));
        Ok(())
    }

    #[test]
    fn discounts_syndication_preserves_measurements_and_distinguishes_capture_dates() -> Result<()> {
        let article = "Regional power researchers report that solar output reached 42 MW during \
            the field study conducted near the river after three consecutive weeks of clear skies.";
        let pool = vec![
            candidate(1,"a.test",article,0),
            candidate(2,"b.test",&format!("{article} Updated."),0),
            candidate(3,"c.test",&article.replace("42","44"),0),
            candidate(4,"d.test","Wind turbines supplied local homes.",1),
            candidate(5,"d.test","An unrelated wind story.",1),
        ];
        let out = run(pool, 4096, 10)?;
        assert_eq!(out["covered_query_ids"], json!([0,1]));
        let sources = out["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0]["query_ids"], json!([1]));
        assert_eq!(sources[1]["query_ids"], json!([0]));
        assert!(sources.iter().any(|s| s["group_hosts"] == 2));
        assert_eq!(out["timeline"][0]["basis"], "published");
        assert_eq!(out["timeline"][0]["month_utc"], "2024-01");
        assert_eq!(out["timeline"][1]["basis"], "captured");
        assert_eq!(out["numeric_differences"].as_array().unwrap().len(), 1);
        let diff = &out["numeric_differences"][0];
        assert_eq!(diff["unit"], "MW");
        assert_eq!(diff["status"], "review_only");
        for obs in diff["observations"].as_array().unwrap() {
            let source = &sources[obs["citation"].as_u64().unwrap() as usize - 1];
            let span = &source["evidence"]["spans"][0];
            let start = obs["start_byte"].as_u64().unwrap() as usize - 17;
            let end = obs["end_byte"].as_u64().unwrap() as usize - 17;
            assert_eq!(obs["text"], &span["text"].as_str().unwrap()[start..end]);
        }
        Ok(())
    }

    #[test]
    fn comparisons_preserve_decimal_precision_and_never_join_spans() {
        assert_eq!(decimal("۸٫۰۰"), decimal("08"));
        assert_eq!(decimal("٠٫٠٣").as_deref(), Some("0.03"));
        assert_ne!(decimal("9007199254740993"), decimal("9007199254740992"));
        assert!(decimal("1,234").is_none());
        let f = figures(&json!({"spans":[
            {"text":"Solar output reached","start_byte":0},
            {"text":"42 MW. سجل النمو ١٢٫٥٪.","start_byte":100},
        ]}));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].value, "12.5");
        assert_eq!(f[0].start, 100+"42 MW. سجل النمو ".len());
    }

    #[test]
    fn missing_body_refresh_is_read_only_and_opt_in() -> Result<()> {
        use crate::store::{Document, Store};
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path(), None)?;
        store.put(Document {
            url: "https://example.org/solar".into(), title: "Solar report".into(),
            description: "Solar output".into(), text: "Report on solar power".into(),
            tier: "compact".into(), ..Document::default()
        })?;
        let changes = || store.db.query_row("SELECT total_changes()", [], |r| r.get::<_,i64>(0));
        let before = changes()?;
        let call = |options| context(&store.db, options,
            Search { q:"solar".into(), lexical:true, ..Search::default() }, false);
        let old = call(json!({}))?;
        assert!(old.get("optimized").is_none());
        assert!(call(json!({"suggest_refresh":true})).is_err());
        let result = call(json!({"optimize":true,"suggest_refresh":true}))?;
        assert_eq!(result["sources"], json!([]));
        assert_eq!(result["uncovered_query_ids"], json!([0]));
        assert_eq!(result["refresh_suggestions"][0]["url"], "https://example.org/solar");
        assert_eq!(changes()?, before);
        Ok(())
    }
}
