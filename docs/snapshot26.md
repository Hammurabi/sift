# SIFT 0.26a exact search on one million pages

[Measured code](https://github.com/Hammurabi/sift/commit/665577919abb054e33c15396b43a3e18ae224387) · [Merged 0.25a](https://github.com/Hammurabi/sift/commit/700840a3abb0612d2d0448bf739eac29f8682a02) · [Common Crawl run](https://github.com/Hammurabi/sift/actions/runs/49935645143) · [Linux and Windows tests](https://github.com/Hammurabi/sift/actions/runs/49935645208) · [Independent verification](checks26.json)

The two 0.26a processes matched all **224 ordered top-ten lists** with zero partial responses and no source replay. Compared with the merged 0.25a binary on the same host, the slower launch took 48.4% less time and the larger peak reader RSS fell 7.5%. Import time fell 3.15% and the published directory shrank by 2,351,318 bytes. All 42 warm throughput comparisons across the three collections passed.

![Resource and throughput comparisons across both launches](snapshot26.svg)

## What changed

* The writer interns normalized token bytes once per range. During construction a hash directs the lookup and a full byte comparison resolves collisions. Large ranges start first and workers take further ranges as they finish. The writer releases original text buffers before compressing each verified input range. It publishes in the original page order. A token-by-token prefix check preserves words at an excerpt boundary. The writer selects the smaller of Zstandard levels 12 and 18 for metadata frames with at least 256 pages and verifies the entire range after encoding.
* On startup the reader assigns successive token ordinals to body, title and URL intervals. It builds occurrence chains in a single scan. A counting pass arranges the vocabulary in hash buckets. One hint per 64 tokens and three field boundaries per page map any ordinal back to its document, field and position. A phrase cannot cross a boundary.
* After interning, a wide enough lookup table carries the first two spelling bytes inside its existing bucket and slot bits. For prefix $p$ and suffix $s$, the high 16 bits are the XOR of the high 16 bits of the suffix hash and $(40503p) \bmod 65536$. The odd multiplier makes this reversible for a fixed suffix. Comparing the literal suffix plus these bits checks the whole spelling. A one-byte word uses zero padding. Small tables keep full spellings.
* The reader stores singleton ordinals in three bytes. For a repeated spelling take the positive gaps $g$, counting from one for the first occurrence. Let $k$ be the nonnegative part of the integer mean of $\lfloor\log_2 g\rfloor$ minus one. Store the low $k$ bits of $g-1$ and a gamma code for $q=1+\lfloor(g-1)/2^k\rfloor$. That costs $k+1+2\lfloor\log_2 q\rfloor$ bits per gap before the list header and padding. The log statistic limits the influence of isolated large jumps. Decoding is exact for every allowed $k$.
* Excerpts share byte-identical title prefixes and small compressed blocks in memory. A lookup expands up to 4 KiB or one larger excerpt. A six-byte entry locates each suffix. At one million pages the reader uses 3,426.6 MiB for the in-memory positional structure, including spellings, and 632.2 MiB for the compressed excerpts.
* For eligible posting lists, 256 bands bound the possible impact of term frequency and length. The reader retains a margin above the largest possible boost, evaluates candidates in full precision and breaks ties by stable ID. It uses the general path when withdrawals or changed averages invalidate the bound. Strict searches expand to the original lexical window when a shorter prefix cannot establish the requested page.
* Each HTTP connection stays with one worker. Windows and single-CPU hosts use one acceptor feeding bounded queues. Other hosts can accept connections directly on each worker. Hyper handles HTTP/1 framing. The exact reader serializes typed hits directly into JSON and rechecks withdrawal visibility. Requests still use the configured host, origin, authorization and rate checks.

## Results on the same inputs

| Pages | Ordinary lists | Strict lists | Term hits | Pair hits | Long lists | Reopened lists | Partial |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| [20,955](frozen26.json) | 106/106 | 106/106 | 224/224 | 28/28 | 48/48 | 308/308 | 0 |
| [100,000](global26.json) | 64/64 | 64/64 | 248/248 | 96/96 | 48/48 | 224/224 | 0 |
| [1,000,000](million26.json) | 64/64 | 64/64 | 271/271 | 131/131 | 48/48 | 224/224 | 0 |

The original 20,955 pages are a separate sample. The global 100,000 pages form the first five windows of the million. Term and pair hits count individual URLs. Ordered lists require identical lengths and ranks, including empty results. These are reference agreement tests. They provide no human relevance judgments.

| Million-page probes | Queries | Nonempty | Matching hits | Matching lists | After restart | Partial |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Ordinary | 64 | 64 | 640 | 64 | 64 | 0 |
| Strict evidence | 64 | 64 | 640 | 64 | 64 | 0 |
| Single terms | 32 | 31 | 271 | 32 | 32 | 0 |
| Two-word phrases | 16 | 16 | 131 | 16 | 16 | 0 |
| Four words | 16 | 16 | 71 | 16 | 16 | 0 |
| Eight words | 16 | 15 | 41 | 16 | 16 | 0 |
| Twelve words | 16 | 15 | 30 | 16 | 16 | 0 |

Every run checks ordered IDs, URLs and body digests against the pinned CC-MAIN-2026-47 corpus. The same 50 windows of 20,000 pages exclude the original fixture and an earlier 100,000-page holdout. All 1,034,466,717 indexed token occurrences were accounted for. The collection SHA-256 is `fe9ce4d7867f661ad61775c8545c07d47dcee02fa2a121368c94498b20b4760c`. The [0.22a Exact](reference23/probes-0.22a.json) and [0.23a RAM](reference23/probes-0.23a-ram.json) query and ordered-list hashes provide independent controls alongside the full positional reader and paired 0.25a.

## Startup, RAM and ingestion

| Million pages | 0.25a | 0.26a | 0.26a reopened | Larger new value vs 0.25a |
| :--- | ---: | ---: | ---: | ---: |
| Seconds until ready | 111.02 | 56.03 | 57.28 | -48.41% |
| Peak reader RSS, MiB | 5,153.1 | 4,725.3 | 4,765.0 | -7.53% |
| Peak during activation, MiB | 5,148.9 | 4,725.3 | 4,765.0 | -7.46% |
| RSS at ready, MiB | 5,133.1 | 4,563.9 | 4,547.3 | -11.09% |
| RSS after searches, MiB | 5,153.1 | 4,599.8 | 4,583.9 | -10.74% |
| Estimated pinned data, MiB | 4,740.8 | 4,420.4 | 4,420.4 | -6.76% |
| Import seconds | 842.44 | 815.89 | — | -3.15% |
| Peak importer RSS, MiB | 669.4 | 643.7 | — | -3.84% |

The writer imports and publishes each selected WET batch in a separate process. The two writers ran one at a time. Each went first in 25 of the 50 batches. The 0.26a writer was faster in 46/50 batches. Throughput went from 1,187.0 to 1,225.7 pages/s. Download and source selection time are excluded. The [earlier 0.25a run](snapshot25.md) ran writers concurrently on another host.

For the restart, the driver deletes WET inputs and launches a separate process with closed standard input. OS page caches may still be warm. On Linux with glibc the reader releases unused heap pages once at the end of initial reconstruction. The Linux high-water mark includes reconstruction, the first pass and timed queries. The 4,096 MiB RAM profile gives Atlas a 1,638.4 MiB management target. Both million-page readers exceed it. Budget for the observed process RSS plus operating-system, writer and update headroom. See the [rolling store recovery guide](recovery21.md) for admission limits and disk reservations.

| Pages | Start 25, s | Start 26, s | Reopen 26, s | Peak 25, MiB | Peak 26, MiB | Reopen 26, MiB | Import 25, s | Import 26, s | QPS checks |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 20,955 | 6.06 | 3.00 | 3.16 | 233.1 | 210.7 | 210.8 | 49.43 | 46.84 | 14/14 |
| 100,000 | 11.00 | 5.55 | 5.55 | 702.0 | 600.2 | 670.6 | 78.67 | 74.08 | 14/14 |
| 1,000,000 | 111.02 | 56.03 | 57.28 | 5,153.1 | 4,725.3 | 4,765.0 | 842.44 | 815.89 | 14/14 |

## Search throughput

One client issues loopback HTTP requests with a fresh connection and decodes each JSON response. The result cache is disabled. Decoded term columns and excerpt offsets can be reused. Each entry is the median of five rounds of at least 512 requests, alternating group and query order. Every timed response must match the expected URLs in order, with complete coverage and no fallback. The tests measure sustained warm throughput for this query mix. They do not estimate concurrent saturation.

| Group | 0.25a QPS | 0.26a QPS | Reopened QPS | 0.25a p95, ms | 0.26a p95, ms | Reopened p95, ms |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| Ordinary | 2,659 | 3,541 | 3,581 | 0.460 | 0.323 | 0.326 |
| Strict evidence | 1,791 | 2,783 | 2,791 | 0.643 | 0.407 | 0.414 |
| Single terms | 3,567 | 4,169 | 4,203 | 0.384 | 0.302 | 0.298 |
| Two-word phrases | 3,988 | 4,244 | 4,278 | 0.298 | 0.280 | 0.280 |
| Four words | 4,701 | 5,056 | 5,025 | 0.294 | 0.257 | 0.262 |
| Eight words | 4,930 | 5,303 | 5,320 | 0.306 | 0.258 | 0.255 |
| Twelve words | 5,148 | 5,441 | 5,427 | 0.297 | 0.248 | 0.250 |

The short ordinary test repeats the same 64 queries twice. It measured 2,085, 2,916 and 2,972 QPS, respectively. The smallest warm throughput gain across both launches was 5.43%. Each engine ran separately. Scheduling and changes in host load can affect small differences.

### First pass

These averages include the initial audit and response handling. Later groups can reuse earlier decoded data. A first request for a word or excerpt has different costs from a repeated query.

| Mean ms per request | 0.25a | 0.26a | 0.26a reopened |
| :--- | ---: | ---: | ---: |
| Ordinary | 1.710 | 2.932 | 3.232 |
| Strict evidence | 0.785 | 1.007 | 0.572 |
| Single terms | 0.944 | 1.348 | 1.368 |
| Two-word phrases | 7.035 | 6.335 | 6.501 |
| Four words | 36.306 | 33.124 | 33.833 |
| Eight words | 29.185 | 25.944 | 26.913 |
| Twelve words | 32.942 | 28.598 | 28.592 |

Across the full 224-query first pass, total audit time fell from 1.877 s to 1.799 s on first launch and 1.821 s after restart. **Ordinary and single-term first passes got slower on both launches.** Strict evidence also slowed on the first launch. The warm gains should not be applied to workloads consisting mainly of previously unseen terms.

## Total storage

| Pages | 0.25a published B/page | 0.26a published | 0.26a serving | 0.26a full-size peak | 0.26a worst prefix peak |
| :--- | ---: | ---: | ---: | ---: | ---: |
| 20,955 | 1,948.944 | 1,946.570 | 1,948.134 | 2,277.585 | 2,006.725 |
| 100,000 | 1,956.918 | 1,954.517 | 1,954.845 | 2,032.130 | 2,040.017 |
| 1,000,000 | 1,963.059 | 1,960.708 | 1,960.740 | 2,017.336 | 2,040.017 |

| At one million pages | 0.25a bytes | 0.26a bytes |
| :--- | ---: | ---: |
| Published logical | 1,963,058,821 | 1,960,707,503 |
| Published allocated | 1,963,589,632 | 1,961,218,048 |
| Serving logical | 1,963,091,589 | 1,960,740,271 |
| Serving allocated | 1,963,622,400 | 1,961,250,816 |
| Maximum publication | 2,019,695,725 | 2,017,336,167 |
| Live edit, removal and compaction | 1,970,927,591 | 1,968,569,896 |

The closed directory includes all metadata, URL ledgers, manifests and snapshot data. Serving adds open database files. Publication uses the larger of writer accounting and directory samples. The update comparison uses the archived 0.25a live trial. The peak includes temporary files. The update trial uses the remaining live page count after deletion. The archived 0.25a publication peak was 2,019,691,605 bytes. The table shows the paired run’s slightly higher observation. Brief spikes can fall between samples. Optional recovery and swap reserves are zero in these measurements. Count configured reserves separately. The accepted baseline here is the merged 0.25a, whose storage already exceeded 1,000 B/page.

## Updates and recovery

The million-page test completed 1,550 searches during an edit, a withdrawal and compaction. The longest took 38.66 ms. The edit became visible in 0.030 s, the removal in 0.180 s and the compacted publication in 40.52 s. All six phrase checks passed with zero partial results. Integrity verification covered 999,999 remaining pages.

* [Compatibility](compat26.json) exercised 190 queries in four phases on 8,209 synthetic pages. The readers agreed on every hit, score, snippet, proof and pagination counter. Each version reopened the other's files. Compressed body frames and decoded metadata were byte-identical. The separate v5/v6 comparison repeated 284 probes against 0.22a before and after updates.
* [HTTP compatibility](../benchmarks/http26.py) covered ten simultaneous persistent clients, 360 mixed GET and POST requests per build, the 64 KiB request boundary, access checks, rate limits and calls to local embedding and reranking stubs. All compared hits matched.
* [Rolling updates](soak26.json) completed 120 rounds of 64 replacements across 16,384 pages with 4,277 searches, zero fallbacks and 4.28 ms p95 search latency. Publication visibility p95 was 414.6 ms.
* [Recovery](recovery26.json) includes 10,000 seeded fault cycles, quota refusal, interrupted writes, reader admission, WAL pressure, recovery after process termination and rejection of corrupted data. The deep phrase test passes 4,097 false candidates. These tests cannot rule out all media faults or out-of-memory failures.

## Reproduction

Use the [paired workflow](../.github/workflows/exact26.yml) at the measured revision with the million-page option enabled. The [driver](../benchmarks/replay26.py) pins reader wall time for reproducible freshness scoring. It leaves monotonic timing intact. The original sample uses one pinned CPU and the global workloads use the runner's available CPUs.

Run the [offline verifier](../benchmarks/verify26.py) with Python 3.11 or newer. The first command checks corpus identity, exactness and recovery. Strict mode also checks publication and serving sizes, all prefix peaks, startup, peak reader memory, ingestion and seven warm QPS tests across both launches. The short test, latency percentiles and peak importer memory are diagnostics. Optionally supply `--candidate` and `--prior` with the original binaries to verify their hashes.

```sh
python3 -I benchmarks/verify26.py --input-dir docs
python3 -I benchmarks/verify26.py --input-dir docs --strict
```

For Linux regression tests, use a C compiler and the Zstandard CLI. Supply the two older binaries in `old22` and `old25`.

```sh
cargo build --locked --release --bin sift
python3 -I benchmarks/compat26.py old25/sift target/release/sift
python3 -I benchmarks/http26.py old25/sift target/release/sift
python3 -I benchmarks/compat25.py old22/sift target/release/sift
python3 -I tests/exact22.py target/release/sift --faults
python3 -I tests/recovery22.py target/release/sift
python3 -I tests/fault22.py target/release/sift --cycles 10000 --workers 4
python3 -I benchmarks/soak18.py target/release/sift --rolling --exact-phrases --rounds 120 --output soak26.json
```
