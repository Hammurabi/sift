<p align="center">
  <img src="docs/banner.svg" alt="SIFT — Web search on your own disk" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Hammurabi/sift/actions/workflows/test.yml"><img alt="Build and test" src="https://github.com/Hammurabi/sift/actions/workflows/test.yml/badge.svg"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-0.7.0-141c31?logo=rust">
  <img alt="HTTP JSON API" src="https://img.shields.io/badge/API-HTTP%20%2B%20JSON-2754b3">
  <img alt="Optional vector codes" src="https://img.shields.io/badge/vector%20codes-32%20%2F%2064%20bytes-146b61">
</p>

<p align="center">
  <strong>One executable. One data directory. Zero required cloud services.</strong><br>
  <a href="#packed-index">Packed index</a> ·
  <a href="#always-on-search">Always-on search</a> ·
  <a href="#first-search">First search</a> ·
  <a href="#share-on-your-lan">LAN</a> ·
  <a href="#optional-docker-for-linux">Docker</a> ·
  <a href="#javascript-pages">JavaScript</a> ·
  <a href="#performance">Performance</a> ·
  <a href="#collect-pages">Crawler</a> ·
  <a href="docs/ranking.md">Ranking</a> ·
  <a href="docs/api.md">Search API</a> ·
  <a href="docs/operations.md">Operations</a>
</p>

**SIFT** is a self-hosted search engine written in Rust. Point it at a collection of public websites, stream in a Common Crawl sample, or bring your own documents. Get a searchable index, a browser interface and a local API that can serve sources to an LLM.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/sift-dark.png">
  <img src="docs/sift-light.png" alt="SIFT search results for solar, with English and Arabic excerpts and citation controls" width="100%">
</picture>

<sub>Interface preview with the bundled example records. The browser timing here reflects a local fixture. See measured performance below.</sub>

## Packed index

