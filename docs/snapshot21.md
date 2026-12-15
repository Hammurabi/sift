# SIFT 0.21a results and release decision

**Keep this experiment on its branch.** Published storage on the original pages fell 21.22 B/page (2.81%). All four original positional rankings held. On the prior holdout 20 of 20 groups of ordered results were identical to 0.20a. The projected index still loses evidence on fresh pages. Storage exceeds 650 B/page published and 750 B/page peak. Initial publication and range replacement also took longer.

[Measured engine 2119122f](https://github.com/Hammurabi/sift/commit/2119122f0c0399efebf35fb458217b10161403ca) · [Frozen and matched 100k replay](https://github.com/Hammurabi/sift/actions/runs/49666348226) · [Fresh global replay](https://github.com/Hammurabi/sift/actions/runs/49666348089) · [Engine CI](https://github.com/Hammurabi/sift/actions/runs/49666348130) · [Additional recovery CI](https://github.com/Hammurabi/sift/actions/runs/49667010937) · [Recomputed decision](gates-0.21a.json)

![Published and peak bytes per page with positional ranking agreement](snapshot21.svg)

| Collection | Published B/page | Peak B/page | Ordinary | Strict | Terms | Phrases |
|---|---:|---:|---:|---:|---:|---:|
| Original 20,955 | 734.67 | 872.46 | 106/106 | 106/106 | 32/32 | 16/16 |
| 5 × 20,000 | 741.82 | 880.63 | 307/320 | 307/320 | 160/160 | 66/80 |
| Global 100k | 745.25 | 806.15 | 55/64 | 56/64 | 27/32 | 10/16 |
| Global 1M | 748.84 | 805.48 | 58/64 | 58/64 | 24/32 | 2/16 |

The last four columns count **identical ordered URL lists** against the full positional top ten. Shared hits in the following tables ignore order. A match can include an empty list. Agreement is a reproducibility check against a reference engine. Evaluating relevance for users would require independent human judgments.

## Quality and generalization

| Workload | Exact lists | Shared hits | Hit overlap | Lists with hits | Partial flags |
|---|---:|---:|---:|---:|---:|
| Original · Ordinary | 106/106 | 1,045/1,045 | 100.00% | 106 | 3 |
| Original · Strict | 106/106 | 967/967 | 100.00% | 101 | 3 |
| Original · Terms | 32/32 | 224/224 | 100.00% | 32 | 14 |
| Original · Phrases | 16/16 | 28/28 | 100.00% | 16 | 15 |
| Five stores · Ordinary | 307/320 | 3,138/3,200 | 98.06% | 320 | 14 |
| Five stores · Strict | 307/320 | 3,131/3,186 | 98.27% | 319 | 14 |
| Five stores · Terms | 160/160 | 1,189/1,189 | 100.00% | 156 | 68 |
| Five stores · Phrases | 66/80 | 230/257 | 89.49% | 72 | 70 |
| Global 100k · Ordinary | 55/64 | 608/640 | 95.00% | 64 | 9 |
| Global 100k · Strict | 56/64 | 612/640 | 95.62% | 64 | 9 |
| Global 100k · Terms | 27/32 | 234/248 | 94.35% | 31 | 14 |
| Global 100k · Phrases | 10/16 | 67/96 | 69.79% | 14 | 15 |
| Global 1M · Ordinary | 58/64 | 602/640 | 94.06% | 64 | 37 |
| Global 1M · Strict | 58/64 | 606/640 | 94.69% | 64 | 37 |
| Global 1M · Terms | 24/32 | 237/271 | 87.45% | 31 | 28 |
| Global 1M · Phrases | 2/16 | 70/131 | 53.44% | 15 | 16 |

Strict search requires body evidence and checks its digest. A partial response means the retained data cannot certify complete coverage. Five original strict queries had no matches in either engine. The original positional comparison gave **224/224 term hits** and **28/28 phrase hits**. The earlier 0.18a Balanced reader disagrees with that positional reference on one phrase and shares **24/28** phrase hits with the candidate. The two comparisons use different references.

The frozen archive is `CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz`. The catalog expands to 20,955 pages with ordered ID, URL and body digest SHA-256 `8c2d6846222b698b65d1dd68909ecd160ba5a339f11ae7db0e37c8b3a8c0e8db`. The [positional engine](https://github.com/Hammurabi/sift/commit/e8a673cd6a8189e37590d804ad401e5e83bb2b98) reproduces the Atlas Passages ordinary and strict hashes. The frozen and previous holdout inputs, sampled probes and positional output hashes are checked against 0.20a.

| Matched holdout | 0.20a exact lists | 0.21a exact lists | 0.21a shared hits |
|---|---:|---:|---:|
| Ordinary | 307/320 | 307/320 | 3,138/3,200 |
| Strict | 307/320 | 307/320 | 3,131/3,186 |
| Terms | 160/160 | 160/160 | 1,189/1,189 |
| Phrases | 66/80 | 66/80 | 230/257 |

The 100,000-page matched holdout uses the same five 20,000-page collections as 0.20a. Each has a separate ranking. All 880 query-mode tests are included. Of 80 phrase probes with positional hits, 8 produced empty lists. These pages have been reused during engineering. They are distinct from the original sample.

For the scale trial, the selector regenerated both prior populations, excluded all 120,955 URLs and normalized body digests, and sampled additional WET objects from CC-MAIN-2026-47. Both engines received the same selected WET records. The test rebuilt the ordered identity at each checkpoint. The 100k global store is the **first 100k of the million**, with a separate probe draw. The experiment covers 1,120,955 distinct pages overall. Differences between scales also reflect different query samples. The 64 ordinary queries use terms from hashed source prefixes, strict search reuses them, and 32 further terms and 16 phrases come from positional snippets. A small query sample cannot establish quality across a million pages.

## Total storage

| State | 0.20a B/page | 0.21a B/page | Change |
|---|---:|---:|---:|
| Published | 755.88 | 734.67 | -21.22 |
| First publication peak | 814.87 | 793.65 | -21.22 |
| Recrawl and withdrawal peak | 765.21 | 743.99 | -21.22 |
| Live range replacement peak | 897.43 | 872.46 | -24.96 |
| Five stores, published mean | 763.01 | 741.82 | -21.19 |
| Five stores, largest peak | 906.24 | 880.63 | -25.61 |

| Original published component | 0.20a bytes | 0.21a bytes | 0.21a B/page |
|---|---:|---:|---:|
| Documents and evidence | 9,276,804 | 8,936,674 | 426.47 |
| Scores and vocabulary | 5,345,718 | 5,241,280 | 250.12 |
| Headers and checksums | 455 | 455 | 0.02 |
| SQLite, sidecars and other files | 1,216,512 | 1,216,512 | 58.05 |
| Whole directory | 15,839,489 | 15,394,921 | 734.67 |

The complete original directory needs another 1,774,171 bytes (84.67 B/page) of savings for the published target. Snapshot files alone cost 676.61 B/page. The replacement high point exceeded the tighter peak budget by 2,566,127 bytes.

Published storage counts logical lengths of all collection files, including unfilled SQLite pages, sidecars, update state and dictionaries. Peak storage accounts for overlapping generations. Excluded items are the executable, source archives, separate reference indexes and test copies, process memory, backups and filesystem allocation overhead. The optional recovery and workspace files were disabled during Common Crawl runs. When configured they count against the budget. The default logical ceiling was 1 TB, so these runs measure footprint without forcing a tiny volume. The original archive uses 5 ms polling plus writer and overlap bounds. Global imports use 25 ms polling and writer high-water marks. Global edits use 10 ms polling plus the writer's observation. Brief spikes between samples remain possible.

The global headline peak divides the largest observed build byte count by the checkpoint population and compares it with the live edit peak divided by the remaining population. A separate calculation below divides each batch peak by the live page count **at that batch's completion**. The latter exposes early overhead obscured by the final denominator. After import the reader can open or close SQLite sidecars.

| Scale | Allocated at checkpoint, B/page | Max after a batch, B/page | Max batch peak, B/page |
|---|---:|---:|---:|
| Global 100k | 745.72 | 752.00 | 811.32 |
| Global 1M | 749.39 | 752.00 | 815.21 |

On the separate generated [20 MB budget fixture](elastic-0.21a.json) an active snapshot of 12,187,503 bytes exceeded half of the configured 20,000,000 bytes. The highest observed footprint was 15,791,908 bytes. A dynamic reservation therefore let the same store exceed a fixed 50% share and still replace a range.

## Frozen runtime

| Metric | 0.20a | 0.21a | 0.21a target |
|---|---:|---:|---:|
| Warm searches/s | 18,567 | 18,678 | ≥30,000 |
| p50 µs | 41.95 | 40.91 | ≤25 |
| p95 µs | 114.29 | 114.16 | ≤70 |
| p99 µs | 301.06 | 304.06 | ≤150 |
| Median peak reader RSS, MiB | 148.63 | 149.55 | ≤100 |
| Peak import RSS, MiB | 353.26 | 353.38 | ≤100 |
| Initial publication, s | 20.12 | 26.43 | ≤12 |
| Single edit refresh, ms | 11.96 | 10.11 | ≤5 |
| Range replacement, s | 1.27 | 3.28 | — |
| Replacement visible, s | 1.73 | 3.74 | — |

The warm test runs one client on one logical CPU with the result cache off. Each of four alternating rounds uses 106 warmup queries and 1,060 measured searches. The highest of the four reader RSS peaks was 149.62 MiB. Import RSS includes staging and construction. Initial publication starts after staging. Manual edit refresh includes command startup and excludes import, batching and waiting for visibility. Timing comparisons with 0.20a use separate CI runs on the same inputs. Single publication observations and small timing differences can vary with host load.

## Single-store HTTP and live updates

| Index | Published B/page | Reader peak MiB | Requests/s | p50 ms | p95 ms | p99 ms |
|---|---:|---:|---:|---:|---:|---:|
| 100k · positional | 4,026.45 | 603.1 | 547 | 1.156 | 3.723 | 4.635 |
| 100k · 0.21a | 745.25 | 522.5 | 3,005 | 0.323 | 0.440 | 0.495 |
| 1M · positional | 4,036.59 | 1,355.8 | 37 | 19.373 | 45.097 | 52.365 |
| 1M · 0.21a | 748.84 | 4,653.3 | 952 | 0.979 | 1.622 | 1.754 |

A single client opens a loopback connection for each request and decodes JSON. After 64 ordinary probes it measures two opposite-order passes for 128 requests. This includes HTTP overhead and uses a different query distribution from the in-process measurement. Reader memory is the Linux process high-water mark by the end of the ranking audit. It excludes the separate importer, reference engine, selector, compiler and subsequent update trial. The 4 GiB process plan is advisory.

| Global test | Searches during refresh | Edit visible ms | Removal visible ms | Compaction visible ms | Slowest search ms | Update peak B/page |
|---|---:|---:|---:|---:|---:|---:|
| 100k | 97 | 27.8 | 27.2 | 2,832.7 | 3.30 | 773.67 |
| 1M | 759 | 63.0 | 29.0 | 21,139.1 | 45.40 | 751.85 |

The update trial clones the candidate directory for each checkpoint. It recrawls the last URL, verifies its marker, removes it, checks immediate masking, forces a range replacement and reopens the store. A nonempty unrelated search runs during refresh. Visibility timing includes polling for reader catch-up, with up to 25 ms between search checks. The copy keeps the original store intact so the 100k run can continue. Its size is outside the trial directory.

## What limits this build

The million-page reader used 4.54 GiB at peak, compared with 1.32 GiB for the positional reader on this workload. At publication the positional directory was 5.39 times as large. The disk saving has a real RAM cost. A one-million-page test cannot establish that the design will serve a billion pages in 40 GiB. Keep cold ranges on disk and admit only scoring blocks needed by active queries in the next experiment.

At one million pages **16 of 16 phrase searches carried a partial flag**. The query engine can use stored adjacency rows or try proving a phrase from surviving terms and excerpts. It checks up to 4,096 additional documents per large query. A small input window bounds ingestion work but it also selects a local vocabulary. The recorded aggregates cannot distinguish a missing term, missing literal span, exhausted verification budget or changed ordering. The next comparison should record those counts separately and replay the same probes at both scales. Keep result lists and corpus identity fixed when comparing alternatives.

## Failure and compatibility tests

| Test on the measured Linux binary | Observed outcome |
|---|---|
| [Injected failures](faults-0.21a.json) | 10,000 seeded trials, including write and quota errors, partial writes, sync failures, preallocation failures and killed workers or writers. A separate kill after retirement checked the committed identity. |
| Automatic read-only startup | 36 successful searches over WAL-full, no-block and no-inode cases. A damaged snapshot was refused. |
| [Interrupted allocations](allocation-0.21a.json) | Killed the process at payload sync during reserve creation, workspace refill and a WET append. Restart reclaimed the interrupted stage. Replaying the same append twice inserted one page. |
| [Process separation](volume-0.21a.json) | Three 64 KiB workspace rotations, refusal of a one-byte reader allowance, continued search after collector termination and correct withdrawal masking. |
| [Pinned SQLite reader](wal-0.21a.json) | An unrestricted external import took WAL above 524,288 bytes. 24 searches passed during pause. Peak pinned WAL was 679,832 bytes. After the reader released it, WAL truncated in 0.433 s and publication resumed in 11.160 s. |
| [Live update endurance](snapshot-soak-0.21a.json) | 120 rounds of 64 replacements, 5,527 HTTP searches and 0 fallbacks. Verified the reopened identity. |
| [Previous reader](reader-compat-0.21a.json) | All 480 responses on an immutable 0.20a input and all 480 after withdrawals matched. |
| [Windowed import](../tests/windows21.py) | 33,001 generated pages across multiple publications, including malformed input, retries, conflicts, recrawls and a blocked URL. |

These fault trials exercise syscall failures and process termination on small private stores. They do not model a controller losing acknowledged writes or physical power interruption. The service templates were checked statically and the processes tested independently. The 40 GiB configuration has not been installed or load-tested on the target server.

## Implementation scope

| Area | Behavior in this branch |
|---|---|
| 1. Predict free space | Sample physical and logical room. Smooth the depletion rate and use different pause and resume conditions. |
| 2. Allocate before publication | Attempt Linux allocation up front. Check actual stage bytes, the pending WAL and overlap before committing. |
| 3. Preserve emergency space | Charge a marked physical recovery file and release it under measurable volume pressure. Keep a margin until restart. |
| 4. Separate services | Run a read-only HTTP process and a collector with independent compiler workers. |
| 5. Verify the store | Pin mount and token identity, refuse missing guarded databases and verify integrity before automatic read-only fallback. |
| 6. Bound memory | Admit decoded segments across overlapping views and supply Ubuntu service limits. The reader still grows with the collection. |
| 7. Control WAL growth | Check before automatic publication and at heartbeats. Attempt nonblocking checkpoint recovery. |
| 8. Test interrupted operations | Inject Linux I/O failures, crash selected steps, reopen and compare the old or new identity. |
| 9. Rotate one workspace | Turn a blank preallocated extent into the next stage and refill only if the post-commit budget allows. |
| 10. Choose a lossless encoding | Encode the two document layouts for a large range and retain the smaller entire frame. The extra encoding pass costs CPU. |
| 11. Compress metadata | Group timestamp and floating-point bytes by significance. Encode exact phrase vocabulary references by ordinal when possible. |
| 12. Recover sparse phrase evidence | Rank extra adjacent pairs by estimated benefit per encoded byte, reserving an estimated 5 B/page. Only join verified overlapping quotations when building new snapshots. |
| 13. Reuse local text | Predict repeated prefixes and suffixes within a site. Include a small dictionary of recurring quote literals in the same frame. |
| 14. Select a replacement range | Compare up to 64 eligible alternatives by predicted bytes reclaimed per scratch byte. Check actual encoded size before the switch. |
| 15. Order search across ranges | For eligible single-term resident queries, count live hits globally and visit blocks by descending score bound. Preserve ties. Boolean, phrase and other paths retain their existing handling. |
| 16. Stream WET additions | Publish bounded windows into one searchable store, keep a durable append marker, and verify identities in blocks of up to 65,536 ledger probes. |

[Recovery behavior and limits](recovery21.md) · [Ubuntu service pair](../deploy/ubuntu/split21.md)

## Reproduction

The engine revision is `2119122f0c0399efebf35fb458217b10161403ca`. The measured Linux binary SHA-256 is `097be6bbe5271bffc6d2221436b19c81b0d334c1bcc9d8339c8eecbe8b1b4f22`. The additional process termination fixture was committed separately without changing the engine. The [frozen and holdout workflow](../.github/workflows/evaluate21.yml) retains the older replay format for comparability. Its [combined checks](replay-gates-0.21a.json) use the previous thresholds and fail. The [global workflow](../.github/workflows/global21.yml) verifies completion and identity. The [0.21a verifier](../benchmarks/verify21.py) requires all these results from the same revision and binaries and recomputes the tighter limits and exact list requirements, including the two global checkpoints. No workflow updates main.

Run from the root of the branch to check the published evidence. A failed release decision produces a nonzero exit with `--enforce`.

```bash
python3 -I benchmarks/test_verify21.py
python3 -I benchmarks/verify21.py
python3 -I benchmarks/verify21.py --enforce
```

For offline Linux process tests, install the Rust toolchain, Python 3 and a C compiler. Reserve an isolated temporary directory on a volume with ample space.

```bash
cargo test --locked --release --all-targets
cargo build --locked --release --bin sift
binary=target/release/sift
python3 -I tests/fault21.py "$binary" --cycles 10000 --workers 4
python3 -I tests/allocation21.py "$binary"
python3 -I tests/volume21.py "$binary"
python3 -I tests/wal21.py "$binary"
python3 -I tests/windows21.py "$binary"
```

Use the two workflows at the measured revision for the network-dependent archive tests. Select the million-page option for the global replay. Use a fresh private workspace. Retain the aggregate JSON only. A rerun needs matching source downloads, an unchanged positional control and a consistent set of Linux binaries and local tests. Do not mix artifacts from different builds.

[Original](snapshot-0.21a.json) · [Five stores](unseen-0.21a.json) · [Global 100k](global-100k-0.21a.json) · [Global 1M](global-million-0.21a.json) · [0.20a results](snapshot20.md)
