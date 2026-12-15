# SIFT 0.18a • Continuous Balanced

One `--balanced` command runs the crawler, publisher and search service. See [running and upgrading Balanced](continuous.md) before opening an existing collection. [Tested revision](https://github.com/Hammurabi/sift/commit/c4c64abb6341a7bd372d0d6d53b40cca6366a100) · [0.17a reference](https://github.com/Hammurabi/sift/commit/51f1944a98d25061357734e17f1bb7d8d4c095bf)

## What changed

| Change | Effect and verification |
| --- | --- |
| 1. Searchable source | Title and body symbol streams supply positions and original text. The [storage test](../tests/balanced18.py) checks for empty FTS and packed postings, verifies edits and backup, then damages a frame to test rejection. |
| 2. Cross-document coding | Up to 64 neighboring records share a reversible dictionary. Overlapping phrase counts, accents, punctuation, whitespace and original spellings survive. Removing a member rewrites its group. |
| 3. Integer factorization | For each eligible weight list, unfold it at several widths, divide out the first row's common factor and try a rank-one product plus sparse overrides. The postings remain exact even at the 32-bit limit. |
| 4. Per-list codes | The writer prices literal, constant, fixed-bit, empirical prefix and factor encodings including metadata. Readers support both generations of immutable runs. |
| 5. Safe pruning | A kth-score floor and bounds on the sum of two BM25 contributions let the reader skip losing runs and portions of OR lists. Strict inequalities preserve ties. Tests compare against exhaustive scoring. |
| 6. Selective caching | The reader retains recently used blocks, shared documents, rank signals and selected query columns under separate allowances. Score changes invalidate signals. Integrity checks bypass the block cache. |
| 7. Reusable workers | Each slot handles one bounded request at a time. The scheduler reuses the process across jobs, closes each read transaction and replaces a stalled worker. |
| 8. Adaptive compaction | Layer count, retired records, estimated dead bytes and relative delta sizes determine when to rebuild a range. Bounded background work and explicit manual compaction remain available. |
| 9. Graded relevance | A reproducible six-language fixture measures nDCG and reciprocal rank independently of agreement with another engine. |
| 10. Live scale tests | Published search runs during growth and edits. The tests verify counts, deletion, compaction, restart, updated markers and result order. A separate service test exercises repeated automatic refreshes. |

The [format and ranking notes](continuous.md#searchable-compressed-documents) explain the two representations. The compressed document is the positional index. Published Atlas runs still take space for frequency lookups, lengths and ranking. Dropping those runs preserves the searchable source in a backup, but restoring full speed requires republishing.

## Matched Common Crawl replay

[Raw results](measurements-0.18a.json) · [Run](https://github.com/Hammurabi/sift/actions/runs/49614212547) · [Harness](../benchmarks/evaluate18.py)

The same WET stream supplied all three stores. Of 21,261 submitted pages, 20,955 were indexed and 306 were duplicates. The replay verifies the ordered IDs, canonical URLs and body digests against the full positional index. All 106 queries returned identical ordered lists in both Balanced builds. The total is 1,045 hits because some lists contain fewer than ten results.

| Metric | 0.17a | 0.18a |
| --- | ---: | ---: |
| Ordered lists matching the full index | 106/106 | 106/106 |
| Top-ten hits shared with the full index | 1,045/1,045 | 1,045/1,045 |
| Warm queries per second | 10,675 | 14,239 |
| Warm p50 | 79.85 µs | 58.32 µs |
| Warm p95 | 153.35 µs | 109.59 µs |
| Warm p99 | 202.64 µs | 170.28 µs |
| Original ten queries, warm p95 | 74.24 µs | 59.19 µs |
| Peak reader RSS | 309.37 MiB | 291.67 MiB |
| SQLite in-use bytes per page | 4,300.07 | 3,740.25 |
| Atlas run bytes per page | 1,972.38 | 1,966.15 |
| Entire directory bytes per page | 6,274.01 | 5,707.96 |
| First publication after ingestion | 17.08 s | 17.96 s |
| Refresh without changes | 6.25 ms | 6.35 ms |
| Publish one replacement | 32.86 ms | 11.78 ms |

The full positional reference used 4,030.13 directory bytes per page. It retains a display excerpt and lacks the continuous Atlas journal and runs. The 0.18a document groups alone occupied 3,285 bytes per page in SQLite, including page allocation. Most of the saving over 0.17a came from the live store. The adaptive weight codes saved about six bytes per page across the published files. First publication took 5.1% longer. The one-edit test preserved all 23 existing files, added one delta and retrieved its new term. It times the refresh command after import.

The runner exposed an AMD EPYC 9V45. The harness pinned execution to one logical CPU and used a 4,096 MiB memory target. Each build ran four rounds in alternating order. The extended set ran ten repetitions of 106 queries per round after one warm-up per query. All 1,060 timed requests per round used Atlas. Each metric is a median across rounds. The timer includes normal result construction and excludes process startup, cold loading and HTTP transport. The original ten queries ran separately with 50 repetitions each. Hardware and filesystem caches influence timings.

## Multilingual relevance

The fixture uses 48 synthetic documents and two probes per intent, including phrases. An author assigned four relevance levels before evaluation. nDCG@10 uses gain $2^g-1$ with logarithmic discounts. MRR@10 counts the first hit graded at least 2. Missing relevant hits contribute zero. This narrow fixture measures regression on those tasks and cannot establish general search quality.

| Language | nDCG@10 | MRR@10 |
| --- | ---: | ---: |
| Arabic | 0.5806 | 0.5417 |
| English | 0.5642 | 0.3750 |
| French | 0.5680 | 0.4583 |
| German | 0.5544 | 0.3750 |
| Russian | 0.5810 | 0.3750 |
| Spanish | 0.5614 | 0.4167 |
| All 24 queries | **0.5683** | **0.4236** |

The full reference, 0.17a Balanced and 0.18a Balanced had the same scores. An Arabic replacement test checked that the previous phrase disappeared and the new phrase became searchable after a one-document publication.

## Ten million pages

[Raw results](scale-0.18a.json) · [Run](https://github.com/Hammurabi/sift/actions/runs/49614212620) · [Harness](../benchmarks/scale18.py)

The release candidate built one database with **10,000,000 distinct URLs**, verified by counting both rows and unique keys. The first 1,048,576 pages were published before the remaining imports. The service kept answering queries while the publisher added the other 8,951,424 pages. The runner exposed four logical CPUs on an Intel Xeon 6975P-C. SIFT used three compiler slots, a 4,096 MiB memory target and a 3 TB storage budget. No multi-terabyte disk was filled.

| Initial collection | Result |
| --- | ---: |
| Generated JSONL, bytes per input row | 185.28 |
| Tokens including title and URL | 150,157,488 |
| Import | 709.78 s |
| Two publication passes combined | 30.50 s |
| Import plus publication | **740.28 s** |
| Directory size | 3,861,032,026 bytes |
| Directory bytes per page | **386.10** |
| Encoded title and body payload per page | 18.01 bytes |
| Published Atlas files per page | 14.81 bytes |
| Atlas files | 2,442 |
| Disk reader resident estimate | 93.83 MiB |
| Load and listen | 333 ms |
| Unchanged manual refresh | 159 ms, zero documents compiled |
| Warm HTTP p50 / p95 / max | **9.90 / 28.87 / 34.22 ms** |

These generated records use repeated templates, a small vocabulary, unique numeric IDs, 32,768 hostnames and occasional Arabic, French and Chinese text. The 156,250 groups occupied 180,136,816 payload bytes. The harness checked that the legacy posting tables were empty. The total includes SQLite, live metadata, side files present at measurement and Atlas runs. The two payload rows above are components of the total. URL uniqueness, metadata, rankings and SQLite overhead cost far more than these short bodies. The total excludes input files and the executable. It measures logical lengths at a point in time. Startup, input generation, census and verification are outside the build timer. The resident estimate covers reader structures only.

The HTTP harness ran five timed repetitions of ten queries after warm-up with response caching disabled. Median latency for each of the three rare probes was 1.10–1.43 ms. Broad English term and Boolean probes took 21.31–25.03 ms at the median. Arabic, French and Chinese probes took 9.22–10.05 ms. The test checked known results, unique hits and repeatable ordering. A separate set of 179 probes for a known, already-published term during bulk publication measured 3.31 ms p95 with no fallback. These single-client measurements do not measure throughput under heavy concurrent demand.

### Incremental work on the same collection

| Operation | Ranges | Compiled pages | Write ms | Publish ms | Publish through reader swap ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Append 1 | 1 | 1 | 4.9 | 171.5 | 191.7 |
| Append 1,000 | 1 | 1,000 | 71.9 | 182.5 | 202.8 |
| Append 10,000 | 4 | 10,000 | 719.0 | 210.4 | 230.6 |
| Remove | 1 | 0 | 4.3 | 172.8 | 192.8 |
| Compact | 2 | 8,191 | — | 196.3 | 204.1 |
| Replace 1 | 2 | 1 | 5.5 | 174.4 | 200.6 |
| Replace 1,000 | 843 | 1,000 | 445.0 | 1448.2 | 1469.8 |
| Replace 10,000 | 2,400 | 10,000 | 5896.1 | 3505.3 | 3530.3 |

Each operation ran once. Write time includes the import or removal process. Publish time includes starting a fresh manual publisher and its file audit, plus polling while the service was queried. The final column starts at the same time as publish and ends when the reader catches up. Add the write column to the final column for the observed end-to-end delay. Scheduled publication reuses workers and also includes the wait for the next pass. Scattered replacements cover many more ranges than appending the same number of records. The 1,000 scattered replacements took **1.45 seconds to publish**, missing the 100 ms goal.

The manual compaction merged two fragmented ranges. The ordered astronomy results survived compaction and a forced service restart. The 223 concurrent probes across the eight update operations all found their known result through Atlas. After restart the test checked replacement markers, the surviving member of a deleted pair and the updated document count. SQL verified **10,011,000 distinct live URLs** at the end.

### Limits

The 75 µs warm p95 goal was met on the ten original web queries only. The broader 106-query web set took 109.59 µs. The 1,200 total and 450 Atlas bytes per page goals were missed on Common Crawl. Short generated records cannot establish web density. With a 20% Atlas pool on a 3 TB budget, 1,966 Atlas bytes per page allow roughly 305 million pages before workspace. A billion real web pages on that budget remains unverified.

## Matched million-page replay

[Raw results](paired-million-0.18a.json) · [Unchanged 0.17a workload](../benchmarks/million17.py)

We also ran the two binaries sequentially on a Linux host with an Intel Xeon Platinum 8573C, without pinning. This test uses longer, more varied generated bodies than the ten-million-page run. The two 485,405,980-byte inputs had the same SHA-256 digest. The initial snapshots each contained 50,019,804 tokens. All nine ordered result lists matched across both binaries and all three reader budgets. Each latency distribution has only 36 warm loopback requests, so small differences at the tail are noisy. Input generation, service startup and update tests are separate from initial import plus publication.

| Metric | 0.17a | 0.18a |
| --- | ---: | ---: |
| Import | 317.96 s | 100.79 s |
| Publish with three workers | 19.86 s | 10.30 s |
| Combined | 337.83 s | 111.09 s |
| Directory bytes per page | 693.01 | 554.03 |
| Atlas bytes per page | 62.23 | 61.30 |
| Disk reader, 32 MiB target, p50 / p95 | 19.77 / 29.84 ms | 17.39 / 34.28 ms |
| Disk reader, 4,096 MiB target, p50 / p95 | 20.74 / 30.86 ms | 16.29 / 31.32 ms |
| Resident reader, 8,192 MiB target, p50 / p95 | 1.73 / 2.56 ms | 1.33 / 1.99 ms |
| Append 1,000, publish only | 140.73 ms | 70.27 ms |
| Replace 1,000 scattered URLs, import | 826.44 ms | 1,955.26 ms |
| Replace 1,000 scattered URLs, publish only | 1,071.79 ms | 475.10 ms |

Initial import and publication were **3.04× as fast** at **20.1% fewer bytes per page**. The first publication started three workers for 245 ranges. The 32 MiB target put the disk directory above its advisory allowance. Both disk-reader medians improved while their p95s increased. The resident reader improved on both measures.

Scattered replacements touched 245 ranges and compiled 1,000 documents in both versions. Removing a page from a shared group also rewrites surviving source members. The combined import and publication of those changes grew from **1.90 to 2.43 seconds** despite faster publication. Each row represents one run on this host. Compare within this table because the earlier published 0.17a test ran on a different machine.

## Automatic refresh under load

[Raw results](soak-0.18a.json) · [Harness](../benchmarks/soak18.py)

On the same Xeon Platinum 8573C host as the paired million-page test, two loopback readers exercised a resident 16,384-page database. The native scheduler used a one-second interval and a 128 MiB memory target. Each of 120 rounds replaced 64 pages, checked immediate exclusion of the previous marker, then waited for the new marker to be served through Atlas. The harness killed the service, reopened it, checked the final edition, stopped it cleanly and ran an integrity check.

All **20,655** concurrent searches returned ten distinct matching results. The live path handled 1,141 of those requests. HTTP p50 was **0.82 ms**, p95 **8.10 ms**, p99 **13.24 ms** and the slowest request took **239.33 ms**. The observed delay from import completion to detecting the new published marker was 0.96 seconds at p50 and 1.02 seconds at p95. This short run tests repeated refreshes with network crawling disabled. It cannot guarantee uninterrupted operation on arbitrary workloads.

## Reproduce

Build the candidate and the pinned reference separately. Run the web test on Linux with GNU time and network access to Common Crawl. Add `--fixture-only` for the graded test alone. The scale tests generate their input locally in a temporary directory. They can take tens of minutes and require several GiB of free space. A `--pages 16384` rehearsal of `scale18.py` exercises the lifecycle without qualifying as a scale result.

~~~sh
cargo build --release --locked --bin sift
git worktree add --detach ../sift-017 51f1944a98d25061357734e17f1bb7d8d4c095bf
(cd ../sift-017 && cargo build --release --locked --bin sift)
S=./target/release/sift
OLD=../sift-017/target/release/sift
python3 -I benchmarks/evaluate18.py "$S" "$OLD" --output evaluate18.json
python3 -I benchmarks/scale18.py "$S" --pages 10000000 --output scale18.json
python3 -I benchmarks/million17.py "$OLD" --output prior-million.json
python3 -I benchmarks/million17.py "$S" --output current-million.json
python3 -I benchmarks/soak18.py "$S" --rounds 120 --output soak18.json
~~~
