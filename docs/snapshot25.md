# SIFT 0.25a compressed exact search

**224/224 ordered result lists matched both exact references.** The reader reproduced every list after process replacement with no source input. It used **1,963.06 B/page** published, **2,019.69 B/page** at the full-size peak and **5.05 GiB** peak reader RSS. The compressed store saves **42.1%** against 0.22a Exact. It still exceeds the 0.21a budget of 748.84 B/page and the 1,000 B/page ceiling. These measurements do not qualify for a merge to main.

[Measured code](https://github.com/Hammurabi/sift/commit/a62e2ad5ebefb4319e91e7797f0d420bde1291b1) · [Common Crawl run](https://github.com/Hammurabi/sift/actions/runs/49790945095) · [Linux and Windows tests](https://github.com/Hammurabi/sift/actions/runs/49790945026) · [Verifier output](checks25.json)

![Published storage and exact list counts](snapshot25.svg)

## Search quality

Each query compares up to ten ordered URLs against the full positional reader. A shared hit is a URL in both result sets. An exact list has identical length and identical URL order, including empty lists. These tests measure agreement with the reference engine. They do not assess relevance through human judgments. The reference queries and expected rankings predate this format.

| Collection | Ordinary lists | Strict lists | Term hits | Pair hits | Long lists | All lists on restart | Partial |
|---|---:|---:|---:|---:|---:|---:|---:|
| [Original 20,955](frozen25.json) | 106/106 | 106/106 | 224/224 | 28/28 | 48/48 | 308/308 | 0 |
| [Global 100,000](global25.json) | 64/64 | 64/64 | 248/248 | 96/96 | 48/48 | 224/224 | 0 |
| [Global 1,000,000](million25.json) | 64/64 | 64/64 | 271/271 | 131/131 | 48/48 | 224/224 | 0 |

The 100k run is a prefix of the million. The original pages are separate. Long phrases use 16 queries apiece at 4, 8 and 12 words. The two 106-query sets on the original sample are ordinary search and strict search. The original 224 term hits and 28 pair hits use different denominators from the 224 total queries on the million-page collection.

| Million-page group | 0.24a shared hits | 0.25a shared hits | Exact lists before restart | Exact lists after restart |
|---|---:|---:|---:|---:|
| Ordinary | 602/640 | 640/640 | 64/64 | 64/64 |
| Strict evidence | 606/640 | 640/640 | 64/64 | 64/64 |
| Single terms | 237/271 | 271/271 | 32/32 | 32/32 |
| Two-word phrases | 86/131 | 131/131 | 16/16 | 16/16 |
| Four words | 34/71 | 71/71 | 16/16 | 16/16 |
| Eight words | 19/41 | 41/41 | 16/16 | 16/16 |
| Twelve words | 11/30 | 30/30 | 16/16 | 16/16 |

The earlier [0.24a comparison](https://github.com/Hammurabi/sift/blob/sift-0.24a/docs/million24.json) produced 177/224 matching lists, with 166 partial responses. Here the [0.22a query and ranking hashes](reference23/probes-0.22a.json) and [archived 0.23a RAM hashes](reference23/probes-0.23a-ram.json) agree for all 21 groups in the three tested collections. The test directly ran 0.22a on the same host as 0.25a. The [0.23a RAM measurements](https://github.com/Hammurabi/sift/blob/sift-0.23a/docs/million23ram.json) come from the earlier run.

## Disk use

| Dataset | Published 0.22a | Published 0.25a | Reduction | Serving 0.25a | Full-size peak | Worst prefix peak |
|---|---:|---:|---:|---:|---:|---:|
| 20,955 | 3,383.30 | 1,948.94 | 42.4% | 1,950.51 | 2,280.41 | 2,009.10 |
| 100,000 | 3,384.14 | 1,956.92 | 42.2% | 1,957.25 | 2,034.62 | 2,042.39 |
| 1,000,000 | 3,391.55 | 1,963.06 | 42.1% | 1,963.09 | 2,019.69 | 2,042.39 |

All disk figures in the table are bytes per page. Published usage counts every file in the closed service directory, including the URL ledger, metadata, manifests and search data. Serving adds shared memory files and WAL as present. Allocated usage counts filesystem blocks separately. The peak combines reported writer peaks, sampled directory sizes, live update overlap and the serving measurements. The worst prefix divides each publication peak by its document count at that time. Sampling cannot rule out shorter peaks between observations. No WET file, reference engine directory or benchmark input is required for service after ingestion.

| At one million pages | Bytes |
|---|---:|
| Published logical | 1,963,058,821 |
| Published allocated | 1,963,589,632 |
| Serving logical | 1,963,091,589 |
| Serving allocated | 1,963,622,400 |
| Maximum publication | 2,019,691,605 |
| Live edit, removal and compaction | 1,970,927,591 |

At this corpus density, one billion published pages would need approximately **1.96 TB** in decimal units before headroom. At 1.5 billion pages, published data alone would consume **2.94 TB**. The resident postings also make a direct single-process extrapolation impractical. A 1.5-billion-page, 2 TB deployment is outside this result.

## Search speed and restart

One HTTP client used loopback, lexical mode and a disabled result cache. The original ordinary workload had 64 warm-ups followed by 128 requests. It measured **126 requests/s** for 0.22a, **1,974** for 0.25a and **2,651** after restart. The archived 0.23a RAM reader measured 1,979 on a separate runner. Treat that historical speed as context only.

The table gives median throughput and p95 latency in milliseconds from three further warm passes, reversing order on the middle pass. Decoded posting columns and display offsets can be reused. Every timed response had to return the expected URL order with full coverage.

| Group | 0.22a req/s | p95 | 0.25a req/s | p95 | Reopened req/s | p95 |
|---|---:|---:|---:|---:|---:|---:|
| Ordinary | 133 | 10.950 | 2,486 | 0.483 | 2,792 | 0.413 |
| Strict evidence | 130 | 10.870 | 1,542 | 0.769 | 1,736 | 0.659 |
| Single terms | 163 | 7.650 | 2,971 | 0.477 | 3,013 | 0.475 |
| Two-word phrases | 36 | 108.951 | 3,588 | 0.375 | 3,516 | 0.336 |
| Four words | 8 | 490.905 | 4,320 | 0.336 | 4,152 | 0.335 |
| Eight words | 10 | 567.097 | 4,566 | 0.386 | 4,454 | 0.363 |
| Twelve words | 8 | 1071.787 | 4,822 | 0.394 | 4,609 | 0.350 |

| Resource | 0.22a Exact | 0.25a | 0.25a restart |
|---|---:|---:|---:|
| Import time over 50 windows, seconds | 1,130.1 | 1,247.8 | No import |
| Time to ready, seconds | 2.39 | 123.10 | 130.41 |
| Peak reader RSS, MiB | 172.9 | 5,170.1 | 5,160.5 |

Each global import batch ran with the two controls in parallel. The reader tests ran sequentially. Maximum candidate import RSS was 669.2 MiB. The reader reported 4,740.8 MiB of pinned data against its 1,638.4 MiB managed Atlas target. Restart means a new process with standard input closed, the same publication, zero replayed source bytes and a possibly warm OS page cache.

The verifier checks every warm throughput and latency metric as well as ingestion and startup. On the million-page run, all query speed checks passed. Imports took 10.4% longer and a fresh process took about 130 seconds to reopen. See [all measured checks](checks25.json) for the other populations and exact counters.

### First pass and independent repeat

The following group averages include the initial HTTP audit, JSON handling and comparison overhead. Each group runs in sequence, so later groups can reuse work from earlier requests. Process startup is excluded.

| First pass, ms per request | 0.22a | 0.25a | Reopened 0.25a |
|---|---:|---:|---:|
| Ordinary | 7.931 | 1.635 | 2.053 |
| Strict evidence | 7.837 | 0.725 | 0.796 |
| Single terms | 6.347 | 0.930 | 1.137 |
| Two-word phrases | 28.230 | 6.119 | 6.339 |
| Four words | 125.498 | 36.818 | 38.732 |
| Eight words | 105.303 | 29.428 | 29.419 |
| Twelve words | 126.891 | 33.364 | 33.514 |

An earlier [serial writer run](https://github.com/Hammurabi/sift/actions/runs/49787698018) used a [separate build](https://github.com/Hammurabi/sift/commit/68ab8cb66dc3bea0c871de2d26c53cb026474f1e). Its [million-page report](serial25.json) also passed all 224 ranked lists through restart, with zero partial responses. The serial and revised runs consumed all 50 identical selected windows. The serial writer produced 1,963.06 B/page and took 2,021.3 s to import, versus 1,963.06 B/page and 1,247.8 s here. The two hosts may differ. Each run has its own paired 0.22a control. The second build adds parallel range encoding, a check for temporary reconstruction memory and corrected vocabulary and ordinal accounting during compaction.

## Live updates and recovery

The million-page test completed **1,470** searches during an edit, deletion and compaction. The longest observed request took 42.65 ms. The edit became visible in 0.059 s, the withdrawal in 0.178 s and the compacted generation in 39.163 s. All six two-word and four-word checks returned the expected URLs without partial answers. Integrity checks covered the remaining 999,999 documents.

The following offline tests used the same release binary. They simulate failures with real processes and files. They cannot guarantee behavior under physical power loss or every out-of-memory condition.

* [Compatibility](compat25.json) compared 284 synthetic queries before and after an edit, deletion and compaction. It required equality of complete hit objects, including scores, excerpts and evidence, for v5, v6 and a new v6 process against the original 0.22a reader. A repetitive 815-byte frame described 96,048 tokens. A 1 MiB reader allowance refused activation and a 32 MiB allowance succeeded.
* [Continuous updates](soak25.json) exercised 120 rounds of 64 replacements across 16,384 pages, with two readers, 4,261 HTTP searches and 0 fallbacks. Search p95 was 5.92 ms. Publication visibility p95 was 430.08 ms.
* [Recovery](recovery25.json) includes 10,000 seeded failure trials, plus explicit interrupted writes, allocation, synchronization, quota, WAL and recovery checks. The phrase test passes 4,097 false candidates before a real match, covers repeated words, body tails, Arabic and accented words, and rejects corrupt data.

## Compression alternatives

The [codec pilot](codec25.json) used all six body frames of the original 20,955-page snapshot from the [first build](https://github.com/Hammurabi/sift/commit/68ab8cb66dc3bea0c871de2d26c53cb026474f1e). Only body frames were recompressed. Each decoder had to recreate the original frame bytes. The table keeps every other directory byte fixed and substitutes the new body payload size. These are estimates on the small set. They exclude any extra runtime integration or new framing. [Pilot run](https://github.com/Hammurabi/sift/actions/runs/49789215938)

| Codec | Estimated B/page | Encode seconds | Decode seconds |
|---|---:|---:|---:|
| Zstandard 16 | 1,949.52 | 29.31 | 0.32 |
| Zstandard 19 | 1,897.39 | 56.65 | 0.36 |
| Word dictionary + Zstandard 19 | 1,880.42 | 49.25 | 10.82 |
| bzip2 | 2,087.80 | 11.45 | 5.26 |
| LZMA 6 | 1,835.46 | 57.65 | 1.86 |
| Word dictionary + LZMA 6 | 1,811.74 | 52.63 | 12.36 |
| Brotli 11 | 1,832.59 | 290.98 | 0.79 |
| PPMd, order 8 | 1,830.43 | 19.13 | 20.54 |

The real store used 1,948.94 B/page. The CLI and embedded Zstandard encoders produce slightly different frames. The experimental dictionary uses byte values that cannot begin a UTF-8 scalar at a valid boundary. Its dictionary is included in the byte counts. Pilot timings include the wrapper overhead and Python dictionary transforms. The smallest estimate saved about 7% more space but took significantly longer to decode. Every estimate exceeded 1,000 B/page. The measured implementation uses Zstandard 16 for large body frames and level 5 for small update ranges. This experiment gives no universal lower bound on future compression.

## How exact compression works

The 0.21a and 0.24a writers kept selected terms and passages. Dropping a word can prevent a page from entering the candidate set for an ordinary search. Missing occurrences can change frequency, document frequency and BM25 order. Missing order makes it impossible to verify arbitrary phrases across gaps. Reranking cannot reliably restore that information.

0.25a starts from the [0.22a exact branch](https://github.com/Hammurabi/sift/commit/56b033a5c12f3efd7ac62277bc1539e1074bc546). Each accepted body has a normalized token sequence. The position of a word is its ordinal in that sequence. Title and URL positions start separately. The snapshot stores a literal excerpt under the existing evidence policy. The writer compares the normalized excerpt against the original stream, then stores only the missing suffix when they match. If clipping changes even one word, the writer keeps the entire normalized sequence alongside the excerpt. It also retains document lengths, stable IDs, URL and body identity, timestamps and the original numeric scores. This eliminates a separate positional posting file.

Within each range, grouping pages by language and host improves compression. An ordinal restores the original ID order. The writer transposes numeric fields and avoids duplicating titles already present at the beginning of a literal. Before publication it decodes the compressed range and compares all stored fields and every suffix byte with the input. Manifest and internal checksums protect the range. Parallel writers publish in deterministic input order.

On startup the reader builds complete, compressed positional postings in RAM. It verifies the reconstructed token count for every document. Hash lookups compare full spellings. Phrase matching intersects occurrence offsets within the same field and preserves overlapping repeats. BM25 uses the visible document set, including withdrawals. During refresh, unchanged ranges remain pinned, live edits mask their old IDs, and replacement ranges enter service together after validation. Compaction copies normalized streams and evidence, skipping retired IDs. A restart needs only a consistent SIFT directory.

**Scope of exactness.** This matches 0.22a's indexed lexical contract. Punctuation and case can normalize away. Strict evidence still requires a literal match in the retained body excerpt. The complete normalized index can find an unquoted word or quoted phrase past that excerpt but cannot reconstruct the surrounding original prose for a citation. Prefix wildcards, filters, recent ordering, vectors and exploration remain outside this snapshot path. Check the API flags before treating a response as complete.

## Create an exact store

Build this branch in release mode. Use a fresh directory and substitute a local WET path for the example file.

```sh
cargo build --release --locked --bin sift
sift=./target/release/sift
dir=./sift-exact25
"$sift" --dir "$dir" --balanced --snapshot-swap --exact-phrases --ram-mib 4096 \
  --staged import sample.wet.gz --format wet --tier auto --publish-pages 20000
"$sift" --dir "$dir" check
"$sift" --dir "$dir" --balanced --snapshot-swap --ram-mib 4096 serve --query-cache-mib 0
```

For subsequent WET windows, reuse the import command on the same directory. The following command runs the server and continuous collector together with hourly refresh. This starts network collection.

```sh
"$sift" --dir "$dir" --balanced --snapshot-swap --exact-phrases --ram-mib 4096 --snapshot-interval 1h
```

A fresh store created with all three flags writes v6. Existing v5 exact stores continue to use v5 on update. Existing v4 stores remain selective and reject the exact flag. A v4 snapshot cannot supply words discarded during ingestion. Building a new complete collection from that version requires input once. Older 0.22a readers reject v6. Back up the complete directory before changing binaries. For v6, check that `/api/stats` reports `atlas_reader.snapshot_version=6`, `compressed_positions=true` and `resident_positions=true`. For supported lexical searches, expect `phrase_exact=true` and `partial=false`.

`--ram-mib` manages caches and staging. The full positional reader can exceed it. Set `--reader-limit` to enable admission checks. A reader first reserves space for the file, then estimates the expanded working set from the validated header before decompression, and finally charges the measured segment layout. This covers old ranges still pinned during refresh. This estimate cannot enforce a process RSS ceiling. Configuring the limit serializes cold activation. Without it the loader may build two ranges at a time. `--snapshot-workers` bounds compression concurrency. The writer also limits concurrency using CPU availability and the managed memory target.

Use [the rolling store recovery guide](recovery21.md) for disk headroom, reservations, WAL pressure and interrupted writes. Optional recovery and swap files are charged on disk. The measured directories use default zero-sized optional reserves. Count any locally provisioned reserves in addition to the measured sizes.

## Reproducibility

The global collection uses CC-MAIN-2026-47, excluding the original 20,955 documents and the earlier 100,000-page holdout. All 50 ordered windows of 20,000 were checked against the archived manifest, WET content hashes, ordered IDs, URLs, body digests and probe hashes. The million-page identity is `fe9ce4d7867f661ad61775c8545c07d47dcee02fa2a121368c94498b20b4760c`. The 100k update trial modifies a separate disposable copy. The original test uses one pinned CPU. The global tests use the runner's available CPUs.

The driver fixes the wall clock for all HTTP readers to 2026-12-16 00:00 UTC to make freshness scoring reproducible. Monotonic timing runs normally. No test queries, answer hashes or control data enter the search index. The [workflow](../.github/workflows/exact25.yml) builds the full positional reader, 0.22a Exact and the candidate. The [replay script](../benchmarks/replay25.py) deletes the private WET material after import.

Verify the archived aggregate reports offline with Python 3.11 or newer. The first command validates reference identities, quality, source-free restart and updates. The strict command additionally fails for storage or performance misses. Supply `--candidate path/to/measured/sift` to verify the exact Linux artifact. Rebuilding with a different toolchain can change the binary hash.

```sh
python3 -I benchmarks/verify25.py --input-dir docs
python3 -I benchmarks/verify25.py --input-dir docs --strict
```

Run the Linux regression tests with a 0.22a release binary at `old/sift` and the new binary at `target/release/sift`. The injection tests require a C compiler.

```sh
python3 -I benchmarks/compat25.py old/sift target/release/sift
python3 -I tests/exact22.py target/release/sift --faults
python3 -I tests/recovery22.py target/release/sift
python3 -I tests/fault22.py target/release/sift --cycles 10000 --workers 4
python3 -I benchmarks/soak18.py target/release/sift --rolling --exact-phrases --rounds 120 --output soak25.json
```
