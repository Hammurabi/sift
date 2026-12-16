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
    /// Persist the operating budget (default 1 TB). Accepts e.g. 3TB or 4TiB.
    #[arg(long, visible_alias = "max-storage", global = true, value_parser=runtime::storage_bytes)]
    budget_bytes: Option<u64>,
    /// Soft compressed title + body target for newly ingested auto-tier pages.
    #[arg(long, global=true, value_name="N", value_parser=clap::value_parser!(u32).range(64..=2_097_152))]
    display_budget_bytes: Option<u32>,
    /// Process RAM target in MiB for caches and staging (not an OS memory limit).
    #[arg(long, global=true, visible_alias="ram-mib", value_name="MB", default_value_t=1024,
          value_parser=clap::value_parser!(u32).range(32..=1_048_576))]
    ram_mb: u32,
    /// Try lossless Qwen4 and SIFT token frames on new display fields.
    #[arg(long, global = true)]
    token_compression: bool,
    /// Decode every result directly, bypassing the per-reader token frame cache.
    #[arg(long, global=true)]
    no_display_cache: bool,
    /// Store selected positions on new automatic-tier pages. Reduces phrase recall.
    #[arg(long, global = true)]
    discovery: bool,
    /// Continuously publish Atlas Balanced snapshots and serve live searches between refreshes.
    #[arg(long, global = true, conflicts_with = "discovery")]
    balanced: bool,
    /// Publish self-contained Balanced files with a shared storage budget in a fresh store.
    /// The published format retains selected vocabulary and passages. Keep your original input.
    #[arg(long="snapshot-swap", visible_alias="experimental-projection", global = true, requires = "balanced")]
    experimental_projection: bool,
    /// Optional Linux reader. Keep complete positions only in RAM, in MiB.
    /// Must receive or replay the original source after each cold restart.
    #[arg(long, global = true, requires = "experimental_projection")]
    ram_positions_mib: Option<u64>,
    /// Replay WET or JSONL source to a running RAM reader without modifying storage.
    #[arg(long, global = true, requires = "experimental_projection")]
    replay_positions: bool,
    /// Build and publish one WET input using memory staging in a new snapshot store.
    /// Requires explicit --format wet. Keep the source in case the build needs splitting.
    #[arg(long, global = true, requires = "experimental_projection")]
    ram_bootstrap: bool,
    /// Time between automatic Atlas refreshes, e.g. 30s, 5m or 1h.
    #[arg(long, global=true, default_value="1h", value_parser=sift::live::duration)]
    snapshot_interval: u64,
    /// Deadline per changed range. Bare numbers are seconds.
    #[arg(long, global=true, default_value="2m", value_parser=sift::live::duration)]
    snapshot_timeout: u64,
    /// Maximum concurrent snapshot compilers (default up to four, memory and CPU limited).
    #[arg(long, global=true, value_parser=clap::value_parser!(u32).range(1..=16))]
    snapshot_workers: Option<u32>,
    /// Merge outstanding Atlas deltas during a manual atlas refresh.
    #[arg(long, global=true)]
    compact_atlas: bool,
    /// Select lexical evidence and display passages independently for automatic tiers.
    #[arg(long, global = true, conflicts_with_all = ["discovery", "balanced"])]
    impact: bool,
    /// Disable the per-reader cache of verified immutable posting blocks.
    #[arg(long, global = true)]
    no_segment_cache: bool,
    /// Read a previously built immutable segment snapshot when available.
    #[arg(long, global = true)]
    mmap_segments: bool,
    /// Opt in to transient aggregate demand signals for scheduling crawls.
    #[arg(long, global = true)]
    learn_misses: bool,
    /// Disable automatic direct packing for bulk ingestion.
    #[arg(long, global = true)]
    staged: bool,
    /// Soft mean size for discovery, balanced or impact pages, including database overhead.
    #[arg(long, global=true, value_parser=clap::value_parser!(u32).range(256..=8192))]
    target_page_bytes: Option<u32>,
    /// Target share of bytes reserved for full positional pages.
    #[arg(long, global=true, value_parser=clap::value_parser!(u8).range(0..=100))]
    premium_percent: Option<u8>,
    #[command(flatten)]
    auto: runtime::Config,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    #[command(hide=true)]
    SnapshotWorker,
    /// Build, check or search an independent compiled lexical snapshot.
    Atlas {
        #[command(subcommand)]
        command: sift::atlas16::Command,
    },
    /// Build or search a separate immutable, reversible body index.
    Tensor {
        #[command(subcommand)]
        command: sift::tensor::Command,
    },
    /// Build a new compact lexical store from a single JSONL or WET stream.
    Compile(sift::compile15::Options),
    /// Distill leading postings from a matching, fully indexed reference directory.
    Champions {
        source: PathBuf,
        #[arg(long, default_value_t=2048)]
        terms: usize,
        #[arg(long, default_value_t=32)]
        keep: usize,
        /// Share full document norms, quality, selected DFs and weighted term counts.
        #[arg(long)]
        reference_scores: bool,
        /// Extra compressed membership payload for verifying negative terms.
        #[arg(long,default_value_t=0,requires="reference_scores")]
        membership_bytes: usize,
        /// Extra bytes for exact Boolean operands, including correction links.
        #[arg(long,default_value_t=0,requires="reference_scores")]
        joint_bytes: usize,
        /// Compressed byte budget for verified body excerpts.
        #[arg(long,default_value_t=0,requires="reference_scores")]
        evidence_bytes: usize,
        /// Extra payload for exact ordered pairs mined from the positional index.
        #[arg(long,default_value_t=0,requires="reference_scores")]
        phrase_bytes: usize,
    },
    /// Create a store or set its persistent budget.
    Init {
        /// Store repetitive URL prefixes once. For new stores only.
        #[arg(long)]
        compact_urls: bool,
    },
    /// Load JSON Lines or Common Crawl WET from a local file.
    Import(ingest::Import),
    /// Stream a bounded sample of November 2026 from data.commoncrawl.org.
    Seed(ingest::Seed),
    /// Register website lists without starting the crawler. With no inputs, show counts.
    Seeds {
        /// UTF-8 files with one website per line.
        files: Vec<PathBuf>,
        /// Include SIFT's built-in list of public sites.
        #[arg(long)]
        starter_sites: bool,
        #[arg(long,default_value_t=100_000)]
        max_queue: usize,
    },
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
        /// Restrict site types, for example news,science or research.
        #[arg(long,default_value="")]
        category: String,
        /// Expand unquoted Arabic terms.
        #[arg(long)]
        arabic: bool,
        /// Include excerpt support and source digest.
        #[arg(long)]
        evidence: bool,
        /// Require retained body evidence.
        #[arg(long)]
        evidence_only: bool,
        /// Suppress model endpoints for this query.
        #[arg(long)]
        lexical: bool,
        /// Prefer relevant hits that add new information.
        #[arg(long)]
        explore: bool,
        /// JSON array of 128, 256 or 512 floats in the configured embedding space.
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
    /// Take a consistent SQLite snapshot in a new destination directory.
    Backup { destination: PathBuf },
    /// Show live page counts, tiers, queue and bytes.
    Stats,
    /// Check SQLite, FTS, ID coverage and foreign keys.
    Check,
    /// Seal mutable postings, reclaim deleted slots and coalesce adjacent segments.
    Pack,
    /// Build an optional, replaceable snapshot for --mmap-segments.
    MapSegments,
    /// Perform bounded index maintenance, incremental vacuum and checkpoint.
    Maintain,
    /// Time repeated local lexical queries. Requires an existing index.
    Bench {
        #[arg(long,default_value_t=250,value_parser=clap::value_parser!(u32).range(1..=1_000_000))]
        iterations: u32,
        /// Repeat this flag for multiple queries.
        #[arg(long = "query")]
        queries: Vec<String>,
        /// Benchmark BM25 top-ten IDs only on a fully packed store.
        #[arg(long)]
        retrieval_only: bool,
    },
}