[Linux and Windows builds](https://github.com/Hammurabi/sift/actions/runs/49424165298) · [Architecture](docs/index.md) · [Run the benchmarks](docs/index.md#reproduce-the-measurements)

**Exact phrase search, even where the snippet ends.** SIFT 0.7 stores repeated passages once per segment when that wins the compressed size comparison. It remembers where each copy belongs. New pages remain searchable while older pages are packed.

| During ingestion | During search |
| --- | --- |
| Compare Rice, fixed-width and combinatorial encodings | Skip segments that cannot contain a required word |
| Reuse repeated title and URL text inside short display copies | Eliminate 128-document blocks that cannot reach the current cutoff |
| Learn which URL families yield useful content for the bytes fetched | Rebuild exact offsets across shared passage boundaries |

**28 of 28 comparison queries matched** on candidate count and the ordered URLs, titles and snippets in the first ten results. One Linux logical CPU ran four alternating rounds of 200 warm lexical searches per build and phase.

| Packed corpus | Live bytes/page | Live size vs 0.6 | Searches/s | Throughput vs 0.6 | p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Web, 4,906 | 4,043 | -1.9% | 1,523 | -6.6% | 1.14 ms |
| Templates, 4,096 | 687 | -6.0% | 1,058 | +7.3% | 1.76 ms |
| Generated, 10,000 | 827 | -3.5% | 1,405 | -0.7% | 1.63 ms |

On the November 2026 Common Crawl sample, 347 shared passages represented 138,941 repeated token positions. The web index shrank 1.3%, while reading the packed collection took longer. A [repeat comparison](https://github.com/Hammurabi/sift/actions/runs/49423323563) measured a 7.5% web throughput drop. The byte figures count live database pages.

**A whole archive object** retained 20,955 web pages at **4,093 live bytes/page**. That run reached **505 searches/s** with p95 of **2.62 ms** after packing. The 1.5-billion-page goal would allow about **877 bytes per page** under the 2 TB policy, including the index and metadata. The web measurements are still well above that target.

See the [0.7 versus 0.6 comparison](https://github.com/Hammurabi/sift/actions/runs/49423718142) and the [larger consolidation checks](https://github.com/Hammurabi/sift/actions/runs/49423718090) for workloads, timings and limitations. The [capacity worksheet](docs/sizing.md) covers the 1–2 TB budget.

For an existing store, stop writers and back up the directory before the first 0.7 write. Upgrade every reader. The first write updates the schema. To convert the existing index immediately, run

```sh
sift --dir ./sift-data pack
sift --dir ./sift-data check
sift --dir ./sift-data stats
```

Automatic collection packs batches on its own. [Operations](docs/operations.md#upgrade-and-consolidate) covers migration and free-space requirements.

## JavaScript pages

[Headless browser tests](https://github.com/Hammurabi/sift/actions/runs/49421776958) · [Performance measurements](docs/rendering.md#performance)

**Three stages, one index.** Skim looks for the article in the server response, reads selected publishing data on thin pages and can send the remaining JavaScript shells to a separate Chromium worker. The engine still runs on its own. Neither Chromium nor Python is installed by the Rust build.

| Pass | What Skim reads | When it runs |
| --- | --- | --- |
| HTML | Visible text, metadata, links and crawler directives | Every eligible HTML response |
| Structured content | JSON-LD, Next.js, Nuxt and selected application data | Fewer than 240 characters of retained body text |
| Browser | Live DOM, new links and updated directives | Eligible thin script pages with the [optional isolated renderer](docs/rendering.md) |

**Headless Linux works.** The browser needs no desktop, display server or GPU. To enable all three stages with Linux containers, run this from the repository root.

```sh
docker compose -f compose.yaml -f compose.render.yaml up -d --build
```

The browser has no direct Internet connection or access to the index. Rust brokers a small number of anonymous same-origin script and JSON requests. A slow browser job returns its native fetch slot immediately in automatic mode. See [the safety boundary, limits and tests](docs/rendering.md) before enabling external JavaScript.

### Search and indexing features

- **A slow origin no longer holds up a batch.** Skim keeps live workers running, commits ready pages and refills slots from other sites. A regression test holds one request open while two other origins finish and become searchable.
- **Repeated HTTP searches reuse answers.** Each worker checks the database for commits before serving a cached result. The default budget is 8 MiB across workers. Set `--query-cache-mib 0` to turn it off.
- **Snippets favor a cluster of distinct matches.** A search for `solar storage` can surface the paragraph that connects both terms. SIFT preserves the original wording, including Arabic text.
- **Less allocation during indexing and retrieval.** Threads reuse Zstandard workspaces and prepared statements. A small compressed snippet with a known size can decode into a buffer sized for its own text.
- **Measure your collection.** Open *Index statistics* to see requests in flight, recent live throughput, cache reuse and average live bytes per page.

These changes use the existing on-disk format. Back up your store before upgrading. [How the crawler schedules work](docs/operations.md#live-scheduling-and-throughput) · [HTTP cache behavior](docs/api.md#http-result-cache) · [Passage selection](docs/ranking.md#how-sift-chooses-a-passage)

## Always-on search

With the release binary on your path, one command starts the search UI, the archive workers and the live crawler.

```powershell
sift --dir D:\SIFT --seed-workers 8 --crawl-workers 64 --max-storage 2TB
```

Open [127.0.0.1:8787](http://127.0.0.1:8787/). **This mode makes outbound requests.** The first run samples URLs from the November 2026 Common Crawl Index (CCI). Skim starts fetching public pages as soon as URLs enter the queue. You can search committed pages while other downloads are still running.

| What runs | Default with just `sift --dir ./web` |
| --- | --- |
| Search | 4 HTTP workers on loopback |
| CCI bootstrap | 4 archive workers, one pass over all selected index shards, up to 128 HTML URLs per shard |
| Live crawl | Up to 16 concurrent origins, 100,000 queue entries including revisits, 2 seconds between starts at each site |
| Refresh | Adaptive recrawls, a bounded PageRank update every 6 hours and storage maintenance every 15 minutes |
| Storage | 1 TB budget, adjustable to 2 TB. Use a volume quota for an absolute ceiling. |

When seeding finishes, the archive workers exit. **Skim keeps running.** It follows links and feeds, waits when no job is due, and returns to pages on their saved schedules. The stats panel shows the queue, seed progress, crawler activity and maintenance times. For a deployment, set `--user-agent` to a crawler identity with your contact URL.

```powershell
# In a second terminal
sift --dir D:\SIFT stats
sift --dir D:\SIFT stop
```

Restart with the same directory to resume. Completed files stay skipped. An interrupted file can replay. To **also index extracted text** from ten WET files, use `--seed-source both --seed-files 10` on the first run of a new collection. Omitting the file limit with `both` or `wet` selects the entire multi-terabyte WET archive. No archive files are cached. See [collection controls](docs/operations.md#automatic-collection) for pausing, recovery and restricted runs.

## First search

Download the Linux x64 or Windows x64 executable from a successful [Actions run](https://github.com/Hammurabi/sift/actions/workflows/test.yml) while its artifacts are available. Unzip it and use the executable path in place of `./target/release/sift` below. On Linux run `chmod +x ./sift` after extraction.

To build from source, use stable Rust and a native C/C++ toolchain. The executable embeds the interface and bundles SQLite. The six example documents work offline.

```sh
cargo build --release --locked
./target/release/sift --dir ./sift-data import examples/pages.jsonl
./target/release/sift --dir ./sift-data search '"solar energy" site:energy.example'
./target/release/sift --dir ./sift-data serve
```

Open **[127.0.0.1:8787](http://127.0.0.1:8787/)**. Try `intitle:solar`, `"after sunset"` or `الطاقة lang:ar`. Press Ctrl+C to stop. Restart with the same directory to pick up where you left off.

Every invocation requires **`--dir`**. Use `serve` for search alone. Leaving out the subcommand starts automatic collection. Pointing at a new directory gives you an independent collection. Use a local disk and keep private data outside your source checkout.

<details>
<summary><b>Windows PowerShell</b></summary>

Install stable Rust and the MSVC C++ build tools. From the repository root run

```powershell
cargo build --release --locked
$Sift = ".\target\release\sift.exe"
$Data = Join-Path $HOME "SIFT Data"
& $Sift --dir $Data import .\examples\pages.jsonl
& $Sift --dir $Data search 'storage lang:en'
& $Sift --dir $Data serve
```

</details>

With the executable on your `PATH`, all further examples use `sift`. Imports and removals work while the interface runs. A directory can have one active crawler.

## Share on your LAN

The Windows and Linux binaries run independently of Docker. Both default to **this computer only**. For other machines on a trusted LAN, replace `192.168.1.20` with the private IPv4 address assigned to your SIFT machine.

```sh
# Serve search and keep crawling
sift --dir ./web --lan --bind 192.168.1.20:8787

# Or serve an existing collection without automatic workers
sift --dir ./web serve --lan --bind 192.168.1.20:8787
```

Open `http://192.168.1.20:8787/` from a second computer. The same address serves the JSON API. Anyone who can reach this endpoint from an allowed network can read the index. SIFT has no built-in login or TLS. Restrict access to trusted clients. See the [LAN guide](docs/deployment.md#native-lan-access).

## Optional Docker for Linux

The [0.7 Linux amd64 image](https://github.com/Hammurabi/sift/actions/runs/49424165362) contains the engine and embedded UI. The separate Chromium worker and search database are excluded. The test verified a private IPv4 listener, a custom port, clean shutdown and search after container replacement.

From the repository root, choose one deployment.

```sh
# This Linux host only
docker compose up -d --build

# Or publish to a specific private IPv4 interface
SIFT_BIND_IP=192.168.1.20 docker compose up -d --build
```

Compose starts the same automatic service with the store mounted at `/data`. It keeps the data in a named volume across container replacements. Set `SIFT_SERVE_ONLY=true` for search without automatic collection, or use `SIFT_DATA_DIR=/srv/sift` for a [host directory](docs/deployment.md#choose-a-disk). Use `docker compose down` to stop the service and retain the volume.

See the [Linux deployment guide](docs/deployment.md) for the downloadable image, a dedicated disk, worker settings, safe shutdown and diagnostics.

## Relevance or Explore?

**Relevance** ranks matching pages individually. **Explore** keeps the strongest match and looks for pages that add a different angle. Open *Source details* on a result to see its capture time, storage tier, local PageRank and on-page SEO signals.

Try this on the bundled four-page link graph.

```sh
sift --dir ./demo import docs/graph.jsonl
sift --dir ./demo rank --iterations 50
sift --dir ./demo inspect https://energy.example/storage
sift --dir ./demo search storage --explore
```

PageRank uses actual followed links and redistributes dangling mass. Explore applies a geometric diversity score to up to 30 candidates. Both run without a model server. The [ranking guide](docs/ranking.md) explains the algorithm, limits and upgrade path.

## Performance

See the [0.7 packed index comparison](#packed-index) for current retrieval and storage results. The [crawler measurements](docs/rendering.md#performance) cover HTML parsing and JavaScript on synthetic pages. The search and storage results below use the named earlier builds.

**10,000 generated documents · 500 searches · 1 client**

| GitHub runner | Docs imported / s | Searches / s | p50 | p95 | p99 | Store |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Linux x64 | 5,321 | 686 | 1.04 ms | 2.61 ms | 2.69 ms | 10.16 MiB |
| Windows x64 | 2,198 | 479 | 2.31 ms | 3.63 ms | 4.74 ms | 10.16 MiB |

[Measured on the 0.4 release build](https://github.com/Hammurabi/sift/actions/runs/49277090718). The machines and operating systems differ. Treat the rows as two independent runs. The store column includes the database and SQLite sidecar files at measurement time. Each run used 5,000 compact, 2,500 passage and 2,500 full records, with zero vectors.

Reproduce with Python 3 and the release binary. The fixture generator uses seed 83, eight topics, 113 synthetic hosts and 96 random tokens per document in addition to topic text. It checks index integrity, warms eight query shapes, then times 500 serial top-ten searches inside the Rust process. The import rate includes opening the store and excludes generating the input. Search timing includes ranking and snippets. HTTP, embedding, reranking and live web fetching are outside this measurement.

```sh
python -I tools/benchmark.py ./target/release/sift
sift --dir ./sift-data bench --iterations 500 --query 'solar' --query 'storage'
```

Run the Python benchmark with `--documents 100000` for a larger synthetic test. For capacity planning, import representative pages, measure `stats` after `maintain`, and repeat under churn. Multilingual text, vocabulary, page length, vector coverage and term positions change the answer substantially.

### CPU and HTTP

The [Linux transport test](https://github.com/Hammurabi/sift/actions/runs/49277090718) measured **682 searches/s** as the median of three 500-query runs pinned to one logical CPU. Without affinity the median was 682. Both run the retrieval engine directly without HTTP caching.

**What changes when requests repeat?** The same Linux runner had 2 available logical CPUs. Clients repeated eight lexical searches over persistent loopback connections to a stable 10,000-document index. Each configuration ran three times with 240 timed requests after warmup per run. The table gives the median throughput, median p95 latency and total cache hits in the enabled runs.

| HTTP workers / clients | Cache off, searches/s | p95 | Cache on, searches/s | p95 | Hits / requests |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 / 1 | 565 | 2.93 ms | 5,077 | 0.21 ms | 720 / 720 |
| 4 / 4 | 664 | 11.63 ms | 4,620 | 1.82 ms | 697 / 720 |

Cached throughput measures reuse of previously computed results. Unique queries and frequent writes can yield far lower reuse. Run `python3 -I tools/transport.py ./target/release/sift` on Linux to reproduce both cases.

### What changed from 0.3.1?

A [separate side-by-side run](https://github.com/Hammurabi/sift/actions/runs/49278352127) pinned both Linux binaries to the same logical CPU. Four rounds alternated which binary went first. Each round imported the same 10,000 documents into a new store, checked integrity, warmed the eight queries and timed 1,000 direct searches per version with the HTTP cache out of the picture.

| Median on that runner | 0.3.1 | 0.4.0 |
| --- | ---: | ---: |
| Documents imported per second | 4,257 | 5,329 |
| Direct searches per second | 481 | 496 |
| p95 latency | 3.64 ms | 3.56 ms |
| Store on disk | 10,649,600 B | 10,649,600 B |

**Import throughput rose 25.2%.** Direct search throughput rose 3.2% in this run, a small difference given the variation between rounds. The two builds returned the same 73 URL positions across eight top-ten lists. This checks for a ranking change on the fixture. It does not measure relevance across the web.

In a [separate storage test](https://github.com/Hammurabi/sift/actions/runs/49277090718), reusing Zstandard contexts raised compression from 131,113 to 165,164 records/s and decompression from 272,049 to 426,046 records/s on 8,192 short synthetic records. Those rates isolate the codec and exclude indexing.

To repeat the comparison, run the [comparison workflow](https://github.com/Hammurabi/sift/actions/workflows/compare.yml) while both recent successful Linux artifacts are available, or use your own release binaries on Linux.

```sh
python3 -I .github/check_versions.py ./previous/sift ./target/release/sift
```

### From first URL to restart

In the [0.4 network test](https://github.com/Hammurabi/sift/actions/runs/49276270187), two CCI prefixes supplied **16 URLs** and one WET object supplied **21,519 eligible records**. The service retained **21,009 searchable pages**. The queue held 24 URLs, including eight from WET. Two archive workers were observed active together. Restarting skipped all three completed inputs. The only files left were SQLite state and the collector lock.

The test kept live requests disabled for those archive URLs. A separate empty store fetched a single public example, served a matching result and saved a revisit deadline. This checks the workflow without benchmarking live crawl speed.

### Archive storage comparison

SIFT 0.2 [streamed one November 2026 WET file](https://github.com/Hammurabi/sift/actions/runs/49243348863) into a fresh store. Of 21,261 eligible records, **20,955 were indexed** and 306 were duplicates. Nine additional oversized records were skipped. The integrity check passed and **only SQLite state remained**. The stored files measured 96.75 MiB including SQLite sidecars. This run had no vectors or outgoing graph edges.

| Same WET input | Live database | Bytes per retained page |
| --- | ---: | ---: |
| [0.1 baseline](https://github.com/Hammurabi/sift/actions/runs/49242274197) | 114,868,224 B | 5,482 |
| [0.2 fresh index](https://github.com/Hammurabi/sift/actions/runs/49243348863) | 100,700,160 B | 4,806 |

That is **12.3% fewer live bytes** with phrase search retained. On the 0.2 index, 96 warm searches across eight queries achieved 519 searches/s with p95 of 3.77 ms. One archive file cannot establish web-scale capacity. See [the sizing arithmetic](docs/sizing.md) and [field layout experiment](docs/ranking.md#compression-without-dropping-phrase-search).

## What would you search?

| Build | How SIFT helps |
| --- | --- |
| **A citation tool for an assistant** | Return a short list of sources with URLs, capture times and excerpts. Keep each access boundary in a separate directory. |
| **A bilingual research archive** | Put Arabic and English documents on a laptop. Search exact phrases offline, filter by language and compare different capture months in separate stores. |
| **A documentation search engine** | Seed from a project sitemap. Look up an exact error string, restrict to a release path with `inurl:` and exclude an obsolete host. |
| **A web observatory** | Collect a bounded set of public sources and run recurring crawls. Skim spends fewer requests on unchanged pages and revisits changing pages sooner. |

## Collect pages

### Run a single WET import

```sh
sift --dir ./archive seed --files 1 --limit 1000 --input-mib 256 --seed pilot-a
sift --dir ./archive stats
sift --dir ./archive search 'energy lang:eng'
```

**No WET cache.** The downloader feeds gzip data straight into the parser. SIFT commits selected records in batches and releases the input buffers. For a disposable local copy, use `import file.warc.wet.gz --discard-wet` to remove the input after a verified complete import. See [streaming and cleanup](docs/operations.md#streaming-and-cleanup) for stdin and partial imports.

`seed` streams a deterministic sample from [Common Crawl CC-MAIN-2026-47](https://www.commoncrawl.org/blog/november-2026-crawl-archive-now-available). It selects WET files by hash, reads extracted text in file order and stops at the requested limits. The compressed budget covers the manifest and declared sizes of selected objects. A file that would exceed it is skipped and sampling stops. No extracted page URL is fetched by this command. Check `indexed`, `rejected`, `stop` and `sources` in the report.

Already have data? `import` reads plain or gzipped JSON Lines and WET archives. The smallest JSON record has `url` and `text`. See the [sample records](examples/pages.jsonl) and [import limits](docs/operations.md#import).

### Run a bounded Skim job

```sh
sift --dir ./live crawl https://example.org/ --limit 20 --workers 4 --delay-ms 2500
sift --dir ./live crawl --limit 100
```

Use public sites you are permitted to crawl and set `--user-agent` with your contact URL. The second command resumes the persisted queue. For continuous collection from your own starting URLs, run `sift --dir ./live --no-seed --start-url https://example.org/`. The explicit `serve` command only serves search.

Skim reads HTML, plain text, XML sitemaps, RSS and Atom. It checks robots rules, spaces requests by site and IP, uses conditional requests, and prioritizes promising links. With default settings, revisit intervals adapt from **42 hours to 56 days**. The queue survives restarts. The manual `crawl` command stops at its URL job limit. Redirects and errors count toward that limit. Robots requests are extra.

## Give an LLM a search tool

```sh
curl -sS http://127.0.0.1:8787/api/search \
  -H 'Content-Type: application/json' \
  -d '{"q":"storage","site":"energy.example","limit":3,"lexical":true}'
```

The response includes ranked hits, source URLs, snippets, timestamps, response time and model warnings. Use the [function definition](docs/search-tool.json) and [Python adapter](docs/api.md#connect-a-language-model) to connect an agent. Treat retrieved text as untrusted data. Check that the actual excerpt supports a claim before citing it.

## Under the hood

| Stage | Implementation |
| --- | --- |
| **Admission** | Canonical URLs, BLAKE3 hashes of whitespace-normalized bodies, capture ordering and persistent URL suppression |
| **Lexical retrieval** | [Compressed positional segments](docs/index.md) and a writable FTS5 tail, global weighted BM25 over title, body and URL, then bounded quality, freshness, SEO and authority boosts |
| **Optional semantic search** | Signed Hadamard transforms compress 256 or 512 floats into 32 or 64 bytes of code. Indexes and keys cost extra. Six indexed bands bound approximate retrieval on larger sets. |
| **Fusion** | Reciprocal rank fusion for lexical and semantic candidates, with optional reranking of up to 30 hits |
| **Serving** | Embedded web UI and a read-only JSON API with optional LAN access. Four workers by default. Model endpoints are opt-in. |

**Three retention tiers share the same positional index.** A quoted phrase can match the end of a document even when the display copy is short.

| Tier | Text retained for display, before Zstandard compression |
| --- | --- |
| `full` | Entire accepted text |
| `passage` | First 1,536 UTF-8 bytes, rounded to a character boundary |
| `compact` | Up to 240 bytes of description or opening text |

SIFT never invents missing excerpts. Compact results may match a passage that the stored snippet cannot show. For evidence-heavy collections choose `--tier full` at import time. Retention controls the display copy. Searchable terms still survive in the index, so strip sensitive text **before** ingestion.

### Set a disk budget

```sh
sift --dir ./sift-data init --budget-bytes 2000000000000
sift --dir ./sift-data stats
sift --dir ./sift-data maintain
sift --dir ./sift-data check
```

The default budget is **1 TB** and the maximum is **2 TB**, in decimal bytes. The main database can occupy 70% of the budget. The remaining space provides room for the write-ahead log and maintenance. Near capacity, admission compares quality against estimated storage cost and can replace a lower-value page or stop. For a permanent physical ceiling, enforce a quota or use a dedicated volume. Use the [capacity worksheet](docs/sizing.md) to size a real corpus. See [backup, removal and recovery](docs/operations.md).

## Scope of this release

SIFT 0.7 is a single-machine engine. Its native crawler handles HTML and structured content. A separate sandboxed Linux worker can run JavaScript. PDF extraction is unsupported. It ships without trained model weights. Supply vectors or configure [compatible model services](docs/api.md#optional-hybrid-retrieval) to enable semantic search. The original 1.5-billion-page goal and 2,500-page-per-second crawler target remain unverified. There is no measured billion-page capacity for this implementation.

## Development

```sh
cargo test --locked --release --all-targets
python -I tests/packed.py ./target/release/sift
python -I tests/sharing.py ./target/release/sift
python -I tests/http.py ./target/release/sift
python -I tests/cache.py ./target/release/sift
python -I tests/runtime.py ./target/release/sift
```

The offline tests cover archive parsing, crawl policies, index updates, storage isolation, phrase matching, vectors, removals, concurrent search, shutdown and crash recovery. A separate [web smoke test](https://github.com/Hammurabi/sift/actions/workflows/web.yml) samples November CCI and WET files with live crawling paused, then uses a fresh store to check a single public example. [GitHub Actions](https://github.com/Hammurabi/sift/actions/workflows/test.yml) builds the Linux and Windows executables and runs the benchmark.
