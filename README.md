<p align="center">
  <img src="docs/banner.svg" alt="SIFT — Web search on your own disk" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Hammurabi/sift/actions/workflows/test.yml"><img alt="Build and test" src="https://github.com/Hammurabi/sift/actions/workflows/test.yml/badge.svg"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-0.8.0-141c31?logo=rust">
  <img alt="HTTP JSON API" src="https://img.shields.io/badge/API-HTTP%20%2B%20JSON-2754b3">
  <img alt="Optional vector codes" src="https://img.shields.io/badge/vector%20codes-32%20%2F%2064%20bytes-146b61">
</p>

<p align="center">
  <a href="#first-search">First search</a> ·
  <a href="#collect-the-web">Crawling</a> ·
  <a href="#memory-and-ssd-writes">RAM and SSD</a> ·
  <a href="#search-performance">Benchmarks</a> ·
  <a href="docs/api.md">API</a> ·
  <a href="docs/deployment.md">Deployment</a>
</p>

**SIFT is a self-hosted web search engine in Rust.** Give it a directory and you get a crawler, a positional index, a search UI and a JSON API. You can start with six documents on a laptop or let it follow links and refresh a collection while you search.

Try it as an offline Arabic and English research library, a documentation search box or a source finder for a language model. The same executable runs on Windows and Linux. Docker, Chromium and model servers are optional.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/sift-dark.png">
  <img src="docs/sift-light.png" alt="SIFT search results for solar, with English and Arabic excerpts and citation controls" width="100%">
</picture>

<sub>The bundled example collection. Interface timings depend on your machine.</sub>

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

The remaining examples assume `sift` is on your `PATH`.

