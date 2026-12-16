# 0.22a exact phrase replay

**Keep the format opt-in and off main.** The published version 5 snapshot matched every tested ordered URL list against the positional control. It needed 3,391.55 B/page on one million pages. That exceeds the target before allowing any room for concurrent updates. [Usage and architecture](exact22.md) · [Machine-readable checks](gates-0.22a.json)

![One million Common Crawl pages](snapshot22.svg)

## What changed at one million pages

| Measure | 0.21a | 0.22a |
|---|---:|---:|
| Ordinary hits shared with control | 602/640 (94.06%) | 640/640 (100.00%) |
| Ordered ordinary lists | 58/64 | 64/64 |
| Strict hits | 606/640 | 640/640 |
| Term hits | 237/271 | 271/271 |
| Phrase hits | 70/131 (53.44%) | 131/131 (100.00%) |
| Ordered phrase lists | 2/16 | 16/16 |
| Published B/page | 748.84 | 3,391.55 |
| Peak B/page | 805.48 | 3,448.18 |
| Reader peak on the original query groups (MiB) | 4,653.3 | 171.0 |
| Warm ordinary loopback req/s | 952.1 | 155.4 |
| Warm ordinary loopback p95 (ms) | 1.62 | 9.14 |

The old 53.44% was the fraction of reference hits recovered for the same query. It did not measure how often a returned phrase was true. The revised positional columns recover 61 additional reference hits. The reader also agreed on the ordering. The new reader peaked at 172.3 MiB after the longer phrase groups, within the 512 MiB goal.

On this collection the new store was 16.0% smaller than the full positional control and 4.53 times as large as the 0.21a projection. The exact reader loads matching dictionary blocks and postings from disk, including work for ranges that produce no result. This costs substantial search time. The previous projection kept decoded data in memory. To meet 850 B/page on these inputs, the exact store would need to shed another 74.9% of its measured size.

## Effect of sharing more phrase starts

