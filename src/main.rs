use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use sift::{
    crawl, ingest,
    query::{self, Search},
    ranking, runtime, server,
    store::{canonical_url, Store},
};
use std::{net::SocketAddr, path::PathBuf, time::Instant};

#[derive(Parser)]
#[command(
    name = "sift",
    version,
    about = "Local web search with a persistent crawler and archive importer",
    override_usage = "sift --dir <PATH> [OPTIONS] [COMMAND]",
    after_help = "With no COMMAND, serve search, bootstrap once and keep crawling. Use serve for search only."
)]
struct Cli {
    /// Required. All engine state is stored in this directory.
    #[arg(long, global = true, value_name = "PATH")]
    dir: Option<PathBuf>,
    /// Persist the operating budget. Default 1 TB, maximum 2 TB (decimal).
    #[arg(long, visible_alias = "max-storage", global = true, value_parser=runtime::storage_bytes)]
    budget_bytes: Option<u64>,
    #[command(flatten)]
    auto: runtime::Config,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Create a store or set its persistent budget.
    Init,
    /// Load JSON Lines or Common Crawl WET from a local file.
    Import(ingest::Import),
    /// Stream a bounded sample of November 2026 from data.commoncrawl.org.
    Seed(ingest::Seed),
    /// Discover, fetch and refresh public web pages with Skim.
    Crawl(crawl::Crawl),
    /// Propagate PageRank over the currently indexed public links.
    Rank {
        #[arg(long, default_value_t=20, value_parser=clap::value_parser!(u32).range(1..=100))]
        iterations: u32,
    },
    /// Explain a page's local authority, SEO score and link evidence.
    Inspect { url: String },
    /// Search a store. Output is a JSON response with source URLs.
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long, default_value = "")]
        lang: String,
        #[arg(long, default_value = "")]
        site: String,
        /// Suppress model endpoints for this query.
        #[arg(long)]
        lexical: bool,
        /// Prefer relevant hits that add new information.
        #[arg(long)]
        explore: bool,
        /// JSON array of 256 or 512 floats in the configured embedding space.
        #[arg(long)]
        vector: Option<String>,
    },
    /// Complete a token from the local term dictionary.
    Suggest {
        prefix: String,
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// Serve the search UI and read-only JSON API without collection.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
        #[arg(long, default_value_t = 4)]
        workers: usize,
    },
    /// Ask the automatic service for this directory to stop.
    Stop,
    /// Remove a URL and block re-entry until explicitly restored.
    Remove { url: String },
    /// Allow a removed URL to be indexed again. Does not fetch it.
    Unblock { url: String },
    /// Show live page counts, tiers, queue and bytes.
    Stats,
    /// Check SQLite, FTS, ID coverage and foreign keys.
    Check,
    /// Perform a bounded FTS merge, incremental vacuum and checkpoint.
    Maintain,
    /// Time repeated local lexical queries. Requires an existing index.
    Bench {
        #[arg(long,default_value_t=250,value_parser=clap::value_parser!(u32).range(1..=1_000_000))]
        iterations: u32,
        /// Repeat this flag for multiple queries.
        #[arg(long = "query")]
        queries: Vec<String>,
    },
}

