<p align="center">
  <img src="docs/banner.svg" alt="SIFT — Web search on your own disk" width="100%">
</p>

<p align="center">
  <a href="https://github.com/Hammurabi/sift/actions/workflows/test.yml"><img alt="Build and test" src="https://github.com/Hammurabi/sift/actions/workflows/test.yml/badge.svg?branch=sift-0.26a"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-0.26a-141c31?logo=rust">
  <img alt="HTTP JSON API" src="https://img.shields.io/badge/API-HTTP%20%2B%20JSON-2754b3">
  <img alt="Optional vector codes" src="https://img.shields.io/badge/vector%20codes-16%20%2F%2032%20%2F%2048%20%2F%2064%20bytes-146b61">
</p>

<p align="center">
  <a href="#first-search">First search</a> ·
  <a href="#continuous-balanced-search">Continuous Balanced search</a> ·
  <a href="#choose-a-storage-policy">Storage</a> ·
  <a href="#collect-the-web">Crawling</a> ·
  <a href="#find-the-right-sources">Filters</a> ·
  <a href="#memory-and-ssd-writes">RAM and SSD</a> ·
  <a href="#search-performance">Benchmarks</a> ·
  <a href="docs/api.md">API</a> ·
  <a href="docs/deployment.md">Deployment</a>
</p>

**SIFT is a self-hosted web search engine in Rust.** Give it a directory and you get a crawler, a positional index, a search UI and a JSON API. You can start with six documents on a laptop or let it follow links and refresh a collection while you search.

## 0.26a exact search

On **the same one million Common Crawl pages**, 0.26a matched **224/224 ranked lists** from 0.22a Exact and 0.23a RAM, both before and after a source-free restart. Peak reader RSS fell from 5.03 to 4.65 GiB, the slower of the two launches took 57.3 seconds versus 111.0 seconds, and ingestion took 3.2% less time. Published storage was **1,960.71 B/page** and the full-size peak was **2,017.34 B/page**.

![Resource use and warm query throughput for 0.25a and 0.26a](docs/snapshot26.svg)

Use `--balanced --snapshot-swap --exact-phrases` when creating a fresh v6 store. Existing 0.25a v6 stores reopen directly. Each launch rebuilds exact positions in RAM. The one-client warm benchmark disabled ranked-result caching. Ordinary warm throughput rose from **2,659 to 3,541 QPS**. The first pass over ordinary queries was slower, averaging 2.93 ms versus 1.71 ms. Peak reader memory still exceeded the 4 GiB test profile.

[Paired results and methodology](docs/snapshot26.md) · [Million-page data](docs/million26.json) · [Independent checks](docs/checks26.json) · [Recovery](docs/recovery26.json)

## 0.25a compressed exact search

**All 224 ranked lists matched 0.22a Exact and 0.23a RAM on the same million pages.** A fresh process returned the same lists with zero partial answers and zero replayed source bytes. Published storage fell **42.1%** from 3,391.55 to **1,963.06 B/page**. The store exceeds the 1,000 B/page ceiling and the earlier 0.21a budget. This release is the merged baseline for 0.26a.

![Disk use and ordered list agreement on the same million pages](docs/snapshot25.svg)

Use `--balanced --snapshot-swap --exact-phrases` on a **fresh directory** to create a v6 store. Startup rebuilds full positional postings in RAM. At one million pages, the reader reached **5.05 GiB** peak RSS and took **130.4 s** to reopen. The ordinary two-pass HTTP test measured 1,974 requests/s versus 126 for 0.22a on the same runner. Caching of ranked responses was disabled.

[Results, commands and limitations](docs/snapshot25.md) · [Full benchmark](docs/million25.json) · [Independent checks](docs/checks25.json) · [Recovery trials](docs/recovery25.json)

## 0.21a reliability and scale experiment

**Release checks failed.** SIFT kept the original positional rankings and reduced total published storage from 755.88 to 734.67 B/page. Storage, memory, publication time and generalization still miss the release goals. The new reader can run independently while the collector pauses or restarts.

| Collection | Published B/page | Peak B/page | Ordinary | Strict | Terms | Phrases |
|---|---:|---:|---:|---:|---:|---:|
| Original 20,955 | 734.67 | 872.46 | 106/106 | 106/106 | 32/32 | 16/16 |
| 5 × 20,000 | 741.82 | 880.63 | 307/320 | 307/320 | 160/160 | 66/80 |
| Global 100k | 745.25 | 806.15 | 55/64 | 56/64 | 27/32 | 10/16 |
| Global 1M | 748.84 | 805.48 | 58/64 | 58/64 | 24/32 | 2/16 |

The last four columns count exact ordered URL lists against full positional search. The original term and phrase lists contain **224/224** and **28/28** shared hits. The five 20,000-page collections reuse the 0.20a holdout. The separate global test grows a fresh store from 100,000 to one million pages. The two global rows overlap.

![Storage and agreement with full positional search](docs/snapshot21.svg)

[Measurements and release decision](docs/snapshot21.md) · [Storage and recovery](docs/recovery21.md) · [Ubuntu service pair](deploy/ubuntu/split21.md) · [Release checks](docs/gates-0.21a.json)

## 0.20a snapshot experiment

**Release checks failed.** The 0.20a branch keeps the 0.19a rolling snapshot design, adds dynamic storage reservations to fresh stores, and changes vocabulary construction, compression and search. Main contains 0.19a. Use standard `--balanced` if you need to retain all indexed text.

| Common Crawl data | Published B/page | Largest peak B/page | Ordinary lists | Strict lists | Term hits | Phrase hits |
|---|---:|---:|---:|---:|---:|---:|
| Original 20,955 pages | 755.88 | 897.43 | 106/106 | 106/106 | 224/224 | 28/28 |
| 100,000 unseen pages | 763.01 | 906.24 | 307/320 | 307/320 | 1,189/1,189 | 230/257 |

Lists and shared hits use full positional top tens. Both 0.19a and 0.20a returned identical URL sequences across all 880 independent probes. Both returned no results for 8 of the 80 phrases with positional hits. The independent set consists of five disjoint stores of 20,000 pages. The table shows their weighted mean at publication and the largest measured peak in any store. On the original pages, the candidate used 148.63 MiB median peak reader memory (148.70 MiB maximum) and 353.26 MiB peak import memory. Storage exceeded both the 650 B/page published target and the 850 B/page peak target.

![Published and peak storage with independent top-ten results](docs/snapshot20.svg)

[Results, control runs and reproduction](docs/snapshot20.md) · [Frozen replay](docs/snapshot-0.20a.json) · [Independent replay](docs/unseen-0.20a.json) · [Release checks](docs/gates-0.20a.json)

## 0.19a rolling snapshot experiment

**Merged into main.** The opt-in writer used **784.06 total B/page** after publication on the same 20,955 Common Crawl pages. Measured peaks reached 843.05 B/page during initial publication, 792.60 during recrawl and withdrawal, and **930.38 B/page** during a live range replacement. The 0.16 Atlas Balanced standalone file used 827.84 B/page.