> **Upgrading an existing collection?** Stop all processes and back up the directory before the first 0.8 write. Upgrade every reader together. Version 0.8 can search 0.7 segments in place. [Upgrade and recovery](docs/index.md#packing-an-existing-directory)

## Collect the web

```powershell
sift --dir D:\SIFT --max-storage 2TB --ram-mb 8192 --seed-workers 4 --crawl-workers 16
```

This command makes outbound requests. Four workers sample the November 2026 Common Crawl URL index once. **Skim**, the live crawler, starts as soon as the first URLs arrive. It honors robots rules, spaces requests by site and IP, discovers links and feeds, and schedules revisits based on how often a page changes. After the archive workers exit, Skim keeps running.

```mermaid
flowchart TD
    C["Common Crawl URL index"] --> Q["Persistent crawl queue"]
    S["Sitemaps and feeds"] --> Q
    Q --> H["Fetch and parse HTML"]
    H -->|Thin page| J["Read structured data"]
    J -->|Still a shell| B["Optional isolated Chromium"]
    H -->|Article| D["Deduplicate and index"]
    J -->|Article| D
    B --> D
    W["Stream WET or JSONL"] --> D
    D -->|Discoveries and revisits| Q
    D --> F["Searchable FTS5 tail"]
    F -->|Pack| P["Compressed segments"]
    F --> R["Ranked results"]
    P --> R
```

For a public crawl, set `--user-agent` with a contact URL. Use `--no-seed --start-url https://example.org/` to start from a chosen site. Check progress with `sift --dir D:\SIFT stats` and stop with `sift --dir D:\SIFT stop`. Restarting with the same directory resumes the saved queue. [Collection controls](docs/operations.md#automatic-collection) · [Headless Linux renderer](docs/rendering.md)

### Start with extracted web text

```sh
sift --dir ./archive seed --files 1 --limit 1000 --input-mib 256 --seed pilot-a
sift --dir ./archive search 'energy lang:eng'
```

`seed` reads [Common Crawl WET](https://www.commoncrawl.org/blog/november-2026-crawl-archive-now-available) directly from a compressed stream. The file count limits the whole job. Only selected page data enters SIFT. **No downloaded WET file is kept.** To remove a local input you already own after verified, complete ingestion, use [`--discard-wet`](docs/operations.md#streaming-and-cleanup).

## Memory and SSD writes

```sh
sift --dir ./web --ram-mb 4096 --query-cache-mib 64 --wal-mib-per-hour 512
```

| Setting | Default | What changes |
| --- | ---: | --- |
| `--ram-mb` | 1,024 MiB | Shares a process budget across SQLite, dictionaries, segment maps, score caches, packing and import batches. |
| `--query-cache-mib` | 8 MiB | Caches HTTP responses across workers, capped at 5% of the RAM target. Set zero for no response cache. |
| `--wal-mib-per-hour` | 0 | Monitors automatic collection. A positive value delays new work when SQLite writes run ahead of budget. |
| `--max-storage` | 1 TB | Sets the persistent operating budget, up to 2 TB. Reserves room for the journal and consolidation. |

The RAM target applies to managed allocations. Leave room for transient buffers, the OS and any separate browser. Write pacing allows in-flight work to finish, so a large archive object can exceed the hourly target. [Memory plan](docs/operations.md#memory-budget) · [Write pacing](docs/operations.md#write-pacing)

![Linux process write volume for the same import and update cycle in SIFT 0.7 and 0.8](docs/writes.svg)

The [paired write test](docs/performance.md#write-volume) recorded **45.8% less data written** across a complete cycle. Larger import batches accounted for most of it. Initial packing and repacking together wrote 1.5% more. The live crawler groups ready responses into transactions and routine maintenance reuses free pages. Linux process counters cannot predict a drive's lifetime.

## Search performance

![Warm top-ten result pages per second in SIFT 0.6 and 0.8 across three collections](docs/full-search.svg)

On 4,906 pages from Common Crawl, **packed search rose from 2,298 to 5,232 queries/s**. The 95th percentile fell from 0.753 to 0.284 ms. All 28 test queries across three collections kept their candidate counts and ordered URLs, titles and excerpts.

The gain depends on the packed index. On the web sample immediately after import, throughput was essentially flat at 1,216 versus 1,209 queries/s. For a finished small import, run `sift --dir ./archive pack` once. Larger collections seal batches in the background.

### What clients see

These are separate [service measurements](docs/performance.md#process-startup-and-concurrent-ingestion) against **0.7**, using 10,000 generated pages. Four clients and four HTTP workers shared two logical CPUs, with the HTTP response cache disabled.

| Search workload | 0.7 queries/s | 0.8 queries/s | 0.8 p95 |
| --- | ---: | ---: | ---: |
| Fresh CLI process, one CPU | 175 | 175 | 7.44 ms |
| Warm engine, one CPU | 1,170 | 2,826 | 1.08 ms |
| HTTP on a stable collection | 1,049 | 1,903 | 4.59 ms |
| HTTP while importing 4,096 pages | 553 | 1,173 | 8.03 ms |

### SIFT, Lucene and SQLite FTS5

![Same-run comparison of SIFT, Lucene and SQLite, returning ten document IDs](docs/engines.svg)

**Lucene led on throughput and p95. SIFT had the lowest p99.** The [comparison harness](benchmarks/engines.py) gave all three engines the same 50,000 synthetic bodies and 20 queries on one logical CPU. Each trial warmed 10,000 searches before timing 5,000.

The chart stops at ten ranked **IDs**. It excludes snippets, HTTP and response caches. The APIs and scoring implementations differ. The harness checks counts and a known set of IDs. These timings describe retrieval speed on this fixture. [Ranges, versions and limitations](docs/performance.md#cross-engine-retrieval)

<details>
<summary><b>Published benchmarks from other projects</b></summary>

![Published mean and p99 latency for top-1,000 union queries in PISA, Lucene and Tantivy](docs/published.svg)

Source — [PISA, SIGIR 2025, Search Benchmark, the Game](https://pisa-engine.github.io/static/SIGIR2025-2.pdf#page=20). This experiment measured union queries returning up to 1,000 results on a different corpus and machine. It did not include SIFT. Comparing those times directly with the top-ten figure above would conflate two different workloads.

</details>

### Storage at web scale

On a complete Common Crawl object, 20,955 pages occupied **84.83 MB** of live database space after packing. That averages **4,048 bytes per page**. At the point where a 2 TB store starts comparing incoming pages for replacement, 1.5 billion pages would require about **877 bytes each**. SIFT has yet to reach that density on web data.

[Capacity worksheet](docs/sizing.md) · [Test methodology and raw logs](docs/performance.md)

## How ranking works

A page enters the writable index immediately after its batch commits. As the collection grows, SIFT seals batches into compressed segments. **Exact phrases still work outside the saved snippet.** The index keeps the original token positions.

The first pass scores lexical matches with BM25. SIFT can skip an entire block if the best possible score falls below the current cutoff. In the next pass, one cached byte per known candidate bounds its quality, freshness, SEO and PageRank multiplier. The engine reads exact values for any page that could still win, including ties.

![Illustration of the exact top-two score cutoff](docs/bounds.svg)

During packing, SIFT treats adjacent word pairs as a sparse three-dimensional array indexed by document, left word and right word. Four minimum hashes per document propose an order that puts similar passages together. The writer compares the compressed sizes, including the cost of restoring public IDs, and changes the layout only when the saving clears a minimum threshold. [Index math and storage format](docs/index.md)

Use **Explore** when ten similar results tell you the same thing. It keeps the strongest match and selects additional pages for coverage. Try the four-page graph and inspect which signals contributed to a result.

```sh
sift --dir ./demo import docs/graph.jsonl
sift --dir ./demo rank --iterations 50
sift --dir ./demo inspect https://energy.example/storage
sift --dir ./demo search storage --explore
```

[Ranking and snippets](docs/ranking.md) · [Query operators](docs/api.md#query-language) · [Optional embeddings and reranking](docs/api.md#optional-hybrid-retrieval)

## Give an LLM a search tool

```sh
curl -sS http://127.0.0.1:8787/api/search \
  -H 'Content-Type: application/json' \
  -d '{"q":"storage","site":"energy.example","limit":3,"lexical":true}'
```

The response includes ranked hits, source URLs, snippets, timestamps, response time and model warnings. Use the [function definition](docs/search-tool.json) and [Python adapter](docs/api.md#connect-a-language-model) to connect an agent. Treat retrieved text as untrusted data. Check that the actual excerpt supports a claim before citing it.

## Deployment

By default, only the current computer can connect. For search on a trusted LAN, use the machine's private IPv4 address. The service has no built-in authentication or TLS. Restrict access to trusted clients.

```sh
sift --dir ./web serve --lan --bind 192.168.1.20:8787
```

On Linux you can also run the service with Docker Compose. The default configuration publishes on loopback and retains the database in a named volume.

```sh
SIFT_RAM_MB=4096 SIFT_WAL_MIB_PER_HOUR=512 docker compose up -d --build
```

See the [deployment guide](docs/deployment.md) for automatic startup, custom disks, LAN access and search-only mode. The [operations guide](docs/operations.md) covers backup, removal and recovery.

## Development

```sh
cargo test --locked --release --all-targets
python -I tests/memory.py ./target/release/sift
python -I tests/packed.py ./target/release/sift
python -I tests/sharing.py ./target/release/sift
python -I tests/http.py ./target/release/sift
python -I tests/cache.py ./target/release/sift
python -I tests/runtime.py ./target/release/sift
```

SIFT runs on one machine. It ships without model weights or PDF extraction. The crawler has yet to demonstrate 2,500 useful pages per second on the public web. See [benchmark commands and limitations](docs/performance.md) before planning a deployment.
