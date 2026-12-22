mod crawl;
mod dumps;
mod embed;
mod eval;
mod html;
mod import;
mod index;
mod net;
mod query;
mod queue;
mod rans;
mod render;
mod robots;
mod segment;
mod server;
mod sources;
mod squeeze;
mod store;
mod tokens;
mod words;

use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::{Path, PathBuf}, sync::{atomic::{AtomicBool, Ordering::SeqCst}, Arc, Mutex}, time::Duration};

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(name = "sift", version, about = "Passage search over curated sources", after_help = "With no command, SIFT crawls the approved sites and serves search.")]
struct Cli {
    /// Folder for the index, page table and language model
    #[arg(long, global = true, default_value = "sift-data")]
    dir: PathBuf,
    /// Use these site lists instead of the built-in ones: JSON with `categories`, or CSV with a `domain` column. Repeat to combine
    #[arg(long, global = true, value_name = "FILE")]
    sources: Vec<PathBuf>,
    /// Folder with model.safetensors and tokenizer.json. Downloaded into --dir by default
    #[arg(long, global = true, value_name = "PATH")]
    model: Option<PathBuf>,
    /// Memory for building the index, in MB
    #[arg(long, global = true, default_value_t = 512)]
    ram_mb: usize,
    #[command(flatten)]
    run: Run,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(clap::Args)]
struct Run {
    /// Address for the search page. Use the machine's LAN address to share it
    #[arg(long, global = true, default_value = "127.0.0.1:8787")]
    bind: SocketAddr,
    /// Sites fetched at the same time. Each site still gets one request at a time
    #[arg(long, visible_alias = "crawl-workers", global = true, default_value_t = 256)]
    workers: usize,
    /// Processor threads for reading pages and building the index. 0 uses every core
    #[arg(long, global = true, default_value_t = 0)]
    threads: usize,
    /// Chromium or Chrome for pages that need JavaScript: auto, off, or a path
    #[arg(long, global = true, default_value = "auto")]
    browser: String,
    /// Pages open in the browser at the same time. 0 uses half the cores, at most 16
    #[arg(long, global = true, default_value_t = 0)]
    render_workers: usize,
    /// Wikipedia languages loaded while crawling, comma separated, or none
    #[arg(long, global = true, default_value = "ckb,ku,ar,arz,en")]
    wikipedia: String,
    /// Research papers from OpenAlex loaded while crawling need this many citations
    #[arg(long, global = true, default_value_t = 10)]
    openalex_min_citations: u64,
    /// Do not load OpenAlex while crawling
    #[arg(long, global = true)]
    no_openalex: bool,
    /// Do not load arXiv abstracts while crawling
    #[arg(long, global = true)]
    no_arxiv: bool,
    /// Do not load PubMed abstracts while crawling
    #[arg(long, global = true)]
    no_pubmed: bool,
    /// Do not load Stack Exchange questions and answers while crawling
    #[arg(long, global = true)]
    no_stackexchange: bool,
    /// Stack Exchange questions and answers need at least this score
    #[arg(long, global = true, default_value_t = 1)]
    stackexchange_min_score: i64,
    /// Do not load Project Gutenberg books while crawling
    #[arg(long, global = true)]
    no_gutenberg: bool,
    /// Pause between requests to one site, in milliseconds
    #[arg(long, global = true, default_value_t = 1_500)]
    delay_ms: u64,
    /// Stop crawling at this size, for example 500GB or 2TB
    #[arg(long, global = true, default_value = "100GB", value_parser = bytes)]
    max_storage: u64,
    /// Always leave this much of the disk free
    #[arg(long, global = true, default_value = "20GB", value_parser = bytes)]
    min_disk_free: u64,
    /// How the crawler introduces itself. Add a contact page
    #[arg(long, global = true, default_value = "SkimBot/0.4")]
    user_agent: String,
    /// Stop crawling after this many fetches
    #[arg(long, global = true, default_value_t = usize::MAX, hide_default_value = true)]
    max_fetches: usize,
}