The [earlier build](https://github.com/Hammurabi/sift/actions/runs/49676988051) capped shared rules at 128 KiB per range and buffered each entire range at activation. The measured branch raised that allowance to 512 KiB, streamed validation and added bounded compaction and evidence fixes. Both runs matched all 131/131 sampled phrase hits and the same ordinary rankings. On a million pages, the later build saved **12.58 B/page** compared with the earlier build. Its peak RSS after long probes changed from 152.5 to 172.3 MiB. Warm loopback throughput changed from 140.1 to 155.4 req/s. Separate hosts and multiple implementation changes make this a comparison of two complete builds. [Earlier measurements](pilot-0.22a.json)

## Ranking evidence

Each cell gives identical ordered top-ten URL lists, then shared hits divided by reference hits. Both metrics compare each query to its own positional answer. A change in order can lose a list even if all hits are shared. Some queries have fewer than ten results.

| Collection | Ordinary | Strict | Terms | Phrases | 4 words | 8 words | 12 words |
|---|---:|---:|---:|---:|---:|---:|---:|
| Original 20,955 | 106/106 · 1045/1045 | 106/106 · 967/967 | 32/32 · 224/224 | 16/16 · 28/28 | 16/16 · 28/28 | 16/16 · 16/16 | 16/16 · 22/22 |
| 5 × 20,000 | 320/320 · 3200/3200 | 320/320 · 3186/3186 | 160/160 · 1189/1189 | 80/80 · 257/257 | 80/80 · 105/105 | 80/80 · 101/101 | 80/80 · 129/129 |
| Global 100k | 64/64 · 640/640 | 64/64 · 640/640 | 32/32 · 248/248 | 16/16 · 96/96 | 16/16 · 26/26 | 16/16 · 25/25 | 16/16 · 43/43 |
| Global 1M | 64/64 · 640/640 | 64/64 · 640/640 | 32/32 · 271/271 | 16/16 · 131/131 | 16/16 · 71/71 | 16/16 · 41/41 | 16/16 · 30/30 |

The first four groups use the stored 0.21a query hashes and require matching ordered control hashes. The held-out 100k is five separately searched stores. The global 100k is one corpus and is the first 100k of the million. The global selector excluded the original 20,955 pages and all five holdouts by URL and body digest. The experiment covers **1,120,955 distinct pages** from CC-MAIN-2026-47. The global prefix and final store have different probe draws.

The 64 global ordinary probes come from selected source prefixes. Strict mode reuses the ordinary probes and requires supporting body spans and a matching digest. The term and phrase probes come from reference snippets. Each extra length adds 16 contiguous sequences selected by hash from those snippets. This samples common and retrievable language. It cannot establish exhaustive corpus recall, human relevance or byte-for-byte literal matching. Separate [direct scans](scan-0.22a.json) check positives and negatives against known fields.

## Storage and memory

| Collection | Positional B/page | Exact B/page | Peak B/page | Worst batch B/page | Shared ranges | Reader MiB | Import MiB |
|---|---:|---:|---:|---:|---:|---:|---:|
| Original 20,955 | 4,028.56 | 3,383.30 | 3,963.47 | 3,443.46 | 6/6 | 23.7 | 446.9 |
| Holdout 1 | 4,034.76 | 3,381.48 | 4,037.50 | 3,442.86 | 5/5 | 24.2 | 443.2 |
| Holdout 2 | 4,021.04 | 3,371.54 | 4,026.18 | 3,433.33 | 5/5 | 24.2 | 442.0 |
| Holdout 3 | 4,059.75 | 3,395.30 | 4,080.31 | 3,457.09 | 5/5 | 23.8 | 453.1 |
| Holdout 4 | 4,073.06 | 3,410.13 | 4,097.22 | 3,472.13 | 5/5 | 23.9 | 449.9 |
| Holdout 5 | 4,074.70 | 3,427.72 | 4,107.06 | 3,489.72 | 5/5 | 24.0 | 458.7 |
| Global 100k | 4,026.45 | 3,384.14 | 3,518.98 | 3,479.96 | 25/25 | 36.8 | 377.3 |
| Global 1M | 4,036.59 | 3,391.55 | 3,448.18 | 3,479.96 | 255/256 | 172.3 | 431.8 |

Published bytes count the logical lengths of all collection files including SQLite, sidecars, empty pages, dictionaries, positions, manifests and update state. Peak uses the larger of publication, writer observations and directory samples during build and live edits. The edit test divides by the remaining document count after withdrawal. The global peak uses the completed collection size for the import phase. Worst batch divides each import peak by the documents published up to that window. The largest observed value across these measures was **4,107.06 B/page**. For the five holdouts the overview uses the weighted published mean and largest store peak.

The measured store excludes the executable, external source archive, independent control, duplicate test fixtures, backups, allocator and filesystem overhead. Optional recovery and workspace reserves were disabled for this replay. Configured reservations consume additional capacity. Directory sampling ran at 5 ms on the independent stores, 25 ms for global appends, and 10 ms for edits. Brief spikes between samples and disk blocks held by unlinked open files can escape directory totals.

Shared ranges gives the number actually using the recursive encoding out of all active ranges. Reader memory is the serving process high-water mark including the longer phrases. Import memory is the largest candidate import process high-water mark. Neither is whole-machine memory. Corpus runs used a 4,096 MiB planning setting. The measured scale is one million pages.

## Latency and live updates

| Collection | Positional req/s | Exact req/s | Exact p50 ms | Exact p95 ms | Exact p99 ms | Searches during updates | Edit visible ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| Original 20,955 | 904.6 | 576.8 | 1.48 | 3.20 | 3.71 | 70 | 37.0 |
| Holdout 1 | 929.3 | 707.8 | 1.36 | 1.63 | 2.15 | 100 | 186.5 |
| Holdout 2 | 918.0 | 719.8 | 1.37 | 1.57 | 1.63 | 103 | 36.1 |
| Holdout 3 | 856.2 | 696.0 | 1.39 | 1.74 | 1.84 | 113 | 38.2 |
| Holdout 4 | 937.8 | 697.3 | 1.39 | 1.67 | 2.39 | 111 | 186.2 |
| Holdout 5 | 865.0 | 707.5 | 1.37 | 1.75 | 1.79 | 108 | 39.1 |
| Global 100k | 568.8 | 768.4 | 1.17 | 1.89 | 3.36 | 66 | 58.7 |
| Global 1M | 42.8 | 155.4 | 6.14 | 9.14 | 13.47 | 379 | 48.2 |

The same harness measured the positional control and version 5 using a single loopback client. It primed ordinary queries and timed forward and reverse passes, including connections and JSON decoding. The original and five holdout runs used one pinned CPU each. Global jobs used the runner's default CPU set. These warm samples measure a serial client. Sustained concurrent capacity remains unmeasured. The 0.21a comparison uses an earlier run on a different runner.

On the original 20,955 pages the separate in-process test ran 106 searches after 106 warmups. It measured 773.5 queries/s and p50/p95/p99 of 1,049.1/2,627.7/3,186.5 µs. A single short pass cannot establish a stable speedup. The initial publication phase took 13.49 seconds. The 0.21a extended timing used a different repetition count.

Each live trial changed one existing page, searched for its new phrase, removed the page and compacted while querying an unaffected topic. Deletion had to mask the term and phrase before refresh. The reader had to catch up with the committed generation. The global 100k trial used an isolated copy so the original prefix could keep growing. Edit visibility includes the refresh command, polling and reader reload.

## Recovery and correctness

| Test | Result |
|---|---|
| [Adversarial phrases](exact-0.22a.json) | Found the true hit after 4,097 false candidates in 4,109 pages. Checked field boundaries, repeated words, collisions, late matches, three evidence endpoints, recrawl, removal, compaction, corruption and five injected failures. |
| [Independent scans](scan-0.22a.json) | Two sets of 5,000 queries matched complete field scans of 90 pages each, with direct and shared encoding. The longest probe contained 1,023 words in 2,047 bytes. |
| [Repeated term](repeated-0.22a.json) | A single window containing 19.2 million occurrences split across two ranges. Compaction preserved identity and both tail hits. |
| [Older reader](reader-compat-0.22a.json) | No response changes on 480 legacy probes before and 480 after withdrawals. |
| [Injected failures](faults-0.22a.json) | 10,000 seeded additional trials plus fixed failures. Checks covered partial writes, quota, sync, preallocation, WAL, worker and retirement interruption. All 36 restart searches under WAL, block and inode pressure returned expected results. |
| [Isolation and restart](recovery-0.22a.json) | Verified 33,001 rolling records, replay after process kills, workspace rotation, reader admission, collector isolation and WAL checkpoint recovery with 24 successful searches during the pause. |
| [Live updates](snapshot-soak-0.22a.json) | Two readers, 16,384 documents, 120 rounds of 64 replacements, 1,505 uncached phrase searches, zero fallbacks, successful forced restart. Median visibility after import was 61.5 ms. |
| [Concurrent load](snapshot-soak-load-0.22a.json) | Repeated the 120 rounds while another process ran failure tests on separate stores. All 1,614 searches used the exact reader. |

These tests cover repeatable software failures on disposable stores. They do not prove safety during arbitrary hardware faults. Keep a verified backup and allow space for live overlap, recovery and growth.

## Reproduce

The [replay workflow](../.github/workflows/replay22.yml) built [the measured implementation](https://github.com/Hammurabi/sift/commit/56b033a5c12f3efd7ac62277bc1539e1074bc546) and the pinned positional control. [Archive job](https://github.com/Hammurabi/sift/actions/runs/49678070836) · [Linux and Windows tests](https://github.com/Hammurabi/sift/actions/runs/49678070824)

The workflow uses a fresh workspace for each suite. The million option extends the verified 100k store in 20,000-page windows. It checks ordered identities, archive and selection digests and baseline rankings. Archive availability, matching content, CPU and cache state affect reruns. The saved evidence contains aggregate measurements and hashes. No raw WET records or query text are needed for offline verification.

[Original](snapshot-0.22a.json) · [Five holdouts](unseen-0.22a.json) · [Global 100k](global-100k-0.22a.json) · [Global 1M](global-million-0.22a.json)

```bash
python3 -I benchmarks/test_verify22.py
python3 -I benchmarks/verify22.py
python3 -I benchmarks/report22.py
python3 -I benchmarks/verify22.py --enforce
```

The last command exits unsuccessfully while the release thresholds fail. For new local runs use the corresponding Linux executable and the previous 0.21a executable for the compatibility check.

```bash
python3 -I tests/exact22.py "$SIFT" --faults
python3 -I tests/fault22.py "$SIFT" --cycles 10000 --workers 4
python3 -I tests/recovery22.py "$SIFT"
python3 -I benchmarks/repeated22.py "$SIFT"
python3 -I benchmarks/scan22.py "$SIFT"
python3 -I benchmarks/reader_compat.py "$SIFT_021" "$SIFT"
python3 -I benchmarks/soak18.py "$SIFT" --exact-phrases --rounds 120 --output trial.json
```