fn bench(store: &Store, iterations: u32, mut queries: Vec<String>, ids: bool) -> Result<Value> {
    if queries.is_empty() {
        queries = store.frequent_terms()?;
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
    let reader = if ids { None } else { sift::live::Reader::open(store)? };
    let mut warm_ids = Vec::new();
    let mut atlas_queries = 0usize;
    let mut first_ids = Vec::new();
    if ids {
        for i in 0..10_000 {
            let hits = query::retrieval_ids(&store.db, &queries[i % queries.len()], 10)?;
            if i == 0 { first_ids = hits.iter().map(|h|h.0).collect(); }
            std::hint::black_box(hits);
        }
    } else {
        for opts in &qs {
            let result = sift::live::search(&store.db, reader.as_ref(), opts)?;
            warm_ids.push(result["results"].as_array().context("missing bench results")?
                .iter().map(|hit|hit["id"].as_i64().context("missing ID")).collect::<Result<Vec<_>>>()?);
        }
    }
    query::reset_bound_stats();
    let mut samples = Vec::with_capacity(iterations as usize);
    let mut hits = 0;
    let start = Instant::now();
    for i in 0..iterations as usize {
        let t = Instant::now();
        if ids {
            let result = query::retrieval_ids(&store.db, &queries[i % queries.len()], 10)?;
            hits += std::hint::black_box(&result).len();
        } else {
            let result = sift::live::search(&store.db, reader.as_ref(), &qs[i % qs.len()])?;
            atlas_queries += usize::from(result["engine"]=="atlas-balanced");
            hits += result["results"].as_array().map_or(0, Vec::len);
        }
        samples.push(t.elapsed().as_secs_f64() * 1_000_000.);
    }
    let elapsed = start.elapsed().as_secs_f64();
    samples.sort_by(f64::total_cmp);
    let percentile = |p: usize| samples[(p * samples.len()).div_ceil(100) - 1];
    Ok(
        json!({"mode":if ids {"BM25 top 10 IDs"} else {"warm lexical, one client, top 10"},
        "iterations":iterations,"first_ids":first_ids,"warm_ids":warm_ids,"atlas_queries":atlas_queries,"warmup":if ids {10_000} else {qs.len()},
        "queries":queries,"results_returned":hits,"queries_per_second":iterations as f64/elapsed,
        "p50_us":percentile(50),"p95_us":percentile(95),"p99_us":percentile(99),
        "bounds":query::bound_stats(), "store":store.stats()?}),
    )
}

// The supervisor sends exactly these five arguments to the private subprocess.
// Avoid building the crawler and query command trees for each short-lived
// compiler. All other invocations, including help and errors, go through Clap.
fn worker_args(args:&[std::ffi::OsString])->Option<(&std::path::Path,u32)> {
    let [directory,path,memory,number,command]=args else {return None;};
    if directory!="--dir" || memory!="--ram-mib" || command!="snapshot-worker" {
        return None;
    }
    let dir=std::path::Path::new(path);
    let text=number.to_str()?;
    let ram=text.parse::<u32>().ok()?;
    if !dir.is_absolute() || !(32..=512).contains(&ram) || text!=ram.to_string() {
        return None;
    }
    Some((dir,ram))
}

#[cfg(test)]
#[test]
fn private_worker_requires_the_supervisors_exact_arguments() {
    use std::ffi::OsString;
    let path=std::env::current_dir().unwrap();
    let mut args=vec![OsString::from("--dir"),path.clone().into_os_string(),
        "--ram-mib".into(),"64".into(),"snapshot-worker".into()];
    assert_eq!(worker_args(&args),Some((path.as_path(),64)));
    for ram in ["31","513","-1","1.5","nan","032"] {
        args[3]=ram.into();
        assert!(worker_args(&args).is_none());
    }
    args[3]="64".into();
    args.push("--help".into());
    assert!(worker_args(&args).is_none());
    args.pop();
    args[4]="serve".into();
    assert!(worker_args(&args).is_none());
    args[4]="snapshot-worker".into();
    args[1]="--help".into();
    assert!(worker_args(&args).is_none());
}

fn run() -> Result<Value> {
    let raw=std::env::args_os().skip(1);
    if raw.len()==5 {
        let args=raw.collect::<Vec<_>>();
        if let Some((dir,ram))=worker_args(&args) {
            ingest::configure_staging(false);
            sift::segments::configure(true,false);
            crawl::configure_demand(false);
            sift::tokens::configure(false);
            sift::memory::configure(ram,1,0,server::Access::default().query_cache_mib);
            sift::live::configure(None,ram,false);
            return sift::live::worker(dir);
        }
    }
    let args = Cli::parse();
    ensure!(!args.auto.emergency_read_only || args.action.is_none(),
            "--emergency-read-only starts its own listener and cannot be combined with commands");
    ensure!(args.discovery || args.balanced || args.impact || (args.target_page_bytes.is_none() && args.premium_percent.is_none()),
        "use --discovery, --balanced or --impact with --target-page-bytes or --premium-percent");
    let force_direct = match &args.action {
        Some(Action::Compile(opts)) => opts.source.direct_pack,
        Some(Action::Import(opts)) => opts.direct_pack,
        Some(Action::Seed(opts)) => opts.direct_pack,
        _ => false,
    };
    ensure!(!args.staged || !(force_direct || args.auto.direct_pack),
        "--staged conflicts with --direct-pack");
    ensure!(!args.ram_bootstrap || matches!(&args.action, Some(Action::Import(_))),
            "--ram-bootstrap requires import");
    ingest::configure_staging(args.staged);
    sift::segments::configure(!args.no_segment_cache, args.mmap_segments);
    crawl::configure_demand(args.learn_misses);
    sift::tokens::configure(args.token_compression || args.discovery || args.balanced || args.impact);
    if args.impact {
        sift::store::density::configure_impact(args.target_page_bytes.unwrap_or(800),
            args.premium_percent.unwrap_or(3))?;
    }
    if args.balanced {
        sift::store::density::configure_balanced(args.target_page_bytes.unwrap_or(896),
            args.premium_percent.unwrap_or(3))?;
    }
    if args.no_display_cache { sift::memory::disable_display_cache(); }
    if args.discovery {
        sift::store::density::configure(args.target_page_bytes.unwrap_or(640),
            args.premium_percent.unwrap_or(3))?;
    }
    if let Some(target) = args.display_budget_bytes {
        sift::memory::set_display_budget(target);
    }
    let (readers,writers) = match &args.action {
        None => (args.auto.search_workers, 4 + if args.auto.no_seed { 0 } else { args.auto.seed_workers.min(16) }),
        Some(Action::Serve {workers,..}) => (*workers, 0),
        _ => (1, 0),
    };
    if args.balanced { sift::memory::reserve_atlas(); }
    sift::memory::configure(args.ram_mb, readers, writers, args.auto.access.query_cache_mib);
    let dir = args
        .dir
        .context("--dir <PATH> is required; no default data directory")?;
    sift::live::location::pin(&dir,args.auto.required_mount.as_deref(),args.auto.store_id.as_deref())?;
    sift::volume::workspace_target(args.auto.swap_workspace);
    sift::volume::configure(args.auto.min_disk_free,args.auto.reader_limit,args.auto.max_wal_bytes);
    ensure!(!args.compact_atlas || matches!(args.action,Some(Action::Atlas{command:sift::atlas16::Command::Refresh})),
            "--compact-atlas requires atlas refresh");
    sift::live::configure(args.snapshot_workers,args.ram_mb,args.compact_atlas);
    if let Some(Action::SnapshotWorker) = &args.action {
        return sift::live::worker(&dir);
    }
    if let Some(mib)=args.ram_positions_mib {
        ensure!(matches!(&args.action,Some(Action::Serve{..})),"--ram-positions-mib requires serve");
        sift::atlas16::exact::start(&dir,mib)?;
    }
    if args.replay_positions {
        let Some(Action::Import(opts))=&args.action else {anyhow::bail!("--replay-positions requires import");};
        ensure!(args.budget_bytes.is_none() && !args.ram_bootstrap,"replay is read-only");
        return sift::ingest::replay(&dir,opts)
    }
    if args.balanced && !args.auto.emergency_read_only && matches!(&args.action, None |
            Some(Action::Init { .. } | Action::Import(_) | Action::Crawl(_) | Action::Seed(_))) {
        if args.experimental_projection {
            sift::atlas_feed::request_projection(&dir)?;
        } else {
            sift::atlas_feed::request(&dir)?;
        }
    }
    let Some(action) = args.action else {
        return runtime::run_scheduled(&dir, args.budget_bytes, args.auto, args.snapshot_interval, args.snapshot_timeout);
    };
    if matches!(&action,Action::Atlas{command:sift::atlas16::Command::Refresh}) {
        ensure!(args.budget_bytes.is_none(), "set --max-storage with init or at startup");
        return sift::live::refresh(&dir,args.snapshot_timeout,&std::sync::atomic::AtomicBool::new(false));
    }
    if let Action::Atlas { command } = &action {
        ensure!(args.budget_bytes.is_none() && !args.discovery && !args.balanced && !args.impact
            && args.display_budget_bytes.is_none() && !args.token_compression,
            "atlas has its own profile and storage settings");
        return sift::atlas16::run(&dir, command);
    }
    if let Action::Compile(opts) = &action {
        ensure!(args.impact,"compile requires --impact");
        return sift::compile15::run(&dir,args.budget_bytes,opts);
    }
    if let Action::Tensor { command } = &action {
        ensure!(args.budget_bytes.is_none() && !args.discovery && !args.balanced && !args.impact
            && args.display_budget_bytes.is_none() && !args.token_compression,
            "tensor snapshots have their own storage options");
        return sift::tensor::run(&dir, command);
    }
    if matches!(action, Action::Stop) {
        return runtime::stop(&dir);
    }
    if let Action::Serve { bind, .. } = &action {
        args.auto.access.validate(*bind)?;
    }
    // A separate manual crawler would bypass in-memory host gates. Resizing
    // while an automatic writer is active would leave its page limit stale.
    let _owner = if args.ram_bootstrap || matches!(action, Action::Crawl(_) | Action::Pack | Action::Champions { .. } | Action::MapSegments | Action::Init {compact_urls:true}) || args.budget_bytes.is_some() {
        Some(runtime::acquire(&dir)?)
    } else {
        None
    };
    let read = matches!(
        &action,
        Action::Search { .. } | Action::Suggest { .. } | Action::Bench { .. } | Action::Stats
        | Action::Backup { .. }
    );
    let mut store = if matches!(&action, Action::Init {compact_urls:true}) {
        Store::open_compact(&dir, args.budget_bytes)?
    } else if (read || args.ram_positions_mib.is_some()) && args.budget_bytes.is_none() {
        Store::reader(&dir).context("open a SIFT store created with init or import")?
    } else {
        Store::open(&dir, args.budget_bytes)?
    };
    match action {
        Action::SnapshotWorker | Action::Compile(_) | Action::Atlas { .. } | Action::Tensor { .. } | Action::Stop => unreachable!("handled before opening a store"),
        Action::Backup { destination } => runtime::backup(&store, &destination),
        Action::Init { .. } | Action::Stats => {
            let mut info=store.stats()?;
            info["site_seeds"]=sift::seeds::stats(&store.db)?;
            Ok(info)
        }
        Action::Seeds { files, starter_sites, max_queue } => {
            if files.is_empty() && !starter_sites { sift::seeds::stats(&store.db) }
            else { sift::seeds::install(&mut store.db,&files,starter_sites,&[],max_queue) }
        }
        Action::Import(opts) if args.ram_bootstrap => ingest::ram_bootstrap(&mut store, &opts),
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
            category, arabic, evidence, evidence_only,
            lexical,
            explore,
            vector,
        } => {
            let vector = vector
                .map(|input| serde_json::from_str(&input))
                .transpose()?;
            let reader=sift::live::Reader::open(&store)?;
            sift::live::search(
                &store.db, reader.as_ref(),
                &Search {
                    q,
                    limit,
                    offset,
                    lang,
                    site,
                    category, arabic, evidence, evidence_only,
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
        Action::Check => store.check_with_report(),
        Action::Champions { source, terms, keep, reference_scores, membership_bytes, joint_bytes, evidence_bytes, phrase_bytes } =>
            sift::champions::build(&mut store, &source, terms, keep, reference_scores, membership_bytes, joint_bytes, evidence_bytes, phrase_bytes),
        Action::Pack => store.pack(),
        Action::MapSegments => sift::segments::build(&store.db),
        Action::Maintain => {
            store.maintain()?;
            store.stats()
        }
        Action::Bench {
            iterations,
            queries, retrieval_only,
        } => bench(&store, iterations, queries, retrieval_only),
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