#[derive(Subcommand)]
enum Action {
    /// Serve search without crawling
    Serve,
    /// Crawl without serving search
    Crawl,
    /// Load research papers from the OpenAlex snapshot
    Openalex {
        /// Skip papers cited fewer times than this
        #[arg(long, default_value_t = 10)]
        min_citations: u64,
        /// Stop after adding this many
        #[arg(long, default_value_t = 1_000_000)]
        limit: usize,
    },
    /// Load Wikipedia in one language, for example en, ar or ckb
    Wikipedia {
        lang: String,
        /// Stop after adding this many
        #[arg(long, default_value_t = usize::MAX, hide_default_value = true)]
        limit: usize,
    },
    /// Load arXiv abstracts through arXiv's OAI-PMH interface
    Arxiv {
        /// Stop after adding this many
        #[arg(long, default_value_t = usize::MAX, hide_default_value = true)]
        limit: usize,
    },
    /// Load PubMed abstracts from the NIH baseline and update files
    Pubmed {
        /// Stop after adding this many
        #[arg(long, default_value_t = usize::MAX, hide_default_value = true)]
        limit: usize,
    },
    /// Load the Stack Exchange sites in the source list from their data dump
    Stackexchange {
        /// Stop after adding this many
        #[arg(long, default_value_t = usize::MAX, hide_default_value = true)]
        limit: usize,
    },
    /// Load Project Gutenberg books from Gutenberg's mirror
    Gutenberg {
        /// Stop after adding this many
        #[arg(long, default_value_t = usize::MAX, hide_default_value = true)]
        limit: usize,
    },
    /// Load a JSON Lines file with url, title and text
    Import { file: PathBuf },
    /// Search from the terminal, with the same operators as the search page, such as site:who.int
    Search {
        query: String,
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Print every stored page as JSON Lines, with all passages
    Export,
    /// Show what the crawler reads from one web page, running its JavaScript if needed
    Page { url: String },
    /// Show how much is indexed
    Stats,
    /// Show the approved sites and their trust
    Sites,
    /// Measure search quality on a judged data set in BEIR format
    Eval { data: PathBuf },
}

fn bytes(s: &str) -> Result<u64, String> {
    let s = s.trim().to_ascii_uppercase();
    let at = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let n: f64 = s[..at].parse().map_err(|_| "use a size such as 500GB or 2TB".to_owned())?;
    let unit = match s[at..].trim() {
        "" | "B" => 1.0, "MB" => 1e6, "GB" => 1e9, "TB" => 1e12,
        "MIB" => 1048576.0, "GIB" => 1073741824.0, "TIB" => 1099511627776.0,
        _ => return Err("use MB, GB or TB".into()),
    };
    Ok((n * unit) as u64)
}

fn open_browser(run: &Run) -> Option<Arc<render::Browser>> {
    match render::find(&run.browser) {
        Some(p) => match render::Browser::open(p.clone(), &net::header(&run.user_agent), if run.render_workers == 0 { (std::thread::available_parallelism().map_or(4, |n| n.get()) / 2).clamp(2, 16) } else { run.render_workers }) {
            Ok(b) => { eprintln!("Pages that need JavaScript open in {}, {} at a time", p.display(), b.slots()); Some(Arc::new(b)) }
            Err(e) => { eprintln!("Could not start {}: {e:#}. Pages are read without running their JavaScript", p.display()); None }
        },
        None if run.browser == "auto" => {
            eprintln!("No Chromium or Chrome found, so pages are read without running their JavaScript. Install one, for example with: sudo apt install chromium-browser");
            None
        }
        None => None,
    }
}

fn main() {
    if let Err(e) = real() {
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

fn real() -> Result<()> {
    let cli = Cli::parse();
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let threads = if cli.run.threads == 0 { cores } else { cli.run.threads };
    rayon::ThreadPoolBuilder::new().num_threads(threads).build_global()?;
    let sources = if cli.sources.is_empty() { sources::Sources::bundled()? } else {
        let texts = cli.sources.iter().map(|p| {
            let csv = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("csv"));
            Ok((csv, std::fs::read_to_string(p).with_context(|| format!("read {}", p.display()))?))
        }).collect::<Result<Vec<_>>>()?;
        sources::Sources::read(&texts).with_context(|| format!("read {}", cli.sources.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")))?
    };
    let sources = Arc::new(sources);
    if let Some(Action::Sites) = cli.action {
        for s in &sources.sites { println!("{:>3}  {:<8} {}", s.trust, s.method, s.name); }
        return Ok(());
    }
    let dir: &Path = &cli.dir;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    ensure!(!dir.join("sift.db").exists(), "{} belongs to an older SIFT version, choose a new folder", dir.display());
    ensure!(!dir.join("passages").exists(), "{} was written by an earlier 0.27 alpha. Run `export` with that version, then `import` the file into a new folder", dir.display());
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let reading = matches!(cli.action, Some(Action::Search { .. } | Action::Stats | Action::Export | Action::Eval { .. } | Action::Page { .. }));
    ctrlc::set_handler(move || {
        if reading || flag.swap(true, SeqCst) { std::process::exit(130); }
        eprintln!("Saving and stopping. Press Ctrl+C again to quit at once");
    })?;
    let own = dir.join("model");
    let at = cli.model.as_deref().unwrap_or(&own);
    if cli.model.is_none() { embed::download(at)?; }
    let model = Arc::new(embed::Embedder::open(at)?);
    if let Some(Action::Eval { data }) = &cli.action { return eval::run(dir, data, model, &sources); }
    let index = Arc::new(index::Index::open(&dir.join("index"))?);
    let loading = match &cli.action {
        Some(Action::Openalex { limit, .. } | Action::Wikipedia { limit, .. } | Action::Arxiv { limit } | Action::Pubmed { limit } | Action::Stackexchange { limit } | Action::Gutenberg { limit }) => Some(*limit),
        Some(Action::Import { .. }) => Some(usize::MAX),
        _ => None,
    };
    if let Some(limit) = loading {
        let mut l = import::Loader::new(store::Writer::open(dir, index, cli.ram_mb)?, &model, &sources, stop, limit);
        l.scratch = dir.join("tmp");
        let result = match &cli.action {
            Some(Action::Openalex { min_citations, .. }) => l.openalex(*min_citations),
            Some(Action::Wikipedia { lang, .. }) => l.wikipedia(lang),
            Some(Action::Arxiv { .. }) => l.arxiv(),
            Some(Action::Pubmed { .. }) => l.pubmed(),
            Some(Action::Stackexchange { .. }) => l.stackexchange(cli.run.stackexchange_min_score),
            Some(Action::Gutenberg { .. }) => l.gutenberg(),
            Some(Action::Import { file }) => l.jsonl(file),
            _ => Ok(()),
        };
        let n = l.kept;
        l.sink.finish()?;
        println!("Added {n} pages");
        return result;
    }
    let crawling = matches!(cli.action, None | Some(Action::Crawl));
    let writer = crawling.then(|| store::Writer::open(dir, index.clone(), cli.ram_mb)).transpose()?;
    let reader = Arc::new(store::Reader::new(dir, index.clone(), model.clone(), sources.clone())?);
    match &cli.action {
        Some(Action::Search { query, limit }) => {
            let ask = query::Ask::parse(query).map_err(anyhow::Error::msg)?;
            let mut found = reader.search(&ask, *limit, 0, index::Mode::Hybrid, true)?;
            found.query = query.clone();
            println!("{}", serde_json::to_string_pretty(&found)?);
            return Ok(());
        }
        Some(Action::Export) => {
            let n = reader.export(std::io::BufWriter::new(std::io::stdout().lock()))?;
            eprintln!("{n} pages");
            return Ok(());
        }
        Some(Action::Stats) => {
            let (p, q) = reader.counts()?;
            let now = index.snapshot();
            println!("{p} pages, {} passages, {q} known URLs", now.passages());
            let file = |f: &str| std::fs::metadata(dir.join(f)).map_or(0, |m| m.len());
            let mut sizes = vec![("page text", file("text.db")), ("page table and URLs", file("pages.db"))];
            for s in now.segments() {
                for (name, n) in s.sizes() {
                    match sizes.iter_mut().find(|x| x.0 == name) { Some(x) => x.1 += n as u64, None => sizes.push((name, n as u64)) }
                }
            }
            sizes.push(("total", sizes.iter().map(|x| x.1).sum()));
            for (name, n) in sizes { println!("{name:<20} {:>9.1} MB {:>7} bytes per page", n as f64 / 1e6, n / p.max(1) as u64); }
            return Ok(());
        }
        _ => {}
    }
    // Unpacking the page model takes a moment, so do it before the first search.
    squeeze::model();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().max_blocking_threads(threads * 2).build()?;
    if let Some(Action::Page { url }) = &cli.action {
        let browser = open_browser(&cli.run);
        return rt.block_on(crawl::show(&cli.run.user_agent, sources.clone(), model.clone(), browser, url));
    }
    let progress: crawl::Shared = Arc::new(Mutex::new(crawl::Progress { state: "off".into(), ..Default::default() }));
    let mut job = None;
    if let Some(w) = writer {
        let browser = open_browser(&cli.run);
        let plan = import::Plan {
            wikipedia: cli.run.wikipedia.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty() && s != "none").collect(),
            openalex: (!cli.run.no_openalex).then_some(cli.run.openalex_min_citations),
            arxiv: !cli.run.no_arxiv, pubmed: !cli.run.no_pubmed, gutenberg: !cli.run.no_gutenberg,
            stackexchange: (!cli.run.no_stackexchange).then_some(cli.run.stackexchange_min_score),
            room: (cli.run.max_storage, cli.run.min_disk_free),
        };
        let bulk = plan.any().then(|| import::background(dir, model.clone(), sources.clone(), stop.clone(), plan)).transpose()?;
        let cfg = crawl::Config {
            dir: dir.to_owned(), agent: cli.run.user_agent.clone(), workers: cli.run.workers.clamp(1, 10_000),
            delay: Duration::from_millis(cli.run.delay_ms.clamp(500, 60_000)),
            max_bytes: cli.run.max_storage, min_free: cli.run.min_disk_free, limit: cli.run.max_fetches, browser, bulk,
        };
        let (s, m, h, p, f) = (sources.clone(), model.clone(), rt.handle().clone(), progress.clone(), stop.clone());
        job = Some(std::thread::spawn(move || crawl::run(cfg, s, m, w, h, p, f)));
    }
    let mut served = Ok(());
    if !matches!(cli.action, Some(Action::Crawl)) {
        let app = Arc::new(server::App { reader, progress, counts: Mutex::default(), pages: Mutex::default(), gate: tokio::sync::Semaphore::new(threads) });
        let f = stop.clone();
        let quit = async move { while !f.load(SeqCst) { tokio::time::sleep(Duration::from_millis(200)).await; } };
        served = rt.block_on(server::serve(cli.run.bind, app, quit));
        // A server that could not start should not leave a silent crawler behind.
        stop.store(true, SeqCst);
    }
    if let Some(j) = job { j.join().map_err(|_| anyhow::anyhow!("the crawler crashed"))??; }
    rt.shutdown_timeout(Duration::from_secs(2));
    served
}
