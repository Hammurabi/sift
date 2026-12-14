<p align="center">
  <img src="docs/banner.svg" alt="SIFT — Web search on your own disk" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Hammurabi/sift/actions/workflows/test.yml"><img alt="Build and test" src="https://github.com/Hammurabi/sift/actions/workflows/test.yml/badge.svg"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-0.2.0-141c31?logo=rust">
  <img alt="HTTP JSON API" src="https://img.shields.io/badge/API-HTTP%20%2B%20JSON-2754b3">
  <img alt="Optional vector codes" src="https://img.shields.io/badge/vector%20codes-32%20%2F%2064%20bytes-146b61">
</p>

<p align="center">
  <strong>One executable. One data directory. Zero required cloud services.</strong><br>
  <a href="#first-search">First search</a> ·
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

## First search

Download the Linux x64 or Windows x64 executable from a successful [Actions run](https://github.com/Hammurabi/sift/actions/workflows/test.yml) while its artifacts are available. Unzip it and use the executable path in place of `./target/release/sift` below. On Linux run `chmod +x ./sift` after extraction.

To build from source, use stable Rust and a native C/C++ toolchain. The executable embeds the interface and bundles SQLite. The six example documents work offline.

```sh
cargo build --release --locked
./target/release/sift --dir ./sift-data import examples/pages.jsonl
./target/release/sift --dir ./sift-data search '"solar energy" site:energy.example'
./target/release/sift --dir ./sift-data
```

Open **[127.0.0.1:8787](http://127.0.0.1:8787/)**. Try `intitle:solar`, `"after sunset"` or `الطاقة lang:ar`. Press Ctrl+C to stop. Restart with the same directory to pick up where you left off.

Every invocation requires **`--dir`**. With no subcommand SIFT creates or reopens the store and starts the web interface. Pointing at a new directory gives you an independent collection. Use a local disk and keep private data outside your source checkout.

<details>
<summary><b>Windows PowerShell</b></summary>

Install stable Rust and the MSVC C++ build tools. From the repository root run

```powershell
cargo build --release --locked
$Sift = ".\target\release\sift.exe"
$Data = Join-Path $HOME "SIFT Data"
& $Sift --dir $Data import .\examples\pages.jsonl
& $Sift --dir $Data search 'storage lang:en'
& $Sift --dir $Data
```

</details>

With the executable on your `PATH`, all further examples use `sift`. In a second terminal you can import, crawl or remove URLs while the interface is running.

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

**10,000 generated documents · 500 searches · 1 client**

| GitHub runner | Docs imported / s | Searches / s | p50 | p95 | p99 | Store |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Linux x64 | 3,382 | 651 | 1.37 ms | 2.72 ms | 2.81 ms | 10.15 MiB |
| Windows x64 | 1,542 | 361 | 3.07 ms | 4.65 ms | 6.53 ms | 10.15 MiB |

[Measured in this release build](https://github.com/Hammurabi/sift/actions/runs/49242979365). The machines and operating systems differ. Treat the rows as two independent runs. The store column includes the database and SQLite sidecar files at measurement time. Each run used 5,000 compact, 2,500 passage and 2,500 full records, with zero vectors.

Reproduce with Python 3 and the release binary. The fixture generator uses seed 83, eight topics, 113 synthetic hosts and 96 random tokens per document in addition to topic text. It checks index integrity, warms eight query shapes, then times 500 serial top-ten searches inside the Rust process. The import rate includes opening the store and excludes generating the input. Search timing includes ranking and snippets. HTTP, embedding, reranking and live web fetching are outside this measurement.

```sh
python -I tools/benchmark.py ./target/release/sift
sift --dir ./sift-data bench --iterations 500 --query 'solar' --query 'storage'
```

Run the Python benchmark with `--documents 100000` for a larger synthetic test. For capacity planning, import representative pages, measure `stats` after `maintain`, and repeat under churn. Multilingual text, vocabulary, page length, vector coverage and term positions change the answer substantially.

### CPU and HTTP

The [Linux transport test](https://github.com/Hammurabi/sift/actions/runs/49242979365) measured **665 searches/s** as the median of three 500-query runs pinned to one logical CPU. Without affinity, the median was 660. The server delivered **556 searches/s** over one persistent loopback connection and **647 searches/s** with four workers and four clients sharing the two available logical CPUs. Each HTTP configuration sent 240 requests after warmup. Reproduce with `python3 -I tools/transport.py ./target/release/sift` on Linux. These numbers describe the synthetic fixture and can vary between shared machines.

### A real archive sample

SIFT [streamed one November 2026 WET file](https://github.com/Hammurabi/sift/actions/runs/49243348863) into a fresh store. Of 21,261 eligible records, **20,955 were indexed** and 306 were duplicates. Nine additional oversized records were skipped. The integrity check passed and **only SQLite state remained**. The stored files measured 96.75 MiB including SQLite sidecars. This run had no vectors or outgoing graph edges.

| Same WET input | Live database | Bytes per retained page |
| --- | ---: | ---: |
| [0.1 baseline](https://github.com/Hammurabi/sift/actions/runs/49242274197) | 114,868,224 B | 5,482 |
| [0.2 fresh index](https://github.com/Hammurabi/sift/actions/runs/49243348863) | 100,700,160 B | 4,806 |

That is **12.3% fewer live bytes** with phrase search retained. On the new index, 96 warm searches across eight queries achieved 519 searches/s with p95 of 3.77 ms. One archive file cannot establish web-scale capacity. See [the sizing arithmetic](docs/sizing.md) and [field layout experiment](docs/ranking.md#compression-without-dropping-phrase-search).

## What would you search?

| Build | How SIFT helps |
| --- | --- |
| **A citation tool for an assistant** | Return a short list of sources with URLs, capture times and excerpts. Keep each access boundary in a separate directory. |
| **A bilingual research archive** | Put Arabic and English documents on a laptop. Search exact phrases offline, filter by language and compare different capture months in separate stores. |
| **A documentation search engine** | Seed from a project sitemap. Look up an exact error string, restrict to a release path with `inurl:` and exclude an obsolete host. |
| **A web observatory** | Collect a bounded set of public sources and run recurring crawls. Skim spends fewer requests on unchanged pages and revisits changing pages sooner. |

## Collect pages

### Start with November 2026

```sh
sift --dir ./archive seed --files 1 --limit 1000 --input-mib 256 --seed pilot-a
sift --dir ./archive stats
sift --dir ./archive search 'energy lang:eng'
```

**No WET cache.** The downloader feeds gzip data straight into the parser. SIFT commits selected records in batches and releases the input buffers. For a disposable local copy, use `import file.warc.wet.gz --discard-wet` to remove the input after a verified complete import. See [streaming and cleanup](docs/operations.md#streaming-and-cleanup) for stdin and partial imports.

`seed` streams a deterministic sample from [Common Crawl CC-MAIN-2026-47](https://www.commoncrawl.org/blog/november-2026-crawl-archive-now-available). It selects WET files by hash, reads extracted text in file order and stops at the requested limits. The compressed budget covers the manifest and declared sizes of selected objects. A file that would exceed it is skipped and sampling stops. No extracted page URL is fetched by this command. Check `indexed`, `rejected`, `stop` and `sources` in the report.

Already have data? `import` reads plain or gzipped JSON Lines and WET archives. The smallest JSON record has `url` and `text`. See the [sample records](examples/pages.jsonl) and [import limits](docs/operations.md#import).

### Keep it fresh with Skim

```sh
sift --dir ./live crawl https://example.org/ --limit 20 --workers 4 --delay-ms 2500
sift --dir ./live crawl --limit 100
```

Use public sites you are permitted to crawl and set `--user-agent` with your contact URL. The second command resumes the persisted queue. Schedule repeated runs to process due work. The server itself makes no crawl requests.

Skim reads HTML, plain text, XML sitemaps, RSS and Atom. It checks robots rules, spaces requests by site and IP, uses conditional requests, and prioritizes promising links. With default settings, revisit intervals adapt from **42 hours to 56 days**. The queue survives restarts. A single invocation is bounded by the number of URL jobs. Redirects and errors count toward that limit. Robots requests are extra.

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
| **Lexical retrieval** | SQLite FTS5 with token positions, weighted BM25 over title, body and URL, then bounded quality, freshness, SEO and authority boosts |
| **Optional semantic search** | Signed Hadamard transforms compress 256 or 512 floats into 32 or 64 bytes of code. Indexes and keys cost extra. Six indexed bands bound approximate retrieval on larger sets. |
| **Fusion** | Reciprocal rank fusion for lexical and semantic candidates, with optional reranking of up to 30 hits |
| **Serving** | Embedded web UI and a read-only loopback JSON API. Four workers by default. Model endpoints are opt-in. |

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

SIFT 0.2 is a single-machine engine. Its crawler parses bounded responses without running JavaScript or extracting PDFs. It ships without trained model weights. Supply vectors or configure [compatible model services](docs/api.md#optional-hybrid-retrieval) to enable semantic search. The original 1.5-billion-page goal and 2,500-page-per-second crawler target remain unverified. There is no measured billion-page capacity for this implementation.

## Development

```sh
cargo test --locked --release --all-targets
python -I tests/http.py ./target/release/sift
```

The tests exercise archive parsing, crawl policies, index updates, storage isolation, phrase matching, vectors, removals and the live loopback API. [GitHub Actions](https://github.com/Hammurabi/sift/actions/workflows/test.yml) builds the Linux and Windows executables and runs the benchmark.