![Storage at publication and during live updates](docs/snapshot19.svg)

| Ordinary lists | Strict lists | Term hits | Phrase hits vs 0.18a | Phrase hits vs positional |
|---:|---:|---:|---:|---:|
| 106/106 | 106/106 | 224/224 | 24/28 | 28/28 |

One phrase has incompatible reference rankings. Only six of the two top tens overlap. The 0.19a report retains the original 0.18a comparison. The new reader improved throughput by 44.8% on this paired run. Its p99 latency, peak import memory and publication times regressed. Use standard `--balanced` when you need the retained source.

[Results and reproduction](docs/snapshot19.md) · [Web data](docs/snapshot-0.19a.json) · [Rolling update data](docs/snapshot-soak-0.19a.json) · [Earlier experiment](docs/release19.md)

## Continuous Balanced search

**SIFT 0.18a** runs continuous crawling, incremental Atlas indexing and HTTP search with one command. Start a fresh collection with

~~~sh
sift --dir ./web --balanced --max-storage 3TB --snapshot-interval 1h --snapshot-timeout 2m
~~~

Open [127.0.0.1:8787](http://127.0.0.1:8787/). Accepted pages enter the live store in batches. The service builds new postings in the background, masks superseded documents and swaps the search view while requests continue. A growing queue can trigger work earlier than the interval. Use `--snapshot-workers` to cap parallelism or `sift --dir ./web atlas refresh` to publish manually.

**New Balanced collections search their compressed documents directly.** Neighboring pages share a dictionary. Title and body codes preserve positions for phrase and prefix matching. Published Atlas files accelerate common queries, so a separate mutable posting index is no longer needed. [How the format works](docs/continuous.md#searchable-compressed-documents)

On [20,955 Common Crawl pages](#balanced-on-web-pages-in-018a), 0.18a cut warm p95 by **28.5%** and directory size by **9.0%** against 0.17a. Both matched all 106 reference rankings. A [separate scale test](#ten-million-generated-pages) imported and published **10,000,000 short generated pages** in **12 min 20 s**.

**Upgrading** requires stopping old writers and backing up the directory. Existing 0.17a collections retain their original source layout and fallback postings. To get searchable document groups, reimport or recrawl into a fresh `--balanced` directory. [Operations, upgrade and limits](docs/continuous.md) · [All ten changes](docs/release18.md)

<details>
<summary>Previous results for standalone Atlas files in 0.16</summary>

[**0.16 Atlas**](docs/release16.md) · [Build a snapshot](docs/release16.md#build-and-search) · [Results and memory](docs/release16.md#storage-and-memory) · [Raw measurements](docs/measurements-0.16.json) · [0.15](docs/release15.md) · [0.14](docs/release14.md) · [0.13](docs/release13.md)

**One file reproduced all 106 web rankings in both ordinary and evidence-only search.** On 20,955 Common Crawl pages, Atlas Passages used **1,020.25 bytes per page**, down 41.3% from 0.15 Layered. After removing the source databases, the reader matched all 1,045 ordinary and 967 strict URLs in the same order as the full positional index. Atlas Balanced reached **827.84 bytes per page** with the same ordinary rankings and 936 strict matches. [Compare six profiles](#atlas-on-whole-web-pages)

On **5,183 SciFact papers**, the word-only snapshot with rare numbers occupied **257.37 bytes per paper** and reproduced all 600 top-100 rankings for 300 clean claims and 300 typo variants. Clean nDCG@10 was **0.6724** for both readers. [Judged retrieval](docs/release16.md#judged-retrieval-on-scifact)

Atlas is an optional read-only CLI for selected vocabulary and evidence. It opens the compressed file into memory. For crawling, updates, the HTTP API or unrestricted positional search, use the regular index. [Query limits](docs/release16.md#query-guarantees-and-limits) · [Geometric placement](docs/placement16.md) · [64-byte vector study](docs/dimensions16.md) · [Shared text fragments](docs/grammar16.md)

</details>

<details>
<summary>Previous results for the 0.15 streaming compiler</summary>

[**0.15 development results**](docs/release15.md) · [Raw measurements](docs/measurements-0.15.json) · [Compile a collection](docs/release15.md#compile-once-from-the-source) · [Reversible snapshots](docs/release15.md#reversible-snapshots) · [0.14](docs/release14.md) · [0.13](docs/release13.md)

**The compact compiler now reads the source once and builds without a full reference index.** On 20,955 web pages, Standard used **1,133.71 live bytes per page** and reproduced all ten original top-ten lists and all 28 additional Boolean lists in order. It shared 629/665 URLs on 68 further queries and 79/81 when the original ten required body evidence. Those numbers measure agreement with the full positional index.

**Micro** matched all 100 original URLs at **826.24 bytes per page** with 46/81 strict matches. **Layered** reproduced all **106 ordinary result lists in order**, including the multilingual set, and all **81/81** original strict hits. It cost **1,738.48 bytes per page**, 56.8% less than the full positional index. The broader strict test reached 590/606. For a complete reversible copy, the new snapshot format used **2,169.45 bytes per page**, 23.1% less than 0.14. All 20,955 bodies passed verification.

On **300 judged SciFact claims**, a word-focused configuration matched the full index's clean nDCG@10 of **0.6724** at **859.82 versus 1,654.84 live bytes per paper**. Its p95 CLI latency was 32.51 ms versus 7.69 ms. That configuration omits supplemental quotations, phrase columns and field columns. [Retrieval protocol and results](docs/release15.md#relevance-on-scifact)

<details>
<summary>Compare web storage, URL overlap and judged retrieval</summary>

![Whole-page storage and URL overlap](docs/coverage15.svg)

![Judged retrieval on SciFact](docs/scifact15.svg)

</details>

[Spelling and aliases](docs/language15.md) · [Incremental shards](docs/shards15.md) · [Budget tuning](docs/tune15.md) · [Vector experiments](docs/semantic15.md) · [64-byte codes on real questions](docs/dimensions15.md) · [Integer factorization](docs/factor15.md)

</details>

[**0.12 benchmarks**](#search-performance) · 5,520 warm top-ten searches/s on one logical CPU · 41.6% smaller passage stores with full postings and shorter excerpts · [All eleven changes](docs/release12.md)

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

> **Upgrading an existing collection?** Stop all processes and back up the directory before opening it with a newer writer. Commands including `serve`, `pack` and `check` can upgrade the database to schema 9. Upgrade all readers together. [Upgrade and recovery](docs/index.md#packing-an-existing-directory)

## Choose a storage policy

| Goal | Writer options | What remains searchable |
| --- | --- | --- |
| Documentation and archives | Default | All indexed words and positions |
| Smaller display records | `--token-compression` | Same words and positions. The writer tries a lossless title and excerpt codec. |
| Full lexical search with shorter excerpts | `--impact` with `SIFT_IMPACT_POSTINGS_BYTES=0` | All indexed positions. Some matching words can fall outside the saved quote. |
| Select terms by estimated ranking value | `--impact` | A phrase window plus selected occurrences. Some words and phrases may disappear. |
| Compressed exact snapshots | `--balanced --snapshot-swap --exact-phrases` | Every accepted lexical position. Restart builds the resident search index from the snapshot. [Measured costs](docs/snapshot25.md). |
| Experimental rolling snapshots | `--balanced --snapshot-swap` | Fresh 0.20a stores share space dynamically. Only selected evidence survives. [Back up before upgrading](docs/snapshot20.md#storage-policy-and-compatibility). |
| Continuous Atlas search | `--balanced` | The compressed source contains all accepted text and positions. Incremental snapshots accelerate ranked search. |
| Broad URL discovery | `--discovery` | Full titles, hosts and selected terms. Some pages keep complete postings. |

```powershell
sift --dir D:\Research --token-compression import pages.jsonl
sift --dir D:\Discovery --discovery --target-page-bytes 640 --premium-percent 3 --ram-mb 8192
```

The second command starts live collection on a separate store. The 640-byte setting is a target. Discovery gives 3% of the estimated byte budget to eligible full pages by default. It can miss phrases, URL paths and words that fall outside selected passages. Reimport the original source to recover missing words. For answers that need a quote, use `--evidence-only`.

**For research with citations**, start with default storage or try this full-posting configuration in a fresh directory. On the [held-out passage test](docs/release12.md#retained-evidence), it preserved all ordered results and returned the source with evidence on 417 of 500 queries, compared with 418 for the default.

```sh
SIFT_IMPACT_POSTINGS_BYTES=0 sift --dir ./papers --impact --display-budget-bytes 768 import pages.jsonl
sift --dir ./papers pack
sift --dir ./papers search storage --lexical --evidence-only
```

On PowerShell, set `$env:SIFT_IMPACT_POSTINGS_BYTES = '0'` before the import and use `Remove-Item Env:SIFT_IMPACT_POSTINGS_BYTES` afterward. The zero setting keeps every posting. Leaving the variable unset lets [Impact](docs/impact12.md) drop occurrences to save space.

**Balanced** on a fresh directory stores the complete accepted text. The legacy 896-byte fallback target, `--target-page-bytes`, `--premium-percent` and display tiers do not reduce that source. The [older storage experiments](docs/release11.md#choosing-a-balanced-target) used a selective writer and excluded the full source and Atlas publications. Discovery and Balanced estimate the quality of live and WET captures automatically. JSONL writers honor explicit quality scores.

Pass the flags to each writer. The optional [champion supplement](docs/release13.md#build-a-compact-store-with-reference-scores) requires `SIFT_CHAMPIONS=1` in the reader. Explicit JSON tiers keep their normal positional coverage. [How discovery chooses words](docs/density.md) · [Qwen4 vs GPT-OSS](docs/tokenizers.md) · [Frame layout](docs/entropy.md)

## Collect the web

```powershell
sift --dir D:\SIFT --max-storage 2TB --ram-mb 8192 --seed-workers 4 --crawl-workers 16
```

This command makes outbound requests. In an empty directory, **Skim** starts with [71 public URLs](seeds/starter.txt), including Arabic and English sources. Four workers sample the November 2026 Common Crawl URL index once. Skim honors robots rules, spaces requests by site and IP, discovers links and feeds, and refreshes pages while you search. It keeps running after the archive workers exit. Shard checkpoints record partial progress when the queue fills. Set `--news-refresh-minutes 30` for faster feed and recent article revisits. [How resumption works](docs/crawl10.md)

Skim saves each URL family's recent yield and gives due refreshes a share of the crawl queue. It reduces browser probes on sites that rarely benefit. `--learn-misses` optionally uses repeated empty searches to prioritize already known URLs in the same process. These signals expire in RAM. [Crawler scheduling and privacy](docs/crawler11.md)

### Choose where to start

```sh
# Use the built-in websites without Common Crawl.
sift --dir ./web --no-seed --starter-sites

# Or register your own list offline, then start live crawling.
sift --dir ./papers seeds websites.txt
sift --dir ./papers --no-seed
```

Put one public website per line in `websites.txt`. Bare hosts use HTTPS. Blank lines and `#` comments are fine. For a single command, use `sift --dir ./papers --no-seed --seed-list websites.txt`.

**Restart with the same directory.** The queue keeps its deadlines, including retries. You can omit the list on restart. Providing it again adds only new entries. When the queue fills, extra seeds wait on disk. Check the counts with `sift --dir ./papers seeds` and request a clean shutdown with `sift --dir ./papers stop`. An interrupted fetch can repeat. [Registration and restart rules](docs/operations.md#website-seeds-and-restarts)

```mermaid
flowchart TD
    T["Starter sites or your list"] --> I["Register each URL once"]
    I --> Q["Persistent crawl queue"]
    C["Common Crawl URL index"] --> Q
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

For a public crawl, set `--user-agent` with a contact URL. Use `--no-starter-sites` for Common Crawl alone. Existing collections keep their current schedules. [Collection controls](docs/operations.md#automatic-collection) · [Headless Linux renderer](docs/rendering.md)

### Start with extracted web text

```sh
sift --dir ./archive seed --files 1 --limit 1000 --input-mib 256 --seed pilot-a
sift --dir ./archive search 'energy lang:eng'
```

`seed` reads [Common Crawl WET](https://www.commoncrawl.org/blog/november-2026-crawl-archive-now-available) directly from a compressed stream. The file count limits the whole job. Only selected page data enters SIFT. **No downloaded WET file is kept.** To remove a local input you already own after verified, complete ingestion, use [`--discard-wet`](docs/operations.md#streaming-and-cleanup).

## Find the right sources

Open **Filters** in the search box or enter a category directly. Choose any combination of news, research, publication, science, tech, education, government, health, business, sports and culture.

```sh
sift --dir ./web search 'solar cells' --category research,publication --evidence
sift --dir ./web search 'الطاقة category:news,science' --arabic
sift --dir ./web search 'rust category:tech -category:news' --explore
```

The local classifier uses known domains, hostnames and website sections. It can miss or mislabel sites. Filters narrow search results without limiting what the crawler collects. [Site categories](docs/api.md#site-categories) · [Arabic variants](docs/api.md#arabic-query-expansion)

Use **Show supporting passages** to see which words occur in retained text. **Require matches in retained body text** removes hits supported only by titles, URLs, summaries or positions beyond the saved excerpt. Explore groups similar excerpts to help identify possible reprints. [Citation evidence](docs/api.md#citation-evidence)

## Memory and SSD writes

```sh
sift --dir ./web --ram-mb 4096 --query-cache-mib 64 --wal-mib-per-hour 512
```

| Setting | Default | What changes |
| --- | ---: | --- |
| `--ram-mb` | 1,024 MiB | Shares a process budget across SQLite, dictionaries, segment maps, score caches, packing and import batches. |
| `--query-cache-mib` | 8 MiB | Caches HTTP responses across workers, capped at 5% of the RAM target. Set zero for no response cache. |
| `--wal-mib-per-hour` | 0 | Monitors automatic collection. A positive value delays new work when SQLite writes run ahead of budget. |
| `--max-storage` | 1 TB | Sets a persistent operating budget, including Atlas files. Large new stores choose SQLite pages that fit the requested budget. See [limits](docs/continuous.md#storage-and-memory). |
| `--ssd-write-budget-gb-day` | Off | Sets a daily target and reserves half for work outside the WAL counter. |
| `--display-budget-bytes` | Off | Chooses an automatic display tier using the encoded title and body size. |

The RAM target applies to managed allocations. With `--balanced`, Atlas targets 40% of managed memory and reads posting blocks from disk when a full resident view would be too large. Check `atlas_reader.disk` and `atlas_reader.over_limit` on `/api/stats`. Leave room for transient buffers, the OS and any separate browser. Write pacing allows in-flight work to finish, so a large archive object can exceed the hourly target. [Memory plan](docs/operations.md#memory-budget) · [Write pacing](docs/operations.md#write-pacing)

Large local imports and WET batches can now bypass disk staging automatically. Use `--staged` to force staging or `import pages.jsonl --direct-pack` to force direct packing. When write pacing is on, SIFT reserves a separate allowance for automatic segment merges. Manual packing can exceed that allowance.

![Host writes and final directory sizes on 20,955 pages](docs/suite11-writes.svg)

On 20,955 Common Crawl pages, direct packing reduced process writes from **817.95 to 380.75 MB** compared with staged 0.11. This includes final consolidation. It cost 1.2% more live space. These counters measure host output. Drive wear also depends on the device and the rest of the workload. [Import thresholds and write accounting](docs/release11.md#bulk-ingestion)

On the earlier 20,000-document generated test, direct packing cut writes from 138.92 to 56.93 MB. New stores with repetitive paths can also try `init --compact-urls`. [Storage options](docs/operations.md#choosing-what-to-store) · [Drive endurance settings](docs/operations.md#planning-for-drive-endurance)

### Earlier write comparison

![Linux process write volume for the same import and update cycle in SIFT 0.7 and 0.8](docs/writes.svg)

The [paired write test](docs/performance.md#write-volume) recorded **45.8% less data written** across a complete cycle. Larger import batches accounted for most of it. Initial packing and repacking together wrote 1.5% more. The live crawler groups ready responses into transactions and routine maintenance reuses free pages. Linux process counters cannot predict a drive's lifetime.

Write pacing carries debt across restarts. Use `--emergency-free-bytes 2GiB` to pause automatic work near the configured budget. For recovery, `--emergency-read-only` opens only the search listener. [Online backups and integrity checks](docs/operations.md#snapshot-and-restore)

## Search performance

### Balanced on web pages in 0.18a

![SIFT 0.18a and 0.17a on 20,955 web pages](docs/balanced18.svg)

The same 20,955 Common Crawl pages and 106 queries went to both releases and a full positional reference. All **1,045 reference hits** appeared in the same order. Four alternating warm rounds on one logical CPU included result construction and excluded network transport. Peak RSS covers the reader process. The directory includes the source, SQLite metadata and published files.

| Metric | 0.17a | 0.18a |
| --- | ---: | ---: |
| Warm p50 / p95 | 79.85 / 153.35 µs | **58.32 / 109.59 µs** |
| Warm queries per second | 10,675 | **14,239** |
| Peak reader RSS | 309.37 MiB | **291.67 MiB** |
| Total bytes per page | 6,274.01 | **5,707.96** |
| Atlas files alone, bytes per page | 1,972.38 | **1,966.15** |
| Initial publication | **17.08 s** | 17.96 s |
| Publish one edit after import | 32.86 ms | **11.78 ms** |

Most savings came from removing duplicate storage in SQLite. The standalone positional reference used 4,030 bytes/page with its retained excerpts. On a separate synthetic test with graded results in six languages, all three engines reached **0.5683 nDCG@10** and **0.4236 MRR@10**. Agreement with the reference and graded relevance measure different things.

[Method and limits](docs/release18.md) · [Raw web and relevance results](docs/measurements-0.18a.json) · [Run](https://github.com/Hammurabi/sift/actions/runs/49614212547)

### Ten million generated pages

One database held **10,000,000 distinct URLs** before updates and **10,011,000** after a forced restart. With a 4,096 MiB target and three compiler workers, SIFT spent 709.78 seconds importing and 30.50 seconds publishing. The disk-backed reader served 50 warm HTTP probes with response caching off.

| Metric | 0.18a |
| --- | ---: |
| Directory size | 3.86 GB, **386.10 bytes/page** |
| Atlas files alone | 14.81 bytes/page |
| Warm HTTP p50 / p95 | 9.90 / 28.87 ms |
| Append 1,000, publish after import | 182 ms, 1 range |
| Replace 1,000 scattered URLs, publish after import | 1.45 s, 843 ranges |
| Replace 10,000 scattered URLs, publish after import | 3.51 s, 2,400 ranges |

The generated input averaged 185 bytes per JSONL row and used repeated templates. Use the web test above for web capacity estimates. A billion web pages in 3 TB remains unverified.

On the [same million-page input](docs/release18.md#matched-million-page-replay) as 0.17a, the new engine built **3.04× as fast** at **20.1% fewer bytes per page**. Scattered replacements took longer end to end because changing a shared group can rewrite neighboring source records. With two simultaneous readers, the [automatic refresh test](docs/release18.md#automatic-refresh-under-load) completed 120 update cycles and 20,655 validated requests.

[Scale results and update costs](docs/release18.md#ten-million-pages) · [Raw data](docs/scale-0.18a.json) · [Run](https://github.com/Hammurabi/sift/actions/runs/49614212620)

<details>
<summary>Previous 0.17a measurements on one million generated pages and Common Crawl</summary>

### One million generated pages

The [scale run](https://github.com/Hammurabi/sift/actions/runs/49552520915) stored 1,000,000 distinct URLs with seeded random text and 50,019,804 indexed tokens. Import took **172.39 s**. Three compilers published 245 Atlas files in **11.69 s**. The full directory used **693.01 bytes/page**, including **62.23 bytes/page** of Atlas files. These short records use a shared vocabulary. Use the web measurement below for longer pages.

| Update on the growing store | Write | Publish | Publish through reader swap | Ranges | Pages compiled |
| --- | ---: | ---: | ---: | ---: | ---: |
| Append 1 | 28.7 ms | 56.8 ms | 60.3 ms | 1 | 1 |
| Append 1,000 | 199.0 ms | 78.6 ms | 114.1 ms | 1 | 1,000 |
| Append 10,000 | 1,804.8 ms | 157.3 ms | 158.3 ms | 3 | 10,000 |
| Replace 1,000 scattered URLs | 293.5 ms | 836.8 ms | 855.6 ms | 245 | 1,000 |
| Remove 1 | 4.0 ms | 26.2 ms | 33.1 ms | 1 | 0 |

Each operation ran once, in order, while a client checked an existing result during publication. The swap column includes publication and excludes the write and any wait for a scheduled pass. Compaction and repair can recompile more pages. The final store had **1,011,000 pages**.

| Reader at 1,000,000 pages | RAM target | Warm HTTP p50 | Warm HTTP p95 | Estimated Atlas memory |
| --- | ---: | ---: | ---: | ---: |
| On demand from disk | 4 GiB | 9.03 ms | 13.24 ms | 14.4 MiB |
| Resident | 8 GiB | 1.03 ms | 1.52 ms | 1,535.4 MiB |

Both modes returned identical ordered results on nine probes. Each row covers 36 timed requests with the HTTP result cache off. [Raw scale results](docs/million-0.17a.json) · [Paired updates on 43,520 pages](docs/continuous.md#paired-update-test) · [Method and caveats](docs/continuous.md#reproducing-the-benchmark)

### Continuous Balanced on 20,955 web pages

One logical CPU, one client, warm lexical retrieval with snippets and no HTTP result cache. The table shows medians across four alternating runs of 106 queries. The original ten queries were evaluated separately. URL overlap measures agreement with the full positional index. The test has no human relevance judgments.

| Metric | Live Balanced 0.16 | Atlas Balanced 0.17a |
| --- | ---: | ---: |
| Warm p50 | 142.07 µs | 109.28 µs |
| Warm p95 | 271.14 µs | 216.63 µs |
| Warm p99 | 387.33 µs | 312.46 µs |
| Queries per second | 6,277 | 7,766 |
| Shared top-ten URLs on 10 original queries | 46/100 | 100/100 |
| Shared top-ten URLs on 106 queries | 404/1,045 | 1,045/1,045 |
| Identical ordered lists on 106 queries | 0/106 | 106/106 |
| Peak reader RSS | 53.04 MiB | 308.56 MiB |
| Total directory bytes per page | 1,084.25 | 6,274.01 |
| Atlas files alone, bytes per page | — | 1,972.38 |

The initial snapshot took **22.33 s** after import. A manual audit with no changes took **6.56 ms**. Replacing the final URL took **36.41 ms** to publish, retained **23/23** files and wrote **one** new delta.

The [earlier 0.17a measurement](https://github.com/Hammurabi/sift/blob/f4a929bab61ac78efe1dc1d66114a5845b6d16a6/docs/measurements-0.17a.json) recorded 5,809 bytes/page, 113.54 µs p95 and 3.33 seconds to republish that edit. The 0.17a build keeps exact single-word postings, including rare terms, and spends more space on web text. Host differences affect comparisons between runs. The 0.16 and 0.17a results in the table above were measured together.

[Reproduce](docs/continuous.md#reproducing-the-benchmark) · [Raw web results](docs/measurements-0.17a.json) · [Search during updates](docs/continuous.md#search-during-updates) · [Comparison run](https://github.com/Hammurabi/sift/actions/runs/49552520798)

</details>

<details>
<summary>Historical standalone Atlas measurements in 0.16</summary>

### Atlas on whole web pages

![Storage, ordinary rankings and strict URL overlap on the same 20,955 pages](docs/coverage16.svg)

The chart compares complete Atlas files with live SQLite storage. **Shared** counts reference URLs recovered in each top ten. **In order** counts identical ordinary lists. **Strict** requires verified body evidence. The first ten queries alone gave every Atlas profile 100/100, while the full 106 exposed missing words and phrases. These figures measure agreement with the positional reference. SciFact provides a separate relevance test.

Passages opened in 2.24 seconds, peaked at 287.89 MiB of RAM and measured 3.82 ms p95 once open, including evidence checks. Balanced opened in 1.76 seconds and measured 2.24 ms p95. These are batch measurements on one logical CPU. The historical multi-engine trials below use a different workload.

[Full results](docs/release16.md#web-results) · [Reproduce](docs/release16.md#reproduction-and-checks) · [Verify the chart](benchmarks/report16.py) · [Earlier whole-page results](docs/release15.md#web-retrieval)

</details>

### Nine engines on 100,000 web passages

[48 trials](docs/comparison12.md) · [Raw results and hashes](docs/measurements-0.12.json) · [Reproduce locally](benchmarks/suite/protocol.md) · [Run in Actions](https://github.com/Hammurabi/sift/actions/workflows/suite.yml)

**SIFT 0.12 served 5,520 warm searches/s with 0.548 ms p95 latency.** The same run measured 5,434 for 0.11 and 2,139 for 0.10. The gain over 0.11 was 1.6%. A separate generated workload with filters and exclusions slowed by 1.7%. [Workloads and limits](docs/release12.md#speed)

![Median top-ten throughput and p95 latency over eleven rotated readers](docs/suite12-steady.svg)

One serial client and one reader shared a logical CPU. Each reader returned up to ten ranked IDs per query after 10,080 warm-ups, then took each timing slot once across 11 rounds. The 13,200 measured requests per reader reuse 240 query patterns. Fetching text, producing snippets, network calls and model inference cost extra.

| Reader | Median queries/s | Range across rounds | p95 |
| --- | ---: | ---: | ---: |
| SIFT 0.10 | 2,139 | 2,112–2,167 | 0.940 ms |
| SIFT 0.11 | 5,434 | 5,409–5,450 | 0.561 ms |
| **SIFT 0.12** | **5,520** | **5,471–5,533** | **0.548 ms** |
| 0.12 exact + excerpt | 5,491 | 5,474–5,506 | 0.552 ms |
| 0.12 Impact, sparse | 6,772 | 6,718–6,809 | 0.398 ms |
| Tantivy | 6,463 | 6,419–6,517 | 0.337 ms |
| PISA with fields, static | 16,758 | 16,532–16,902 | 0.190 ms |

Tantivy led the readers that kept full positional coverage. PISA used a static index without positions. Sparse modes index fewer occurrences and can miss results.

#### Disk use and relevance

![Disk bytes per passage and indexing speed on identical input passages](docs/suite12-storage.svg)

The default 0.12 store used **1,484 bytes per passage**. Full postings with shorter excerpts used **868**. Both scored 0.6093 on SciFact and 0.8270 on Arabic XQuAD by nDCG@10. Impact used 712 bytes and scored 0.5741 and 0.8306 respectively. Each web passage has a synthetic URL, a fixed title and at most 1,536 normalized body bytes. The two adapted relevance tests use separate, labeled datasets.

![SciFact and Arabic XQuAD ranking comparisons](docs/suite12-quality.svg)

The [sequential comparison](docs/comparison12.md#web-retrieval) includes SQLite and four loopback HTTP services. It measures a shorter warm-up on another host. [First pass, display lookup and concurrent writes](docs/comparison12.md#first-pass-and-display-lookup)

### Whole pages and supporting text

**Full postings with shorter excerpts saved 19.4% on 20,955 whole pages** and kept all ten ordered top-ten URL lists from 0.11. They used 3,246 live bytes per page. Sparse Impact at a 512-byte target reached 716 bytes and kept 41 of the 100 reference hits. These are agreements with an existing ranking. The queries have no relevance labels.

**Packed hybrid search used 784 live bytes per page**, including a 64-byte sign code for every page and the lookup data. In the [paired test](docs/release12.md#whole-page-hybrid-trial), lexical search on that compact store shared 42 of 100 reference hits. Adaptive hybrid search on the same store shared 40. The separate [Arabic–English test](docs/release12.md#multilingual-search) measures whether a known translated paragraph appears in the results.

![Whole-page storage and URL overlap, then evidence recovery on separate held-out passages](docs/coverage12.svg)

On the separate passage test, a 64-byte display budget preserved all 10,240 ordinary rankings through rank 100. Only 68 of 500 queries returned the original source in the top ten when matching text was required. A 768-byte budget recovered 417. [Full budget sweep](docs/release12.md#retained-evidence) · [Packed vectors and multilingual retrieval](docs/release12.md#packed-vectors) · [Raw measurements](docs/evidence-0.12.json)

<details>
<summary><strong>Archived 0.11 comparison with nine engines</strong></summary>

### Nine engines on 100,000 web passages

[All 51 trials](docs/comparison11.md) · [Raw results and hashes](docs/measurements-0.11.json) · [Reproduce locally](benchmarks/suite/protocol.md) · [Run in Actions](https://github.com/Hammurabi/sift/actions/workflows/suite.yml)

**Default SIFT 0.11 served 2.60× as many warm searches per second as 0.10.** This test returns up to ten ranked external IDs per request. One client and the reader share one logical CPU. Thirteen local readers take turns over the same 240 query patterns, with 10,080 warm-ups and 15,600 measured calls per reader. The workload favors repeated terms.

![Local readers compared after a longer warm-up](docs/suite11-steady.svg)

| Local reader | Median queries/s | Range across 13 rounds | p95 |
| --- | ---: | ---: | ---: |
| SIFT 0.9 | 1,445 | 1,415–1,474 | 1.325 ms |
| SIFT 0.10 | 1,429 | 1,406–1,461 | 1.351 ms |
| **SIFT 0.11** | **3,709** | **3,664–3,743** | **0.771 ms** |
| 0.11 without segment cache | 1,468 | 1,446–1,520 | 1.326 ms |
| 0.11 with mapped snapshot | 3,745 | 3,714–3,805 | 0.766 ms |
| Tantivy | 4,617 | 4,543–4,723 | 0.512 ms |
| PISA with fields, static | 11,253 | 11,164–11,329 | 0.269 ms |

**Most of the improvement came from reusing verified postings and document maps.** With that cache off, 0.11 was close to 0.10. The optional mapped copy used 9.5% more disk for a 1% higher median than the default. Leave it off unless a test on your collection justifies it. Tantivy led the positional readers. PISA was faster with a static index that omits positions.

#### Storage, indexing and latency

The sequential test ran all 17 configurations on a separate machine. Each imported the same English passages, reopened its store and verified the fields on a deterministic sample. Each passage has a synthetic URL, a fixed title and at most 1,536 normalized body bytes. The figures below include the display copy.

![Total disk use and index build rate for SIFT releases and eight external engines](docs/suite11-storage.svg)

Lucene used **1,072 bytes per passage**, the smallest full positional store here. Default SIFT used 1,485, down from 1,512. The token codec reduced that to 1,302. Retrieving IDs and then one stored result cost more with the token codec, at 2,975 queries/s versus 4,721 by default.

![Warm retrieval rates and p95 latency for all seventeen configurations](docs/suite11-search.svg)

The shorter run measured 5,512 queries/s for SIFT 0.11 versus 2,283 for 0.10. Its CPU and warm-up differ from the rotation above. The four server adapters use loopback HTTP. The local readers use pipes or in-process calls. Compare like workloads. [Startup, mixed writes, memory and per-pass timings](docs/comparison11.md#web-retrieval)

#### Which results survive compression?

![Ranking quality on 300 SciFact claims and 240 Arabic XQuAD questions](docs/suite11-quality.svg)

Default 0.11, token compression, direct packing and both reader options matched the aggregate scores of 0.10. Balanced kept Arabic nDCG@10 at **0.827** but reduced SciFact from **0.609 to 0.540**. Discovery scored **0.468 and 0.282** respectively. These adapted tests shorten both queries and passages. They measure how high judged results rank. Supporting a generated answer also requires checking the retained text. [Judgments and recall](docs/comparison11.md#ranking)

### Whole pages in SIFT 0.11

The [0.11 measurements](docs/release11.md) include one complete November 2026 Common Crawl object. All six configurations indexed the same 20,955 pages and used the same ten queries on one logical CPU. These are warm, in-process lexical searches returning results. No HTTP or model calls are included.

![Storage and retained top-ten URLs on one November 2026 WET object](docs/suite11-retention.svg)

| Writer | Live bytes/page | Searches/s | p95 ms | Top-ten URLs shared with 0.11 full |
| --- | ---: | ---: | ---: | ---: |
| 0.10 full, staged | 4,054 | 1,706 | 1.129 | 100/100 |
| 0.11 full, staged | 4,028 | 2,070 | 1.114 | 100/100 |
| 0.11 full, direct | 4,077 | 2,149 | 1.159 | 100/100 |
| 0.11 Balanced, staged | 1,082 | 6,690 | 0.222 | 46/100 |
| 0.11 Discovery, staged | 736 | 11,107 | 0.134 | 31/100 |

The full staged index served **21.3% more searches per second** than 0.10 on this object. All ten ordered result lists matched. In a separate 10,000-document generated test that included filters and exclusions, throughput fell 1.8% from 496 to 487 searches/s. [Per-round numbers and input hashes](docs/measurements-0.11-replay.json)

Use the full index when you need quotations. The two smaller modes can trade away relevant results. URL overlap measures how the result set changes. Judging relevance requires labeled queries.

</details>

<details>
<summary><strong>Archived 0.10 comparison with nine engines</strong></summary>

### Nine engines on the same passages

[All measurements](docs/comparison.md) · [Raw results and fixture hashes](docs/measurements-suite.json) · [Reproduce locally](benchmarks/suite/protocol.md) · [Run in Actions](https://github.com/Hammurabi/sift/actions/workflows/suite.yml)

We indexed **100,000 English passages** from the November 2026 Common Crawl. Each configuration ran alone. The client and engine shared one logical CPU. We checked document counts before and after restart, sampled stored fields, and checked the IDs returned by each search.

**Typesense needed a separate web run.** Its initial restart passed a health check while the document count was incomplete. On a second machine with the same CPU model, the health endpoint returned success at 28,000 records. The adapter waited for all 100,000 before timing. SIFT and Elasticsearch ran there as controls. Use the “Separate run” group for those comparisons. [Recovery measurements](docs/comparison.md#post-restart-rerun)

Each passage has a synthetic URL, a constant title and up to 1,536 bytes of normalized text. This makes field retention comparable and URLs unusually cheap. Treat the storage figures as a test of short passages. The [complete web import](#storage-and-search-in-010) below includes real URLs and longer pages.

![Logical bytes per passage and indexing throughput across nine engines and three additional SIFT configurations](docs/suite-storage.svg)

**Lucene used the least disk among the full positional indexes in the main run**, at 1,072 bytes per passage. SIFT used 1,512 by default and 1,329 with lossless tokens. Both SIFT modes used exactly 47,587,328 bytes for the index trees. The display codec cut the total by **12.1%**, while indexing fell from 3,790 to 2,823 passages/s.

Discovery averaged **612 bytes**. All 100,000 records entered the sparse tier. It returned hits for 236 of 240 queries and reproduced the complete body for just one of the 66 sampled records. It serves a different purpose from a full-text archive.

The default SIFT build wrote about **1.45 GB** at the host level for 144 MB of input. Token compression brought it to 1.42 GB. The smaller store barely changed the initial write volume. These counters cover a batch build and cannot predict SSD lifetime. [Memory, writes and concurrent updates](docs/comparison.md#indexing-and-memory)

### Retrieving ten ranked IDs

One client issued 240 OR queries drawn from the passages. The chart uses logarithmic scales and shows the median rate of three shuffled passes and the p95 across all 720 requests after the first pass. SQLite runs in process. The other local readers use pipes, and the four servers use loopback HTTP. Those costs are included. None of the timings include UI rendering or snippet selection.

![Warm top-ten throughput and 95th percentile latency by query path](docs/suite-search.svg)

PISA returned **16,693 queries/s** with a static, nonpositional index and a separately counted display store. Tantivy was the fastest local positional reader at **6,582 queries/s**. SIFT 0.10 served **2,203** by default. Fetching one stored result per search brought that to 2,033 and reduced the token mode from 2,401 to 1,716.

#### After a longer warm-up

On a separate machine we held all eight local readers open, warmed each with 10,080 searches and rotated the order for eight rounds. Each reader answered 9,600 timed queries on the same 100,000 passages. Compare the rows within this table.

| Local reader | Median queries/s | Eight-round range | p95 ms |
| --- | ---: | ---: | ---: |
| SIFT 0.9 | 1,684 | 1,672–1,696 | 1.190 |
| SIFT 0.10 | 1,662 | 1,649–1,671 | 1.210 |
| SIFT 0.10 with tokens | 1,922 | 1,881–1,932 | 1.062 |
| SQLite FTS5 | 93 | 93–94 | 51.045 |
| Lucene | 474 | 470–476 | 2.519 |
| Tantivy | 4,790 | 4,767–4,867 | 0.511 |
| PISA, static | 12,056 | 11,940–12,120 | 0.244 |
| SIFT discovery, sparse | 4,399 | 4,368–4,425 | 0.430 |

The default 0.10 release was 1.3% slower than 0.9 in this replay and 1.0% faster in the shorter run. **There is no consistent throughput gain for the default reader.** The ID test skips display decoding. A higher rate there cannot establish that a codec makes full search faster. [Full percentiles and protocol](docs/comparison.md#local-readers-after-10080-warm-up-searches)

### What gets lost when the index shrinks?

![English and Arabic retrieval quality on adapted SciFact and XQuAD questions](docs/suite-quality.svg)

On 300 scientific claims and 240 Arabic questions, **default and lossless SIFT had identical aggregate scores**. Discovery reduced nDCG@10 from 0.609 to 0.277 on science and from 0.827 to 0.469 on Arabic. For research that needs a supporting passage, keep the full index.

The score rewards putting relevant results near the top. These tests shorten both queries and passages. SciFact uses the BEIR test judgments. Arabic uses the annotated parent paragraph from XQuAD. Meilisearch and Typesense rank a union of individual term searches. Small differences between the BM25 readers may reflect ties. [MRR and recall](docs/comparison.md#ranking) · [Inputs and limitations](benchmarks/suite/protocol.md#inputs-and-judgments)

</details>

The following historical tests use their own corpora and timing rules. Compare versions within each test.

### Storage and search in 0.10

![Five storage policies on 20,955 Common Crawl pages](docs/storage10.svg)

On the same **20,955 pages**, lossless token compression reduced the stored titles and excerpts by **12.8%**. That translated to **2.8%** across the database. All ten queries kept the same ordered URLs, including in strict evidence mode.

Discovery at a 640-byte target averaged **757 live bytes per page** and 759 bytes including the rest of the directory. It shared **31 of 100** top-ten hits with the default index. The smallest setting tested, 384, produced **649 live bytes per page**. Discovery can miss words or phrases and changes ranking.

One client repeated ten queries on one logical CPU. Without the decoded display cache, lossless mode served 1,473 searches/s compared with 1,718 for the default. The warm chart favors repeated results. [All five policies, writes and limitations](docs/storage10.md) · [Raw results](docs/measurements-0.10.json)

### Earlier comparison of 0.8 and 0.9

![SIFT 0.8 and 0.9 with between zero and 4,096 pages waiting to be packed on one logical CPU](docs/live.svg)

**The largest gain in 0.9 came from collections with recent additions.** With 4,096 of 20,000 generated pages waiting to be packed, throughput went from **654 to 2,671 searches/s**. At the 95th percentile, a search took 1.05 ms, down from 3.01 ms. On the fully packed collection the difference was small, 2,780 versus 2,813 searches/s.

This was a warm, single-client test on one logical CPU. Each collection stayed fixed during timing. The ten queries returned the same top ten IDs, URLs, titles and excerpts in order. [0.9 measurements and limitations](docs/live.md) · [Raw results](docs/measurements-0.9.json)

### Earlier comparison of 0.6 and 0.8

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

### Replaying the 50,000-document benchmark

![Earlier SIFT 0.8, Lucene and SQLite test returning ten ranked internal IDs](docs/engines.svg)

On the [0.11 replay](docs/measurements-0.11-replay.json), SIFT served **15,663** internal-ID searches/s, Lucene **14,435** and SQLite **676**. Lucene had the lower p95 at 0.063 ms versus SIFT's 0.132 ms. This generated workload has twenty repeated queries. Results on real passages and stored external IDs differ. [Reproduction log](https://github.com/Hammurabi/sift/actions/runs/49467483694/job/152279346122)

The chart shows the original 0.8 run. We repeated the [same harness](benchmarks/engines.py) with 0.10. The generated bodies have the same SHA-256 hash, and the 20 queries and Lucene JAR match. Each run covers all six engine orders with 10,000 warm-up and 5,000 timed searches per trial.

| Engine | Earlier queries/s | Replay queries/s | Replay p50 | Replay p95 | Replay p99 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Lucene 9.12.3 | 10,807 | 10,215 | 0.046 ms | 0.093 ms | 3.087 ms |
| SIFT 0.8 → 0.10 | 8,540 | 9,733 | 0.105 ms | 0.189 ms | 0.201 ms |
| SQLite FTS5 | 399 | 495 | 1.182 ms | 6.129 ms | 9.881 ms |

In the two earlier tests, Lucene had the highest median throughput and SIFT had the lowest p99. The two runs used different machines and SQLite versions (3.46.1 and 3.45.1). Compare engines within each column. The change across columns cannot isolate a release effect.

This test times internal IDs on repetitive synthetic text. It excludes field retrieval and HTTP. For the 100,000-passage test above, every adapter has to return external IDs and retain a display copy. That extra work matters, especially for readers that load IDs from stored documents.

[Earlier methods and ranges](docs/performance.md#cross-engine-retrieval) · [Earlier data](docs/measurements-0.8.json) · [Replay data](docs/measurements-replay.json) · [Replay log](https://github.com/Hammurabi/sift/actions/runs/49461095150/job/152258063265)

<details>
<summary><b>Published benchmarks from other projects</b></summary>

![Published mean and p99 latency for top-1,000 union queries in PISA, Lucene and Tantivy](docs/published.svg)

Source — [PISA, SIGIR 2025, Search Benchmark, the Game](https://pisa-engine.github.io/static/SIGIR2025-2.pdf#page=20). This experiment measured union queries returning up to 1,000 results on a different corpus and machine. It did not include SIFT. Comparing those times directly with the top-ten figure above would conflate two different workloads.

</details>

### Storage at web scale

On one complete Common Crawl object, **20,955 pages occupied 84.91 MB** of live database space after packing in 0.9, about **4,052 bytes per page** with default retention. At the point where a 2 TB store starts comparing incoming pages for replacement, 1.5 billion pages would require about **877 bytes each**. The 0.10 and 0.11 Discovery experiments came in below that threshold on one WET object. A [0.12 hybrid index](docs/release12.md#packed-vectors) using a 512-byte Impact target and packed 64-byte codes used about 784 live bytes per page on the same object. A 0.11 Balanced run targeting 512 bytes used 819 live bytes per page with direct packing, but shared just 37 of the full index’s 100 top-ten URLs. **Billion-page capacity remains unproven.**

In a [three-way storage test](docs/live.md#space-versus-supporting-text), sharing URL prefixes alone increased size slightly. Combining it with a 256-byte display target reduced the average to **3,439 bytes per page**. The top ten URLs stayed in order on all ten queries, but only 63 of 100 hits had supporting body text, down from 78. For citation-heavy searches, keep the default retention policy.

[Capacity worksheet](docs/sizing.md) · [Test methodology and raw logs](docs/performance.md)

## How ranking works

A page enters the writable index immediately after its batch commits. As the collection grows, SIFT seals batches into compressed segments. With full postings, **exact phrases still work outside the saved snippet**. Sparse writers keep only some of the original positions.

The first pass scores lexical matches with BM25. SIFT can skip an entire block if the best possible score falls below the current cutoff. In the next pass, one cached byte per known candidate bounds its quality, freshness, SEO and PageRank multiplier. The engine reads exact values for any page that could still win, including ties.

In 0.11 an OR query can sometimes prove that every competitive page must contain one term. SIFT reads that list first and uses actual document lengths to rule out the rest of the block. On x86-64, suitable batches use AVX2 for integer unpacking and BM25 scoring. [The bound and scalar fallback](docs/pruning11.md)

The verified cache works automatically on pinned read snapshots. For a stable collection you can run `sift --dir ./web map-segments` offline and serve with `--mmap-segments`. The snapshot takes extra disk space. [When to use it](docs/segments11.md)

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

Optional semantic retrieval supports 16, 32 and 64-byte sign codes and a [48-byte learned residual code](docs/geometry12.md). A 64-byte code stores 512 sign bits. It discards coordinate magnitudes. [Packed vector routing](docs/vectorindex12.md) reduced the database cost of a 64-byte vector from 149 to 79 bytes including lookup structures on 10,000 synthetic vectors. [Adaptive fusion and Arabic–English retrieval](docs/hybrid12.md) use the same search API.

## Give an LLM a search tool

```sh
curl -sS http://127.0.0.1:8787/api/search \
  -H 'Content-Type: application/json' \
  -d '{"q":"storage","site":"energy.example","limit":3,"lexical":true,"evidence":true}'
```

The response includes ranked hits, source URLs, snippets, timestamps, response time and model warnings. Use the [function definition](docs/search-tool.json) and [Python adapter](docs/api.md#connect-a-language-model) to connect an agent. Treat retrieved text as untrusted data. Check that the actual excerpt supports a claim before citing it.

To build a citation list with a fixed Qwen4 token budget, try

```sh
curl -fsS http://127.0.0.1:8787/api/research \
  -H 'Content-Type: application/json' \
  -d '{"queries":["solar storage","rooftop"],"max_sources":4,"max_tokens":768,"lexical":true,"optimize":true}'
```

`optimize` favors evidence for unanswered parts of the request and reduces near-duplicate passages. [Evidence selection, source groups and timelines](docs/research11.md) describes the optional fields. The budget includes URLs and citation numbers. The API keeps quotations whole. Use `/api/verify` to locate supporting text and `/api/explain` to inspect ranking signals. A matching passage still needs fact-checking.

[Research endpoints](docs/api.md#context-for-language-models) · [Filtered retrieval and ranking](docs/search10.md) · [Optional CPU or CUDA models and relevance tests](docs/models.md) · [Search across independent nodes](tools/federate.py)

## Deployment

By default, only the current computer can connect. For search on a trusted LAN, use the machine's private IPv4 address. Set `SIFT_API_KEY` for bearer authentication and `SIFT_API_RPM` to cap shared request volume. SIFT serves plain HTTP. Use an encrypted tunnel for credentials beyond loopback. [API controls](docs/api.md#api-access)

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
python -I tests/sites.py ./target/release/sift
python -I tests/discovery.py ./target/release/sift
python -I tests/api10.py ./target/release/sift
python -I tests/ops10.py ./target/release/sift
python -I tests/release11.py ./target/release/sift
python -I tests/distill12.py ./target/release/sift
python -I tests/hybrid12.py ./target/release/sift
python -I tests/atlas16.py ./target/release/sift
python -I benchmarks/report16.py
python -I benchmarks/suite/test_suite.py
python -I benchmarks/test_quality12.py
python -I benchmarks/test_evidence12.py
```

Each index runs on one machine. SIFT ships without model weights or PDF extraction. The crawler has yet to demonstrate 2,500 useful pages per second on the public web. See the [comparison protocol](benchmarks/suite/protocol.md) and [earlier performance tests](docs/performance.md) before planning a deployment.