fn bench(store: &Store, iterations: u32, mut queries: Vec<String>) -> Result<Value> {
    if queries.is_empty() {
        let mut q = store.db.prepare(
            "SELECT term FROM (SELECT term,doc FROM vocab LIMIT 10000)
          WHERE length(term)>2 ORDER BY doc DESC,term LIMIT 16",
        )?;
        queries = q
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
    }
    ensure!(!queries.is_empty(), "import some documents first");
    let qs: Vec<_> = queries
        .iter()
        .map(|q| Search {
            q: q.to_owned(),
            lexical: true,
            limit: 10,
            ..Default::default()
        })
        .collect();
    for opts in &qs {
        query::search(&store.db, opts)?;
    }
    let mut samples = Vec::with_capacity(iterations as usize);
    let mut hits = 0;
    let start = Instant::now();
    for i in 0..iterations as usize {
        let t = Instant::now();
        let result = query::search(&store.db, &qs[i % qs.len()])?;
        samples.push(t.elapsed().as_secs_f64() * 1_000_000.);
        hits += result["results"].as_array().map_or(0, Vec::len);
    }
    let elapsed = start.elapsed().as_secs_f64();
    samples.sort_by(f64::total_cmp);
    let percentile = |p: usize| samples[(p * samples.len()).div_ceil(100) - 1];
    Ok(
        json!({"mode":"warm lexical, one client, top 10","iterations":iterations,
        "queries":queries,"results_returned":hits,"queries_per_second":iterations as f64/elapsed,
        "p50_us":percentile(50),"p95_us":percentile(95),"p99_us":percentile(99),
        "store":store.stats()?}),
    )
}

fn run() -> Result<Value> {
    let args = Cli::parse();
    let dir = args
        .dir
        .context("--dir <PATH> is required; no default data directory")?;
    let Some(action) = args.action else {
        return runtime::run(&dir, args.budget_bytes, args.auto);
    };
    if matches!(action, Action::Stop) {
        return runtime::stop(&dir);
    }
    if let Action::Serve { bind, .. } = &action {
        args.auto.access.validate(*bind)?;
    }
    // A separate manual crawler would bypass in-memory host gates. Resizing
    // while an automatic writer is active would leave its page limit stale.
    let _owner = if matches!(action, Action::Crawl(_)) || args.budget_bytes.is_some() {
        Some(runtime::acquire(&dir)?)
    } else {
        None
    };
    let read = matches!(
        &action,
        Action::Search { .. } | Action::Suggest { .. } | Action::Bench { .. } | Action::Stats
    );
    let mut store = if read && args.budget_bytes.is_none() {
        Store::reader(&dir).context("open a SIFT store created with init or import")?
    } else {
        Store::open(&dir, args.budget_bytes)?
    };
    match action {
        Action::Stop => unreachable!("handled before opening a store"),
        Action::Init | Action::Stats => store.stats(),
        Action::Import(opts) => ingest::import(&mut store, &opts),
        Action::Seed(opts) => ingest::seed(&mut store, &opts),
        Action::Crawl(opts) => crawl::run(&mut store, &opts),
        Action::Rank { iterations } => ranking::rebuild(&mut store.db, iterations),
        Action::Inspect { url } => ranking::inspect(&store.db, &url),
        Action::Search {
            query: q,
            limit,
            offset,
            site,
            lang,
            lexical,
            explore,
            vector,
        } => {
            let vector = vector
                .map(|input| serde_json::from_str(&input))
                .transpose()?;
            query::search(
                &store.db,
                &Search {
                    q,
                    limit,
                    offset,
                    lang,
                    site,
                    lexical,
                    explore,
                    vector,
                },
            )
        }
        Action::Suggest { prefix, limit } => {
            Ok(json!({"suggestions":query::suggest(&store.db,&prefix,limit)?}))
        }
        Action::Remove { url } => Ok(json!({"removed":store.block(&url)?,"blocked":true})),
        Action::Unblock { url } => Ok(
            json!({"unblocked":store.db.execute("DELETE FROM blocked WHERE url=?",[canonical_url(&url)?])?>0}),
        ),
        Action::Check => {
            store.check()?;
            Ok(json!({"integrity":"ok"}))
        }
        Action::Maintain => {
            store.maintain()?;
            store.stats()
        }
        Action::Bench {
            iterations,
            queries,
        } => bench(&store, iterations, queries),
        Action::Serve { bind, workers } => {
            drop(store);
            server::serve_with_access(&dir, bind, workers, args.auto.access)?;
            Ok(json!({"stopped":true}))
        }
    }
}

fn main() {
    match run() {
        Ok(value) => println!("{value}"),
        Err(e) => {
            eprintln!("{}", json!({"error":format!("{e:#}")}));
            std::process::exit(1);
        }
    }
}
