# SIFT 0.20a benchmark and release decision

**Keep 0.20a off main.** The same 20,955 pages reproduced all four positional result sets. The new reader used **755.88 B/page** after publication and **897.43 B/page** at the largest measured peak. The limits are 650 and 850. The 0.19a and 0.20a readers produced identical ranked URLs for all 880 independent probes. Both diverged from full positional search on ordinary, strict and phrase queries. The original 1,000 B/page threshold and the tighter 0.20a criteria are reported separately.

Measured source [c02c56c5](https://github.com/Hammurabi/sift/commit/c02c56c5dd3a7211a6a3296c39926e4e8d6f4f5f) · [Replay and release checks](https://github.com/Hammurabi/sift/actions/runs/49658140195) · [Linux and Windows tests](https://github.com/Hammurabi/sift/actions/runs/49658140208) · [Merged 0.19a control](https://github.com/Hammurabi/sift/actions/runs/49656632097) · [All gates](gates-0.20a.json)

![Storage and agreement](snapshot20.svg)

## Independent Common Crawl pages

The sample contains **100,000 distinct pages** from 5 additional WET objects in CC-MAIN-2026-47. The selector rejected URL or normalized body-digest matches against the original crawl and earlier selected pages. The original WET records went to both engines. The harness verified the ordered IDs, canonical URLs and body hashes of each resulting collection before scoring.

Each engine searched five independent collections of 20,000 pages each. Each top ten is local to one collection. There was no global ranking across all 100,000 pages. Across collections, the benchmark sampled 320 ordinary queries, reused those 320 for strict search, and drew 160 terms and 80 phrases from the positional snippets. List totals include empty matches when present. The ordered comparison requires the identical URL sequence. The shared-hit count ignores order. Neither comparison is a human judgment of relevance.

| Independent set | 0.19a exact lists | 0.20a exact lists | 0.20a shared hits | Shared hits | Nonempty list matches | Partial flags |
|---|---:|---:|---:|---:|---:|---:|
| Ordinary | 307/320 | 307/320 | 3,138/3,200 | 98.06% | 307/320 | 14 |
| Evidence only | 307/320 | 307/320 | 3,131/3,186 | 98.27% | 306/319 | 14 |
| Sampled terms | 160/160 | 160/160 | 1,189/1,189 | 100.00% | 156/156 | 68 |
| Sampled phrases | 66/80 | 66/80 | 230/257 | 89.49% | 66/80 | 70 |

Of the 80 phrase probes with a positional hit, **8 returned no results** in either snapshot reader. The remaining 6 differences returned some results. These gaps limit use of the projected index for exact phrase search.

The merged 0.19a control [e6328e6b](https://github.com/Hammurabi/sift/commit/e6328e6b86932cdc00df3298e7eb231e0d15ab9c) used the same five input digests, query hashes and full positional output hashes. The 0.20a and 0.19a ordered output hashes matched in **20/20 groups**. Each group covers one query family on one collection. The sample is disjoint from the original crawl. Development and final runs reused the same sample and sampling rule. The independent results were used to evaluate the projection. No queries, URLs or labels from this sample were added to the engine.

| Independent storage | 0.19a | 0.20a | 0.20a target |
|---|---:|---:|---:|
| Initial directory, bytes per page across 100,000 pages | 791.27 | 763.01 | ≤650 |
| Largest measured peak in any store, B/page | 942.47 | 906.24 | ≤850 |

| Collection | Pages | Published B/page | Peak B/page | Warm queries/s | p50 µs | p95 µs | p99 µs | Edit ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 20,000 | 764.00 | 904.68 | 27,193 | 30.53 | 62.83 | 195.28 | 10.31 |
| 2 | 20,000 | 761.41 | 903.34 | 31,224 | 29.46 | 47.32 | 91.72 | 9.70 |
| 3 | 20,000 | 760.74 | 901.36 | 27,060 | 28.88 | 44.12 | 351.14 | 9.22 |
| 4 | 20,000 | 764.32 | 906.24 | 22,489 | 29.99 | 86.96 | 412.47 | 9.89 |
| 5 | 20,000 | 764.59 | 906.16 | 27,326 | 30.06 | 45.68 | 303.53 | 9.45 |

The independent 650 B/page check includes serving and pending-edit states. The frozen 650 B/page check uses the published and settled states. Both peak checks include replacement overlap. Timing uses four interleaved rounds per store, 64 warmups and 640 measured searches each. The independent ordinary probes are frequent single words. The frozen workload also contains more complex queries. Comparing their throughput directly would mix query distributions.

[Independent results](unseen-0.20a.json) · [0.19a independent results](unseen-control-0.19a.json) · [Selection and probes](../benchmarks/unseen20.py)

## Original Common Crawl replay

The archive `CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz` supplied 21,261 captures, of which 306 were duplicates. The three writers received the same stream on one logical CPU. The ordered identity SHA-256 was `8c2d6846222b698b65d1dd68909ecd160ba5a339f11ae7db0e37c8b3a8c0e8db`. These probes were used throughout development.

| Frozen set | Identical lists | Shared hits | Partial responses |
|---|---:|---:|---:|
| Ordinary | 106/106 | 1,045/1,045 | 3 |
| Evidence only | 106/106 | 967/967 | 3 |
| Sampled terms | 32/32 | 224/224 | 14 |
| Sampled phrases | 16/16 | 28/28 | 15 |

Five of the 106 strict queries returned no hits in both readers. All four groups of ranked URLs also matched 0.19a. The positional reference is [e8a673cd](https://github.com/Hammurabi/sift/commit/e8a673cd6a8189e37590d804ad401e5e83bb2b98) with the 0.16 Atlas Passages ordinary and strict hashes. Each strict hit requires literal body evidence and the expected digest. A partial flag means the projected vocabulary or evidence cannot establish complete coverage. Against the older 0.18a Balanced reader, phrase overlap is **24/28** across **15/16** identical lists. One prior top ten and its positional counterpart share only six URLs. Both scores remain visible. The 0.20a release check uses the positional order.

### Total storage

The total counts logical lengths of all collection files, including unused SQLite pages, WAL, SHM, pending changes, compressed dictionary copies, and overlapping snapshot files. It excludes allocator and filesystem block overhead, process memory, the executable, external source archive, separate benchmark databases, and independent backups. The monitor polls every 5 ms. Each peak also incorporates writer observations and the known size of simultaneously live snapshots. These are measured peaks, not worst-case guarantees. The web tests leave the 1 TB operating budget at its default and compare the actual footprint with the per-page target.

| State | 0.19a B/page | 0.20a B/page | Target |
|---|---:|---:|---:|
| Published directory | 784.06 | 755.88 | ≤650 |
| First publication peak | 843.05 | 814.87 | ≤850 |
| Recrawl and withdrawal peak | 792.60 | 765.21 | ≤850 |
| Live replacement peak | 930.38 | 897.43 | ≤850 |

Published storage fell by 28.18 B/page (3.59%) from the previous release. The 0.16 Atlas Balanced standalone file occupied 17,347,367 bytes, or 827.84 B/page. That historical measurement excludes a live update ledger.

| Published component | Bytes | B/page |
|---|---:|---:|
| Documents, evidence and shared dictionary copies | 9,276,804 | 442.70 |
| Score columns and terms | 5,345,718 | 255.10 |
| Atlas headers and checksums | 455 | 0.02 |
| SQLite, sidecars and other files | 1,216,512 | 58.05 |
| Entire directory | 15,839,489 | 755.88 |

Reaching 650 B/page on these 20,955 documents would require saving another **2,218,739 bytes**. The snapshot files alone already cost 697.83 B/page. Even eliminating all database overhead would leave the files 47.83 B/page over target. At the observed replacement peak the remaining gap was **993,840 bytes**.

| Live state | Directory bytes | Live pages | B/page |
|---|---:|---:|---:|
| Serving | 15,856,001 | 20,955 | 756.67 |
| Edit pending | 15,934,281 | 20,955 | 760.40 |
| Edit published | 15,856,996 | 20,955 | 756.72 |
| Removal published | 15,894,076 | 20,954 | 758.52 |
| Replacement settled | 15,838,390 | 20,954 | 755.86 |

The recrawl compiled one document. Withdrawal compiled none. Compaction reused 4 files (11,682,374 bytes) while replacing one dirty range. Across 49 continuity probes the selected result remained available. The new manifest was visible in 1.727 s. All four ranked hashes before and after the swap agreed. The update and replacement windows use 20,954 live pages after withdrawal.

### Speed and memory

The in-process benchmark measures one client on one logical CPU and excludes HTTP. Four alternating rounds each use 106 warmup queries and 1,060 measured searches with the result cache off. Reader results are medians over the four rounds. The highest of the four reader RSS peaks was 148.70 MiB. Publication timings are single observations. For 0.19a and 0.20a the in-process publication timer starts after staging the input. The older 0.18a timer covers the separate refresh command after packing. Import RSS includes staging and, for the combined bootstrap, index construction. Manual edit time covers the refresh command including process startup. It excludes import, the automatic batch delay and waiting for visibility.

The 0.18a Balanced column is measured on the same runner as 0.20a. The 0.19a column comes from the earlier run on the same pages. A fresh 0.19a build reproduced the same binary digest and ranked URLs. Hosted runner speed varies, so it is a historical reference.

| Metric | Paired 0.18a | Historical 0.19a | 0.20a | Target |
|---|---:|---:|---:|---:|
| Queries/s | 13,239.24 | 19,629.65 | 18,566.74 | ≥25,000 |
| p50 µs | 61.32 | 38.25 | 41.95 | ≤30 |
| p95 µs | 117.75 | 105.79 | 114.29 | ≤80 |
| p99 µs | 189.28 | 302.65 | 301.06 | ≤150 |
| Reader RSS, MiB | 290.65 | 186.54 | 148.63 | ≤150 |
| Import RSS, MiB | 105.59 | 618.37 | 353.26 | ≤100 |
| First publication, s | 19.89 | 30.54 | 20.12 | ≤15 |
| One edit, ms | 12.07 | 12.73 | 11.96 | ≤8 |

[Full original replay](snapshot-0.20a.json) · [Original 0.19a report](snapshot19.md) · [Combined release checks](../benchmarks/checks20.py)

### Development runs on the original pages

| Build | Ranges | Document B/page | Score B/page | Total B/page | Peak B/page | Reader MiB | Import MiB |
|---|---:|---:|---:|---:|---:|---:|---:|
| [98bb306c](https://github.com/Hammurabi/sift/actions/runs/49653174810) | 5 | 426.87 | 255.13 | 740.07 | 877.63 | 176.18 | 447.09 |
| [5272302d](https://github.com/Hammurabi/sift/actions/runs/49653935327) | 6 | 451.19 | 264.28 | 773.54 | 894.63 | 170.08 | 353.26 |
| [06ff2585](https://github.com/Hammurabi/sift/actions/runs/49655106969) | 5 | 442.73 | 255.10 | 755.91 | 897.50 | 150.84 | 353.26 |
| [68e80078](https://github.com/Hammurabi/sift/actions/runs/49656448819) | 5 | 442.70 | 255.10 | 755.88 | 897.43 | 148.51 | 353.34 |
| [c02c56c5](https://github.com/Hammurabi/sift/actions/runs/49658140195) | 5 | 442.70 | 255.10 | 755.88 | 897.43 | 148.63 | 353.26 |

The first build measured the posting changes with the previous document format. The later builds include the shared dictionary, joint evidence encoding and cost-based boundaries. On the original crawl, scores and terms shrank from 299.12 to 255.10 B/page. Documents and evidence grew from 426.87 to 442.70 B/page. The latter increase offset part of the savings. The first build therefore remains useful as a compression control. The last revision retains the same projected data and adds checks on publication, old stage cleanup and competing SQLite writes.

## Continuous updates and fixed-budget test

The final Linux binary also ran on generated fixtures. They test operational behavior and do not contribute to any Common Crawl score.

- Two HTTP readers issued 4,725 searches while 120 rounds replaced 64 of 16,384 documents per round. There were 0 fallbacks. Restart restored 16,384 documents. Median time from import completion to visibility was 85.13 ms and p95 was 504.76 ms.
- The 20,000-page budget test configured 20,000,000 bytes. Active files used 12,447,898 bytes, above the old half-budget ceiling. The full directory used 13,590,682 bytes after publication. The swap peaked at 16,104,914 bytes. A tighter 16 MiB test also admitted one replacement, refused a range rewrite that did not fit and rejected a competing 6,000-URL registration without advancing the queue. The separate upgrade test opened a real 0.19a store, compared initial orders, recrawled one URL, and compacted mixed generations without changing the existing budget policy.
- Both binaries opened the same 9,000-page 0.19a store. Across 480 multilingual HTTP queries before and 480 after six removals, candidate counts, partial flags, pagination, result IDs, URLs and returned evidence agreed. These probes include Boolean operators, phrases, ordinary search and strict search.

[Reader compatibility](reader-compat-0.20a.json) · [Update soak](snapshot-soak-0.20a.json) · [Fixed budget](elastic-0.20a.json) · [Upgrade test](../tests/upgrade20.py)

## What changed

| # | Improvement | How it works |
|---:|---|---|
| 1 | Streaming vocabulary | Tokenize each source field as it arrives from the staging database. Intern UTF-8 once and retain variable-width token IDs, compressed leads, and a bounded set of topic leaders. A later pass recomputes selected frequencies. The RAM bootstrap still stages SQLite and keeps a token tape. |
| 2 | SIMD intersections | Compare four document ordinals at a time with SSE2 on x86-64. Skewed lists can gallop, and other targets keep a scalar path. |
| 3 | Block-Max WAND | For two-list combinations, skip scoring only when an upper bound cannot reach the current competitive score. Keep candidate counts and withdrawal masks. |
| 4 | Adaptive phrase verification | Check compatible literal forms directly. Fall back to the Unicode tokenizer and a bounded cache of normalized fields. Preserve the existing verification limits and absolute quote offsets. |
| 5 | Shared dictionaries | Derive one Zstandard dictionary from frequent terms across the bootstrap corpus. Store a compressed copy in each independent file, charged in full. A rewritten range derives its dictionary locally. |
| 6 | Entropy-coded posting residuals | Encode changes relative to visible text and phrase intersections. Use centered interpolative codes for sorted coordinates and independent rANS streams for the weight distributions. |
| 7 | Joint document and evidence compression | Separate numeric metadata and interval geometry from the shared title, display and quote text. Titles can reference an exact display substring. Load quote text into one UTF-8 buffer with offsets per shard. |
| 8 | Adaptive shard sizing | Estimate work from text length, quotations and postings. Move contiguous boundaries toward equal cost and retain the rolling limit of 4,352 rows per initial range. |
| 9 | Dynamic reservations | Reserve measured output against actual headroom. Charge published files, unreclaimed generations, the database, sidecars and conservative WAL growth. The upper bounds shown for each side cannot be added together. |
| 10 | Incremental vocabulary | Reuse existing postings and count absence proofs for each key while merging live rows. Delta runs can add terms. The compiler does not reconstruct discarded source text or recover every unseen suffix. |
| 11 | Batched asynchronous publication | A live snapshot service polls every 20 ms, starts work at 64 pending rows or after a 100 ms coalescing window, and honors an earlier scheduled refresh. Withdrawals remain masked while waiting. Explicit refresh bypasses the window. |
| 12 | Independent benchmark | Select disjoint WET captures and hash the ordered inputs. Build full positional and candidate indexes before sampling queries. Compare every ordered list, update, recheck, and compact under an active reader. |

### Why the pruning bound stays valid after edits

For posting weight `w > 0`, document length `L`, shard mean `m > 0` and live corpus mean `x > 0`, the scoring denominator depends on `(x + 3L) / (x w)`. For every posting this is at least `(m + 3L) / (max(x, m) w)`. Taking the minimum of the right-hand expression over each block gives a conservative upper score bound even when another shard changes the global mean. The reader rounds the bound outward, includes the maximum metadata boost, and keeps ties for the stable ID comparison. The writer verifies that the final file decodes to the original projected columns and evidence before admitting it.

## Storage policy and compatibility

Use a fresh directory with `--balanced --snapshot-swap` to opt in. Keep the original crawl for later re-indexing. For one bounded WET input, use the RAM bootstrap. With a larger source, split it into collections or use staged updates. The in-memory initial build is limited to 32,768 accepted documents and 40 million tokens.

```sh
sift --dir ./web --balanced --snapshot-swap --ram-bootstrap --staged import input.wet.gz --format wet --tier auto
sift --dir ./web check
sift --dir ./web --balanced --snapshot-swap --snapshot-interval 1h
```

The previous generation remains readable while a changed range is built. Commit the new file list and retirement metadata atomically, switch the reader, then reclaim unreferenced files. Retirement removes the payload before its ownership marker. If an interrupted older cleanup left a nonempty unmarked generation, publication stops and retains the reservation. Account for it before resuming. The admission check can refuse a tight budget before the operating system runs out of space. Shared admission covers document publication, edits, seed registration, the crawl frontier and ranking batches. It does not impose a filesystem quota. Small service writes, database maintenance and WAL files pinned by other readers can still need extra space. The RAM staging database has its own memory ceiling. A pre-existing 0.19a store retains the original half-slot policy. Open a copy or take a backup before using 0.20a to write new frames. A 0.19a binary cannot read those new frames.

## Reproduction

Use the measured commit at the top of this report for the candidate binary. Keep this branch checkout for the saved measurements and offline verification tools. Build the candidate and the pinned 0.18a control in separate target directories. On Linux, supply their paths as the first two arguments to each replay. The [candidate workflow](../.github/workflows/evaluate20.yml) records the toolchain and executable digests. The [control workflow](../.github/workflows/control20.yml) repeats the same selection and positional comparison with the merged 0.19a engine. In the control JSON, `revision` identifies the harness and `engine_revision` identifies the engine. It needs network access to the Common Crawl archive and GNU time. The selection step uses temporary disk space for the source records and reference databases. These inputs are separate from the measured serving stores.

```sh
export PREVIOUS=e8a673cd6a8189e37590d804ad401e5e83bb2b98
export GITHUB_SHA=c02c56c5dd3a7211a6a3296c39926e4e8d6f4f5f
export SIFT_EVALUATE20=1
work="$(mktemp -d)"
python3 -I benchmarks/evaluate19.py ./sift ./sift-018 --workspace "$work" --output "$work/evaluate20.json"
python3 -I benchmarks/unseen20.py ./sift ./sift-018 --workspace "$work" --output "$work/unseen20.json"
python3 -I benchmarks/checks20.py "$work/evaluate20.json" "$work/unseen20.json" "$work/gates20.json"
```

The last command exits nonzero when a release target fails. The frozen report alone always keeps `merge_eligible` false. Run the following separately for offline integration tests and a recheck of the reports stored on this branch.

```sh
python3 -I tests/compact19.py ./sift
python3 -I tests/upgrade20.py ./sift-019 ./sift
python3 -I benchmarks/reader_compat.py ./sift-019 ./sift
python3 -I tests/batch20.py ./sift
python3 -I tests/elastic20.py ./sift
python3 -I benchmarks/soak18.py ./sift --rolling --rounds 120 --output soak20.json
python3 -I benchmarks/test_unseen20.py
python3 -I benchmarks/test_peaks19.py
python3 -I benchmarks/verify_snapshot.py
```
