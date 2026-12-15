# SIFT 0.8 measurements

For the current comparison with 0.9, see [mixed search, write volume and larger collections](live.md).

[Download the measurement data](measurements-0.8.json) · [Storage worksheet](sizing.md) · [Index design](index.md)

The charts in the [README](../README.md) answer three different questions. How quickly can a search return a page of results? How much work reaches storage during an update? How quickly does each engine find ten document IDs? The cost of returning a useful excerpt is part of the first measurement only.

The main runs used [0.8 at 8174b6e](https://github.com/Hammurabi/sift/commit/8174b6eba1209c953b16b3f4d4fb3a2ed3aeb27b) in release mode. The larger replay used [197fd5d](https://github.com/Hammurabi/sift/commit/197fd5db0b59c180233efb0b413c7c53fa2e3629) before a change to the allocation size of the score cache and to collector pacing. GitHub-hosted machines vary. Compare paired builds within each job. Avoid ratios across runners.

## Full results on one CPU

[Run and logs](https://github.com/Hammurabi/sift/actions/runs/49434714172) · [Queries and harness](../benchmarks/compare.py) · [Source stream](../benchmarks/web.py)

One Linux logical CPU, one caller, lexical top ten with stored fields and snippet selection. The harness warms the query list, then times 200 searches, alternating binary order across four rounds. Each cell is a median of the four round statistics. HTTP, process startup, final JSON wire encoding and the HTTP response cache are outside this time.

The two binaries consumed the same records. The test checks ordered URL, title and snippet triples and candidate counts for 8 generated, 10 template and 10 web queries before and after consolidation. All 28 matched. This tests fidelity to the baseline on these queries. It does not evaluate whether a human would prefer the ranking.

| Collection | State | 0.6 QPS | 0.8 QPS | 0.6 p95 ms | 0.8 p95 ms | 0.6 p99 ms | 0.8 p99 ms |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Generated, 10,000 | After import | 959 | 983 | 1.883 | 1.856 | 1.915 | 1.880 |
| Generated, 10,000 | Packed | 2,203 | 5,425 | 1.055 | 0.613 | 1.068 | 0.627 |
| Templates, 4,096 | After import | 449 | 452 | 4.138 | 4.120 | 4.243 | 4.169 |
| Templates, 4,096 | Packed | 1,461 | 2,749 | 1.353 | 0.730 | 1.381 | 0.742 |
| Web, 4,906 | After import | 1,216 | 1,209 | 1.967 | 1.960 | 1.993 | 1.993 |
| Web, 4,906 | Packed | 2,298 | 5,232 | 0.753 | 0.284 | 0.769 | 0.300 |

All three small collections were below automatic rollover when imported. The new packed scorer helps after `pack`. The web sample was **0.6% slower** before packing. Consolidating the web prefix took 1.39 s on 0.6 and 1.71 s on 0.8. The 0.8 query path spends less time looking up metadata, with some extra computation during packing.

| Packed corpus | Index change | Live DB change | Candidates visited | Exact metadata reads | Score table bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Generated | +1.89% | -3.01% | 130,200 | 4,075 | 10,912 |
| Templates | +2.56% | -19.29% | 147,000 | 3,400 | 5,712 |
| Web | -1.14% | -2.82% | 87,480 | 2,020 | 5,712 |

The counters come from a separate 200-query replay after warmup. A candidate can occur on many searches. The score table includes pointer slots and populated lines. A miss can still be skipped using the full legal boost range. [How interval pruning works](index.md#scoring-without-reading-every-metadata-row)

The [earlier paired run](https://github.com/Hammurabi/sift/actions/runs/49433595142) measured 1,253 → 2,661 QPS on the same packed web prefix. The speedup was 2.12× there and 2.28× in the final run. Absolute rates varied materially. The web check requires at least 1.25× the paired baseline, lower p95 and p99 and fewer live database and index bytes. A failure marks the comparison job red. It does not roll back a deployment.

## Larger collections

[Consolidation run](https://github.com/Hammurabi/sift/actions/runs/49433595378) · [Scale script](../benchmarks/scale.py) · [Capacity worksheet](sizing.md)

One pass of 100 timed searches per state, ten queries per collection, one logical CPU. Each collection retained its ordered results through packing. The generated run also exercised broad queries, top-100 replay and a corrupted optional filter in a disposable copy.

| Collection | Pending before pack | Mixed QPS | Packed QPS | Packed p95 | Live bytes/page |
| --- | ---: | ---: | ---: | ---: | ---: |
| Generated, 120,000 | 5,312 | 163 | 536 | 6.629 ms | 830 |
| Web, 20,955 | 8,552 | 231 | 1,575 | 1.129 ms | 4,048 |

The paired web benchmark streamed the first 5,000 submitted records of `CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz` into both stores and retained 4,906. The larger web run consumed the whole object. Neither job kept a WET copy. One crawl object cannot represent the public web.

## Inside the engine

[Linux component tests](https://github.com/Hammurabi/sift/actions/runs/49434714113) measure specific loops. On a dense list of 65,536 postings, separate streams and block pruning raised top-64 selections from 806 to 1,841 per second while increasing encoded bytes from 118,280 to 119,362. The reader skipped 40 blocks. The sparse case skipped zero blocks. These figures exclude much of a real query.

A synthetic two-term directory test with 256 segments reduced attempted dictionary probes from 512 to 1 on a repeated lookup. The hot directory can be slower on very small indexes. A separate CLI test imported 1,250 documents at 32 MiB, consolidated them, and returned the same ranked results with 32 and 8,192 MiB plans. It measured budgets and correctness, without asserting a resident memory limit.

## Process startup and concurrent ingestion

[Service run](https://github.com/Hammurabi/sift/actions/runs/49434714081) · [Client and importer](../benchmarks/service.py)

SIFT 0.7 is the immediately preceding release. Each store started with the same 10,000 generated pages and eight queries. The process-cold test includes launching the binary, opening the index, serializing one response and exiting, with the OS cache left alone. There were 128 CLI launches per build. The warm in-process test used four rounds of 800 queries. Both were pinned to one logical CPU.

HTTP used four workers, four clients, no response cache and two logical CPUs shared by the test and server. The stable phase sent 512 requests to each build. During ingestion another process added 4,096 pages. Of 1,024 requests per build, 1,018 and 1,023 fell entirely within the respective import process lifetimes. These figures describe single HTTP runs and include the loopback client. They do not measure a live network crawl.

| Trial | Version | QPS | p50 ms | p95 ms | p99 ms |
| --- | --- | ---: | ---: | ---: | ---: |
| Fresh process | 0.7 | 175 | 5.730 | 7.144 | 8.291 |
| Fresh process | 0.8 | 175 | 5.805 | 7.439 | 7.750 |
| Warm engine | 0.7 | 1,170 | 0.997 | 1.931 | 2.002 |
| Warm engine | 0.8 | 2,826 | 0.236 | 1.084 | 1.128 |
| HTTP, stable | 0.7 | 1,049 | 2.875 | 8.706 | 10.558 |
| HTTP, stable | 0.8 | 1,903 | 1.620 | 4.592 | 6.150 |
| HTTP, importing | 0.7 | 553 | 6.256 | 15.457 | 19.322 |
| HTTP, importing | 0.8 | 1,173 | 2.600 | 8.032 | 9.887 |

Cold CLI throughput was effectively flat, with p95 higher on 0.8. For repeated searches, keeping the process open avoids paying the launch cost each time. The service test checked the candidate count, pagination flag, ordered IDs, URLs, titles and snippets before and after ingestion. It also checked a 0.7 store opened by 0.8, updated and consolidated. The [0.6 migration test](../benchmarks/migration.py) separately injects transaction failures and checks recovery.

## Write volume

[Paired write run](https://github.com/Hammurabi/sift/actions/runs/49434714081) · [Write harness](../benchmarks/wear.py) · [Operating guidance](operations.md#write-pacing)

The test imported 10,000 linked documents, packed twice, replayed identical content, ran five maintenance passes and two PageRank rebuilds, changed 500 documents and packed the changes. Each step ran in its own CLI process. Both builds ended with the same document digest and matching graph values within the harness tolerance. The job fails if total accounted writes do not fall.

| Work | 0.7 MiB | 0.8 MiB | Change |
| --- | ---: | ---: | ---: |
| Initial import | 99.371 | 45.188 | -54.5% |
| Update 5% | 14.738 | 10.445 | -29.1% |
| Pack + repack | 13.094 | 13.285 | +1.5% |
| Two PageRank runs | 3.090 | 1.746 | -43.5% |
| Repeat pack, identical replay and maintenance | 0.363 | 0.191 | -47.3% |
| Total | 130.656 | 70.855 | -45.8% |

The runner used Linux `wait4` output-block accounting (`ru_oublock × 512`). It charged 137,003,008 bytes to 0.7 and 74,297,344 to 0.8. The 0.8 final live database was 9,252,864 bytes, slightly larger than 0.7's 9,211,904 bytes. Most saved traffic came from the initial import. A separate [frontier test](https://github.com/Hammurabi/sift/actions/runs/49434714113) reduced WAL frames from 64 to 2 for 32 ready jobs committed together.

These numbers include opening and closing the store. They exclude fixture preparation, validation and unrelated processes. The manual workload runs without automatic write pacing. Its process counters differ from SIFT's WAL payload meter and the SSD's physical writes. A 45.8% reduction in this test does not imply a corresponding increase in drive lifetime.

## Cross-engine retrieval

[Six-order trial](https://github.com/Hammurabi/sift/actions/runs/49434714265) · [Python harness](../benchmarks/engines.py) · [Lucene adapter](../benchmarks/LuceneBench.java)

| Top ten IDs | Median QPS | QPS range | p50 ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Lucene 9.12.3 | 10,807 | 8,034–10,961 | 0.049 | 0.088 | 2.092 |
| SIFT 0.8 | 8,540 | 8,356–8,567 | 0.108 | 0.228 | 0.240 |
| SQLite 3.46.1 FTS5 | 399 | 383–401 | 1.417 | 8.709 | 12.298 |

Lucene delivered the highest median throughput and the lowest p50 and p95. SIFT had the lowest p99. The six-run QPS ranges for SIFT and Lucene overlap.

An [earlier, shorter test](https://github.com/Hammurabi/sift/actions/runs/49433595234) gave the opposite throughput order, with 15,574 QPS for SIFT and 5,749 for Lucene. It used just 1,000 warmups and 500 timed queries per trial. The longer run reduces sensitivity to startup effects, particularly JVM compilation. It also ran on a different virtual machine, so we cannot attribute the reversal solely to warmup.

The harness indexes the same 50,000 generated ASCII bodies and runs 20 repeated queries, including ten terms, five conjunctions and five disjunctions. Each engine has a single logical CPU. Every order of the three engines runs once. Each trial warms 10,000 searches then times 5,000. The table gives medians of the six trials, plus the lowest and highest observed throughput. These small, repetitive queries favor cached data. A larger vocabulary or shifting set of requests can change the result.

- **SIFT** opens a read snapshot per query, parses the query, scores the fully packed index and returns the first ten IDs. Fixed-length title and URL fields do not contain query terms. `bench --retrieval-only` skips metadata boosts, snippets, vectors and HTTP.
- **Apache Lucene** uses Core 9.12.3 with the standard analyzer, BM25 similarity, one shared reader and the query cache disabled. Java constructs term and Boolean queries and returns internal document IDs. Translating stored IDs for verification happens outside the timer.
- **SQLite FTS5** uses a contentless table, Unicode tokenization and `MATCH` with `ORDER BY rank LIMIT 10`. The timer includes Python's SQLite driver and converting ten rows.

Each trial uses a new SIFT process, JVM or SQLite connection. Startup and opening the reader are excluded. Java uses JDK 21, one active processor and a 1 GiB maximum heap. JIT compilation and garbage collection can still affect measured runs. No engine caches an entire response.

The harness checks document counts, total hits returned and a sentinel query with exactly ten known matching IDs. It does not assert identical rankings on all 20 queries. The field structures, parsers, language runtimes and BM25 implementations differ. Index byte counts would compare different stored data, so they are excluded from the chart.

The separate [published chart](published.svg) transcribes the mean and p99 for top-1,000 union queries from [PISA's SIGIR 2025 presentation](https://pisa-engine.github.io/static/SIGIR2025-2.pdf#page=20), converted from microseconds to milliseconds. The original [Search Benchmark, the Game](https://tantivy-search.github.io/bench/) uses a different protocol. SIFT did not participate in that experiment. For longitudinal Lucene results, see the [Lucene nightly benchmarks](https://benchmarks.mikemccandless.com/index.html).

## Reproduce the tests

Use Linux with a disk-backed temporary directory, stable Rust, Python 3, JDK 21 and Maven. Run from the repository root. The first example works on the six offline pages.

```sh
cargo build --locked --release
SIFT=./target/release/sift
"$SIFT" --dir ./bench-demo import examples/pages.jsonl
"$SIFT" --dir ./bench-demo pack
"$SIFT" --dir ./bench-demo check
"$SIFT" --dir ./bench-demo bench --iterations 500 --query solar --query storage
"$SIFT" --dir ./bench-demo bench --retrieval-only --iterations 500 --query solar
```

Build [0.6](https://github.com/Hammurabi/sift/commit/68506cf8829e1bf5d883a11da123876d49ff1000) and [0.7](https://github.com/Hammurabi/sift/commit/b90b3aa9c475b8dbeaea9ada31e0495e77de1bbe) with the same toolchain in separate checkouts. Set `SIFT06` and `SIFT07` to those binaries. The workflows for [paired search](../.github/workflows/compare-index.yml), [service and storage](../.github/workflows/service.yml) and [cross-engine retrieval](../.github/workflows/engines.yml) contain the exact build commands.

```sh
python3 -I benchmarks/compare.py "$SIFT06" "$SIFT"
python3 -I benchmarks/migration.py "$SIFT06" "$SIFT"
python3 -I benchmarks/scale.py "$SIFT"
python3 -I benchmarks/service.py "$SIFT07" "$SIFT"
python3 -I benchmarks/wear.py "$SIFT07" "$SIFT"

# Network access to Common Crawl
python3 -I benchmarks/compare.py "$SIFT06" "$SIFT" --workload wet --web-gate
python3 -I benchmarks/scale.py "$SIFT" --wet

# Network access to Maven Central
mvn -B --strict-checksums org.apache.maven.plugins:maven-dependency-plugin:3.8.1:get \
  -Dartifact=org.apache.lucene:lucene-core:9.12.3 -Dtransitive=false
python3 -I benchmarks/engines.py "$SIFT" \
  "$HOME/.m2/repository/org/apache/lucene/lucene-core/9.12.3/lucene-core-9.12.3.jar"
```

For your own workload, keep query logs private, replay a representative mix of frequent and rare searches, compare stable and updating collections separately, and record p95, p99, live bytes per document and drive-reported writes. Evaluate relevance on judged results before changing the ranking policy.
