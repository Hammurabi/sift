# SIFT 0.23a on the same million pages

**Experimental branch.** The optional Linux RAM reader reproduced all 224 ordered result lists from 0.22a's reference, including every long quote, while keeping the service directory below 0.21a's total. The disk-only reader recovered 71/131 quoted-pair hits. Cold recovery of complete phrase coverage still depends on the source, and some workloads were slower. The combined release checks failed.

[Measured code](https://github.com/Hammurabi/sift/commit/dfb03d141b0753c592c80aed03d2eb74df1c200d) · [Run](https://github.com/Hammurabi/sift/actions/runs/49694273220) · [Linux and Windows tests](https://github.com/Hammurabi/sift/actions/runs/49694273275) · [Operations](positions23.md) · [Reproduction](replay23.md)

## Quality

The corpus contains 50 consecutive 20,000-document windows from CC-MAIN-2026-47. The manifest, selected records, document identities, query hashes and positional reference rankings were checked against the earlier runs. The ordered population SHA-256 is `fe9ce4d7867f661ad61775c8545c07d47dcee02fa2a121368c94498b20b4760c`.

| Query set | 0.21a hits | Disk hits | RAM hits | Disk lists | RAM lists |
|---|---:|---:|---:|---:|---:|
| Ordinary | 602/640 | 602/640 | 640/640 | 58/64 | 64/64 |
| Strict evidence | 606/640 | 606/640 | 640/640 | 58/64 | 64/64 |
| Sampled terms | 237/271 | 237/271 | 271/271 | 24/32 | 32/32 |
| Quoted pairs | 70/131 | 71/131 | 131/131 | 2/16 | 16/16 |
| Four words | — | 29/71 | 71/71 | 9/16 | 16/16 |
| Eight words | — | 18/41 | 41/41 | 11/16 | 16/16 |
| Twelve words | — | 11/30 | 30/30 | 9/16 | 16/16 |

A hit is a URL shared with the reference top ten for its query. A list matches only when every URL is present in the right order. The RAM reader also reproduced all lists after a fresh process and source replay. The lexical test asks for adjacent normalized words. The strict test requires retained literal body evidence. These sampled results do not guarantee relevance or literal coverage on arbitrary pages.

## Total disk use

| Measurement | Archived 0.21a | 0.23a |
|---|---:|---:|
| Closed store, logical bytes | 748,844,445 | 748,358,764 |
| Closed store, allocated bytes | 749,391,872 | 748,896,256 |
| Closed bytes/page | 748.844 | 748.359 |
| During publication, peak bytes | 805,477,229 | 804,991,548 |
| Peak bytes/page at 1M | 805.477 | 804.992 |
| Largest rolling prefix peak, bytes/page | 815.211 | 814.723 |
| Live edit and compaction peak, bytes | 751,854,106 | 751,369,206 |

While serving the full million, the RAM process used **748,489,836 logical disk bytes** (748.490 B/page), including 131,072 bytes of SQLite shared memory and 0 WAL bytes. The total allocated size was 749,031,424 bytes. This leaves 354,609 logical bytes below even the archived closed-store ceiling. The disk reader opened at 748,391,532 bytes. All 50 publication windows were checked against 0.21a at their own sizes. All 50 passed their historical storage limits.

There is a separate stricter comparison. Opening 0.21a on a fresh copy of the **newly compressed** store used 748,391,532 bytes. The long-running RAM process used 98,304 more bytes in that comparison because its SQLite shared-memory file had grown during ingestion. The allocated difference was 102,400 bytes. These two differences account for both failed million-page RAM checks. No position sidecar, source file or disk queue was added. The v4 writer compares lossless residual encodings, keeps the smaller frame and attempts a nonblocking WAL truncation before explicit compaction. The archived [0.22a disk-based exact mode](https://github.com/Hammurabi/sift/blob/sift-0.22a/docs/global-million-0.22a.json) required 3,391.55 B/page published and 3,448.18 at peak.

## Search speed

One client sent loopback HTTP requests with result caching disabled. The original two-pass ordinary test gave **1,979.3 requests/s** for RAM positions, 1,130.7 for the disk reader and 976.9 for 0.21a in the RAM comparison. Their p95 times were 0.659, 1.402 and 1.602 ms. The archived 0.21a result was 952.09 requests/s. The archived disk-based 0.22a result was 155.42.

The table uses the median of three subsequent warm passes. The 0.21a column is the same-runner control for RAM. Blank baselines indicate unsupported queries in 0.21a.

| Workload | 0.21a req/s | Disk req/s | RAM req/s | 0.21a p95 ms | RAM p95 ms |
|---|---:|---:|---:|---:|---:|
| Ordinary | 1,019 | 1,155 | 2,074 | 1.529 | 0.635 |
| Strict evidence | 833 | 897 | 1,413 | 1.785 | 0.916 |
| Sampled terms | 1,206 | 1,355 | 2,533 | 1.158 | 0.704 |
| Quoted pairs | 91 | 58 | 3,555 | 47.854 | 0.361 |
| Four words | — | 64 | 4,125 | — | 0.427 |
| Eight words | — | 127 | 4,632 | — | 0.451 |
| Twelve words | — | 140 | 4,761 | — | 0.392 |

Warm results benefit from decoded postings and source-offset reuse. On the first pass, ordinary requests averaged 2.428 ms for RAM and 1.246 ms for 0.21a. Quoted pairs averaged 7.005 ms and 11.263 ms. This pass includes benchmark identity checks and can reuse terms from earlier groups. It is distinct from the warmed timing loop. Summed wall time for the 50 candidate import steps including live source delivery was 29.79 minutes, against 20.55 minutes in the archived 0.21a job. Import timings span different machines and include concurrent control work.

## RAM and restart cost

| Measurement | 0.21a | Disk | RAM positions |
|---|---:|---:|---:|
| Peak reader RSS through queries, MiB | 4,653.4 | 4,649.5 | 5,296.2 |
| Fresh process to full reader readiness, seconds | 92.86 | 92.53 | 457.86 |

The RAM run added 642.9 MiB to peak query RSS versus the 0.21a control. The live index covers 1,034,466,717 tokens. Reader RSS reached 5,367.3 MiB through live edits. The importer separately reached 505.4 MiB. The 6,000 MiB positional allowance and 4,096 MiB managed process setting were configured separately. Neither represents a hard RSS limit.

On a fresh RAM reader the first explicitly incomplete search returned in 4.72 seconds. Full exact coverage required fetching and decompressing 9,100,797,509 WET bytes after expansion in 66.96 seconds and spending 386.06 seconds on replay across the batches. The first complete phrase response arrived after **7 minutes 38 seconds**. This was a process restart. The operating system file cache could still be warm. Reader RSS peaked at 5,429.5 MiB through restart and verification. The replay sender peaked at 91.9 MiB. Downloading original archives into memory is a benchmark recovery procedure. SIFT does not automatically reconstruct missing text when it starts. A self-hosted archive would consume additional storage. If the original page has changed, older positions can remain unavailable until a fresh crawl is published.

## Updates and recovery

The million-page RAM process stayed open across the 50 windows, the 100k checkpoint and the edit trial. An edit appeared in 44.2 ms, withdrawal refresh took 42.3 ms and compaction took 22.06 s. All marker, pair and four-word checks passed. The monitor issued 834 searches during the edit trial, observed 0 transitions with incomplete coverage and recorded a maximum of 20.21 ms. These are sampled observations. Commit and volatile delivery are distinct steps. A missed delivery produces a flagged gap.

The disk reader flagged partial coverage on the pair and four-word probes after edits, removals and compaction. The default rolling store survived [10,000 randomized fault trials](faults23.json) and [120 update rounds](soak23.json) with 6,282 searches and zero fallbacks. These tests simulate process interruption and I/O errors. They do not establish immunity to hardware failures. The Linux service test covered 25 phrase probes, a recrawl, withdrawal, compaction and cold replay. In the [9,000-page differential fixture](compat23.json), 16 of 480 responses changed before and after removals. All changes were quoted searches. Shared phrase hits rose from 448/478 to 473/478 and all 384 non-phrase responses stayed identical in each phase.

## Smaller cohorts

The original 20,955-page RAM run matched 106/106 ordinary and 106/106 strict lists, 224/224 term hits, 28/28 quote hits and all 48 longer phrase lists. Its serving size was 734.20 B/page and its peak was 871.91 versus 734.67 and 872.46 in 0.21a. Ordinary throughput was 2,854.9 versus 2,893.1 requests/s on this mixed workload. On the median-of-three test, ordinary and sampled-term requests each missed their throughput, p50 and p95 targets. The 100k global RAM checkpoint passed all 180 required checks. The five-store test used the disk reader only.

| Population | Disk | RAM | Recovery |
|---|---|---|---|
| Original 20,955 | [Disk](frozen23.json) | [RAM](frozen23ram.json) | [Restart](cold23-frozen.json) |
| Five independent 20k stores | [Disk](matched23.json) | — | — |
| Global 100k prefix | [Disk](global23.json) | [RAM](global23ram.json) | — |
| Global million | [Disk](million23.json) | [RAM](million23ram.json) | [Restart](cold23-global-million.json) |

Run `python3 -I benchmarks/verify23.py --strict` to recompute the checks. The combined verdict is expected to fail because the disk-only reader lacks full coverage and some timing and same-file checks miss their targets. The [compact check summary](gates23.json) records the failures by report. [0.21a historical data](global-million-0.21a.json) gives the original storage ceilings.
