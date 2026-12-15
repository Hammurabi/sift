# SIFT 0.10 storage and retrieval

**For research and quotation, keep the full positional index.** Try token compression when space matters and the host has spare ingest CPU. For a URL finder, compare discovery with a representative set of queries before committing a large collection. Missing source words require reingestion.

## One complete Common Crawl object

![Packed index and query results](storage10.svg)

SIFT streamed the same November 2026 WET object to five local writers. Each ended with 20,955 indexed pages. The document IDs, URLs and normalized source digests matched. No archive was saved. All indexes were packed and checked before search. GitHub Actions ran the Linux release binary on one logical CPU. The figures are specific to this corpus, toolchain and runner. The build used rustc 1.100.1. The test checks document identity and ordered URL parity between lossless and default search on both ordinary and strict queries.

| Policy | B/page | Folder B/page | Display B/page | Index B/page | Warm q/s | Direct q/s | p95 μs | Common URLs | Common strict | Host MB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Default | 4,054 | 4,056 | 738 | 2,748 | 1,730 | 1,718 | 1,082 | 100 / 100 | 81 / 81 | 839.8 |
| Lossless tokens | 3,939 | 3,940 | 644 | 2,748 | 1,829 | 1,473 | 1,040 | 100 / 100 | 81 / 81 | 857.3 |
| Discovery 640 | 757 | 759 | 132 | 157 | 10,433 | 7,527 | 118 | 31 / 100 | 18 / 81 | 169.2 |
| Discovery 384 | 649 | 651 | 82 | 113 | 11,335 | 9,235 | 108 | 35 / 100 | 15 / 81 | 155.9 |
| Discovery 1024 | 979 | 981 | 249 | 238 | 7,585 | 5,125 | 177 | 37 / 100 | 22 / 81 | 199.4 |

**B/page** counts live SQLite pages. **Folder** counts files present at measurement, including free space in the database file and any remaining side files. Neither includes a separate crawler frontier of production size, backups, executable, model weights or temporary merge headroom. **Display** includes the title, body and any shared group payload. **Index** counts whole FTS and packed-index database pages. The remaining bytes include URL keys, metadata, B-tree overhead and other tables.

**Warm** is the median of four 200-query trials, alternating writer order. A client runs ten lexical queries with top-ten display results after one warm-up per query. **Direct** is four extra trials with `--no-display-cache`. They still benefit from warm disk pages and index metadata. The p95 column reports the median warm 95th percentile in microseconds. No HTTP result cache or model inference participates. Timings vary between hosts. The test does not establish first-query latency or throughput under concurrent writes.

**Common URLs** counts the intersection of the two top-ten URL sets for each query, summed across queries. The denominator counts baseline hits. **Common strict** repeats this with evidence-only search. Discovery 640 returned 100 hits versus 100 by default and 71 strict hits versus 81. Overlap quantifies a ranking change. It cannot establish relevance, recall or factual accuracy. The [relevance tool](models.md) accepts separate human judgments.

**Host MB** measures Linux process output for import and packing in decimal MB. Discovery 640 reduced those writes by 79.8% in this run. No inference about lifetime drive writes is possible without measurements from the target system. This comparison omits revisits, sustained merges, checkpoints during online traffic and SSD firmware amplification. Lossless compression increased host writes by **2.1%** despite producing a smaller database.

The 384-byte target produced **649 bytes per live row**. It overlapped more baseline URLs than the 640-byte trial on these ten queries, yet kept fewer of the strict evidence results. Even at 1,024 bytes, only 22 of 81 baseline strict hits retained their place in the top ten. Query selection, changed term frequencies and document length normalization matter. Do not choose an evidence policy from throughput alone.

## What paid for the savings

The full positional index accounted for **2,748 bytes/page**. Lossless displays saved 94 bytes per page in the fields. The writer selected 12,329 token bodies with reconstructed titles, 598 joint frames and 787 standalone token frames. 12 rows used a shared display group. The largest reduction came from indexing fewer positions, at a cost in coverage. No pages qualified for the premium allocation in this WET test. Premium eligibility needs both a high quality score and room under the target. Its 3% setting is a budget, not a guaranteed share of records.

The ordinary Qwen4 implementation agreed with the reference on **22,288 fields and 1,077,262 IDs**. The [selection trial](tokenizers.md) used field-specific cross-validation. Production uses immutable tables, the optional SIFT phrase vocabulary, token and decimal rANS, existing byte codecs, and Zstandard. The frame selector charges the full header.

A separate [256-record codec diagnostic](https://github.com/Hammurabi/sift/actions/runs/49456745995) used generated Arabic, weather, URL and numeric examples. Independent Zstandard frames took 42,582 bytes. Huffman took 35,527, plain token rANS 36,189, conditional token rANS 32,159 and choosing among them plus numerical coding took **26,140**. The four methods won 128, 37, 27 and 64 records respectively. This is a synthetic codec comparison and excludes database costs.

## Sample sensitivity

The first 5,000 eligible records from the same stream produced 4,906 pages. The sample overlaps the full object. It is a check on scale, not independent validation. With the display cache, repeated lossless queries ran at 4,379/s. With that cache disabled they ran at 2,758/s.

| Policy | B/page | Folder B/page | Display B/page | Index B/page | Warm q/s | Direct q/s | p95 μs | Common URLs | Common strict | Host MB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Default | 4,017 | 4,023 | 734 | 2,678 | 3,822 | 3,865 | 380 | 100 / 100 | 80 / 80 | 146.4 |
| Lossless tokens | 3,881 | 3,887 | 630 | 2,678 | 4,379 | 2,758 | 345 | 100 / 100 | 80 / 80 | 145.1 |
| Discovery 640 | 795 | 802 | 124 | 175 | 15,404 | 10,159 | 77 | 47 / 100 | 22 / 80 | 22.9 |

On 10,000 generated pages the base writer frequently had an inexpensive alternative already. These rows use automatic tiers for every policy. The generated fixture varies substantially from web text. Its eight queries and low overlap illustrate how strongly the outcome depends on the corpus.

| Policy | B/page | Folder B/page | Display B/page | Index B/page | Warm q/s | Direct q/s | p95 μs | Common URLs | Common strict | Host MB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Default | 940 | 943 | 330 | 199 | 3,585 | 3,806 | 827 | 73 / 73 | 63 / 63 | 55.5 |
| Lossless tokens | 940 | 943 | 330 | 199 | 3,815 | 3,805 | 652 | 73 / 73 | 63 / 63 | 55.5 |
| Discovery 640 | 609 | 612 | 154 | 73 | 4,618 | 4,519 | 811 | 7 / 73 | 2 / 63 | 38.1 |

## Reproduce

Run from a checkout on Linux. The benchmark needs GNU time, Python 3 with SQLite dbstat support and a stable Rust toolchain. Web workloads stream the archive over HTTPS.

```sh
cargo build --release --locked
python3 -I benchmarks/discovery.py ./target/release/sift
python3 -I benchmarks/discovery.py ./target/release/sift --workload wet
python3 -I benchmarks/discovery.py ./target/release/sift --workload wet --full-object --sweep
```

[Complete run](https://github.com/Hammurabi/sift/actions/runs/49456746022) · [Prefix run and ID check](https://github.com/Hammurabi/sift/actions/runs/49456294045) · [Measurements](measurements-0.10.json) · [Capacity worksheet](sizing.md) · [Queries](../benchmarks/compare.py)
