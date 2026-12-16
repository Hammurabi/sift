# 0.24a · Disk-only phrase recovery

**Experimental. The exact-search gate failed.** After a new process opened the snapshot with zero source bytes supplied, 177/224 ordered lists matched the positional reference. 166 queries still carried a partial-coverage flag. Reopening reproduced the first process’s URL order and flags on all 224 queries. This measures persistence separately from completeness.

[Format, limits and reproduction](format24.md) · [Paired run](https://github.com/Hammurabi/sift/actions/runs/49722745166) · [Reversible codecs](https://github.com/Hammurabi/sift/actions/runs/49716952361) · [Independent audit](gates24.json)

## The same million pages

The test used CC-MAIN-2026-47. It excluded the earlier 120,955 pages, checked all 50 selections of 20,000 pages and matched the original URL, ID and body-digest sequence. Its SHA-256 is `fe9ce4d7867f661ad61775c8545c07d47dcee02fa2a121368c94498b20b4760c`. The million-page global rankings use the same query sets and full reference answers as the archived 0.22a comparison. Imports used separate stores on the same runner. The reader under test receives only its own store. The full positional reference is confined to the benchmark.

The [first paired run](https://github.com/Hammurabi/sift/actions/runs/49716118074) passed the input checks but stopped when the ordinary reference comparison failed. Search uses a time-dependent freshness factor. The final paired run fixed system time for all three HTTP readers to 2026-12-16 00:00 UTC, between earlier successful reference runs. Monotonic elapsed times, imports and update writers ran on their normal clocks. All original query and ordered-answer hashes matched. The additional control run at 04:57 UTC used the same ordinary queries and produced a different order digest, confirming the effect of freshness. The clock override is confined to the Linux test harness.

| Search group | 0.21a shared hits | Reopened 0.24a shared hits | 0.21a ordered lists | Reopened 0.24a ordered lists | Partial queries |
|---|---:|---:|---:|---:|---:|
| Ordinary | 602/640 | 602/640 | 58/64 | 58/64 | 37 |
| Strict | 606/640 | 606/640 | 58/64 | 58/64 | 37 |
| Single terms | 237/271 | 237/271 | 24/32 | 24/32 | 28 |
| Two words | 70/131 | 86/131 | 2/16 | 6/16 | 16 |
| Four words | 0/71 | 34/71 | 0/16 | 10/16 | 16 |
| Eight words | 0/41 | 19/41 | 1/16 | 12/16 | 16 |
| Twelve words | 0/30 | 11/30 | 1/16 | 9/16 | 16 |

Shared hits count intersecting top-ten URLs. An ordered list must match every position and length, including empty results. A matching list can still have an uncertain coverage flag. Neither comparison determines human relevance. The 0.21a long-quote path can return empty lists without performing an equivalent search.

The [original 20,955 pages](frozen24.json) retained 260/260 ordered lists across the original groups, including both 106-query suites, 224/224 term hits and 28/28 pair hits. The extended long-quote probes recovered 42/66 hits. On the [100,000-page prefix](global24.json), 177/224 lists matched the positional reference. Both sets were stable on reopen.

## Total storage

| Whole store, bytes per page | 0.21a | 0.24a |
|---|---:|---:|
| Published, reader closed | 748.840349 | 747.821066 |
| Serving, including side files | 748.873117 | 747.853834 |
| Allocated blocks at publication | 749.387776 | 748.367872 |
| Maximum publication or update cost at the full size | 805.477229 | 804.449730 |
| Worst publication divided by its own prefix size | 815.211212 | 814.185681 |

The archived 0.21a publication is 748,844,445 bytes. The paired change at publication is **-1.019 B/page**. The full-size peak charges the largest observed build or serving footprint per million pages and the update peak per 999,999 survivors. The prefix comparison uses each batch's actual population. The audit flagged 0 of 50 prefixes with growth on any checked storage measure. Peak measurements use both writer accounting and sampled directory sizes. Sampling can miss transient allocations.

Totals include the database, side files and snapshot runs in the measured directory. Optional reserves were at their defaults. The separate reference databases, input downloads, trial clone used to isolate the update test, benchmark workspace and RAM are outside the measured engine directory. No source archive or external position file is required for this reader.

### Where the order bits went

* The complete adjacency extension used **42.385 B/page**, or 0.328 bits per indexed token on average. It includes 15,507,297 pre-existing pair postings moved from the legacy representation.
* The new positive pair stream used 10.691 B/page for 5,098,523 additional document/pair weights, **16.77 bits per stored weight and directed pair**. One weight can cover repeated occurrences.
* Short gaps consumed 4.472 B/page. Locations derive from previously stored excerpt boundaries.
* These numbers describe selective evidence inside the total above. They do not measure the cost of retaining all original positions.

## Speed and memory

The first row combines two opposite-order passes of the ordinary queries. Each subsequent row reports medians over three warm loopback HTTP passes alternating direction. The result cache is off. The three-pass test checks every response against that reader's first pass. Throughput is requests per second and p95 is in milliseconds. One query runs at a time. This is a same-host comparison, with no attempt to extrapolate to another CPU.

| Group | 0.21a QPS | 0.24a QPS | Reopened QPS | 0.21a p95 | Reopened p95 |
|---|---:|---:|---:|---:|---:|
| Ordinary, two passes | 1,368.1 | 1,389.5 | 1,375.6 | 1.21 | 1.20 |
| Ordinary | 1,579.4 | 1,489.6 | 1,429.9 | 1.05 | 1.17 |
| Strict | 1,223.7 | 1,115.5 | 1,135.1 | 1.23 | 1.32 |
| Single terms | 1,758.5 | 1,646.2 | 1,656.7 | 0.76 | 0.83 |
| Two words | 116.5 | 326.3 | 327.9 | 37.30 | 15.79 |
| Four words | 7,414.5 | 240.3 | 238.4 | 0.17 | 20.89 |
| Eight words | 7,288.9 | 183.7 | 179.7 | 0.15 | 34.83 |
| Twelve words | 6,995.2 | 173.4 | 172.4 | 0.16 | 35.41 |

The ordinary two-pass result was within 1% of the paired control. The three-pass median was 9.5% slower after restart. Two-word searches ran 2.81 times as fast, with incomplete coverage.

The summed batch import time was 1,227.0 s for 0.21a and 1,433.8 s for 0.24a (+16.9%). Imports ran concurrently with the two controls. The 0.24a writer prices the original frames, tries alternatives and verifies their decoded contents. Readiness took 70.74 s for 0.21a, 66.97 s on initial 0.24a open and 66.81 s on restart. The process restarted with no replay. The operating system's file cache could stay warm.

Measured peak reader RSS was 4.54, 4.71 and 4.71 GiB respectively. The reader reported 4.73 GiB of resident index structures against an internal target of 1.60 GiB. Total process memory can exceed the configured 4,096 MiB managed memory target. Consider peak RSS when sizing a deployment.

## Updates and failures

During replacement, withdrawal and compaction the paired run completed 694 continuity searches. The slowest took 140.52 ms. Visibility took 0.054, 0.028 and 18.920 s respectively. 6/6 two- and four-word update checks returned the expected URLs and 6 were marked partial.

* The [rolling test](soak24.json) exercised 120 rounds of 64 replacements with two readers. It completed 5,713 searches without fallback and reopened the final generation.
* [Fault injection](faults24.json) completed 10,000 randomized trials in addition to the deterministic restart and recovery cases. It covered interrupted allocation, writes, sync, quota errors, journal pressure and killed workers.
* On an [older 0.21a snapshot](compat24.json), 16 of 480 responses changed. All were quoted searches. The older response equality test therefore fails. Comparing both readers to 0.22a in exact mode gave 895/956 and 945/956 shared phrase hits. The 384 other responses were unchanged. Results held after six deletions.
* The [synthetic test](../tests/positions24.py) checked 360 tail probes on 1,405 pages. Ninety had a result. Returned URLs were verified against the source sequence. Two process kills, a deletion and compaction preserved the expected surviving answers.

## Exact order experiment

A separate [cost run](cost24.json) decoded all 1,014,512,847 normalized body tokens across the same million pages. The comparison below concerns just the bodies. A serving index would also need identifiers, metadata, lookup structures and the update mechanism. These experiments never supply any data to the search benchmark.

| Reversible representation or component | B/page | Bits/body token |
|---|---:|---:|
| Finite population order only | 958.21 | 7.556 |
| Burrows–Wheeler order only | 1,208.85 | 9.532 |
| Adaptive order only | 773.78 | 6.102 |
| Word multiset only | 1,356.23 | 10.695 |
| Multiset + finite population order | 2,314.45 | 18.251 |
| Multiset + Burrows–Wheeler order | 2,565.09 | 20.227 |
| Multiset + adaptive order | 2,130.01 | 16.796 |
| Compressed normalized text | 1,953.11 | 15.401 |

All three order-only rows assume the exact word multiset for each page is available. The first uses a shrinking population and a Fenwick tree. For a uniform permutation of that multiset, the mean information content is 7.516 bits per body token. Natural text has additional structure. The adaptive encoder can exploit that structure.

The adaptive encoder predicts a successor from contexts of 8, 4, 2 and 1 previous tokens. It learns the success probability of each guess, excludes rejected guesses and codes the remaining choice from its exact residual count. Independent encoder and decoder tables start empty at each 20,000-page boundary. Only the encoded order and charged multiset are needed to reproduce the sequence. Predictive errors affect compression without changing the reconstructed sequence.

The smallest complete representation tested above cost **1,953.11 B/page** for normalized text alone. The 0.21a total budget gives 5.905 bits per body token if every byte were devoted to the body. The experiments leave a substantial gap to a self-contained, fully positional search engine.

## Provenance

The [million-page report](million24.json) identifies the reader build as [`663337aaf8`](https://github.com/Hammurabi/sift/commit/663337aaf8a0dce7bfa2cabf2a9e79fc7345b067). The diagnostic codec lives in a separate example. The report hashes all three search executables. The [offline gate](../benchmarks/verify24.py) checks controls, identity, all publication windows, update continuity, restart agreement, coverage and timings. It returns a failed release decision when any required result is incomplete or slower. No change was merged to main.
