# SIFT 0.19a experimental compression

This page records an earlier projection. See [rolling snapshots](snapshot19.md) for the latest results.

**Hold this candidate off main.** The experiment loses search coverage. The default `--balanced` writer still keeps the searchable text used by 0.18a. The experiment requires a fresh directory and explicit opt-in. The benchmark includes all the bytes of that directory.

[Measured source](https://github.com/Hammurabi/sift/commit/a437ed2ecb97d74c0e2286ef5f073f3fece4b1b6) · [Paired web run](https://github.com/Hammurabi/sift/actions/runs/49628011602) · [Raw results](measurements-0.19a.json) · [Historical harness](https://github.com/Hammurabi/sift/blob/a437ed2ecb97d74c0e2286ef5f073f3fece4b1b6/benchmarks/evaluate19.py)

## What one page costs

The metric is the sum of logical lengths of **all files inside the collection** divided by the number of live, unique documents. It counts SQLite, unused database pages, journal and shared memory files, Atlas files, and any other files in the tree. External input archives, the executable, independent backup copies and process RAM are separate. A filesystem can allocate additional blocks. The samples below do not bound peak disk space during ingestion or compaction.

| Collection state | 0.18a Balanced B/page | 0.19a projection B/page |
|---|---:|---:|
| Staged before first publication | 3,735.95 | 3,651.51 |
| After first publication | 5,707.96 | 975.46 |
| After search | 5,707.96 | 975.46 |
| Live service ready | 5,707.96 | 975.46 |
| Replacement committed, awaiting publication | 5,713.07 | 981.17 |
| Replacement published, service open | 5,714.50 | 983.57 |
| Replacement published, service closed | 5,714.50 | 983.57 |
| Withdrawal published, service open | 5,713.15 | 980.23 |
| Withdrawal published, service closed | 5,708.43 | 975.51 |

After the first publication the measured store contained **20,440,841 bytes**. Atlas files accounted for 458.65 B/page and all remaining files accounted for 516.81 B/page. These two components make up the directory total.

Use the after-publication row to compare with the 0.18a report. A newly accepted page first enters an ordinary compressed source group. A reader can also hold the write-ahead log open across a publication. The storage requirement during a bulk import can therefore be much larger than the steady-state figure.

## What was searchable

The web replay streamed one WET object into three writers on one CPU. The positional reference and Balanced reference both use [the pinned 0.18a revision](https://github.com/Hammurabi/sift/commit/e8a673cd6a8189e37590d804ad401e5e83bb2b98). Each accepted 20,955 pages from 21,261 captures after eliminating 306 duplicates. The test verifies an ordered hash of document IDs, expanded URLs and body digests on all three stores. It checks all 20,955 experimental rows reached the compact representation.

- WET object `crawl-data/CC-MAIN-2026-47/segments/1793958855894.80/wet/CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz`
- Ordered identity SHA-256 `8c2d6846222b698b65d1dd68909ecd160ba5a339f11ae7db0e37c8b3a8c0e8db`

| Search set | Reference | Shared top-ten hits | Identical ordered lists |
|---|---|---:|---:|
| Ordinary | Positional | 1,042 / 1,045 | 105 / 106 |
| Verified body evidence | 0.18a Balanced | 870 / 999 | 71 / 106 |
| Sampled terms | 0.18a Balanced | 146 / 224 | 15 / 32 |
| Sampled phrases | 0.18a Balanced | 4 / 28 | 2 / 16 |

Ordinary search compares the first ten URLs with the full positional index. Strict search requires literal body evidence and compares against 0.18a Balanced, which retains the original full body. A shared hit counts once per query, regardless of rank. A matching list requires every URL in the same position. These measure agreement with reference engines. No human relevance labels exist for these web queries.

The only ordinary ranking that differed was the Arabic query `المدرسة`. Its three reference hits were absent. All 106 ordinary responses reported partial coverage, including lists that happened to agree with the reference. The projection lost 129 of the 999 strict reference hits. A retained frequency can qualify a page for ordinary search even after its original supporting passage has been discarded. Likewise, knowing that two words occur on a page cannot establish whether they occur in sequence.

The 106 queries were reused during development. After seeing misses in earlier runs, the vocabulary policy added room for right-to-left scripts and terms repeated heavily on one page. The separate diagnostic samples 32 longer words and 16 adjacent phrases by sorting hashes of candidates found in full-reference snippets after indexing. The compiler sees no queries. These probes are a reproducible stress test. They cannot estimate internet-wide recall. The separate 24 graded synthetic queries run on a small unsealed database and cannot establish the projection's quality.

## Continuous updates and latency

The measured edit compiled **1** page in 12.86 ms. Removing it compiled **0** pages and published in 12.09 ms. The test confirmed the replacement after restarting the reader and confirmed its withdrawal before and after the next publication. These are individual manual refresh times.

| Same-host web replay | 0.18a Balanced | 0.19a projection |
|---|---:|---:|
| Initial publication time (s) | 19.86 | 85.61 |
| Warm p50 (µs) | 59.77 | 42.06 |
| Warm p95 (µs) | 117.42 | 90.97 |
| Warm p99 (µs) | 179.57 | 157.89 |
| Queries/s | 13,538.22 | 17,674.38 |

Read these timings alongside the results above. The workloads can return different documents, and shorter or missing results can reduce work.

The [separate offline test](soak-0.19a.json) used two HTTP readers, a one-second publication interval, disabled network crawling and 16,384 **generated** documents. It verified that all initial pages had been projected. In 120 rounds of 64 replacements it checked 21,099 searches, including 1,125 live fallbacks. HTTP p95 was 9.02 ms and the slowest observed request took 94.50 ms. Publication visibility p95 was 1.05 s. The service reopened after forced termination and passed the integrity check. This exercises updates and recovery only. It supplies no storage or general relevance claim.

## Why the experiment saves space

1. A bounded two-pass census covers up to 32,768 adjacent IDs. It allocates a global vocabulary and divides extra slots among writing systems using diminishing returns. The algorithm reserves up to 40,960 global terms, 45,056 more across scripts, and two additional pools of up to 6,144 entries each for right-to-left words and local prominence. Overlap between pools reduces the number of unique terms. An approximate heavy-hitter count selects up to 5,632 short phrases by document support and association. The final pass counts exact weighted frequencies and full token lengths for the selected terms. An omitted word still breaks a phrase.
2. Within each 4,096-ID range, reversible row permutations bring similar documents closer. The encoder tries alternate posting layouts and groups word suffixes, lengths and posting bytes by role. It compares final sizes with directory overhead. These coding choices are lossless for the selected postings.
3. Literal text competes for space using single-term rank and the joint score of two terms across a cohort. The top candidates keep original UTF-8 bytes and offsets. A bitmap and population count locate each document inside an independently compressed group of 128 rows. Full titles and URLs remain available. Resident readers reconstruct their field indexes in memory.
4. Publication installs the evidence groups, posting manifest and source retirement in one database transaction. Later edits add exact deltas and mask obsolete rows. Merging remaps live posting coordinates without re-tokenizing the short excerpts. A backup must include the primary Atlas files. The integrity check detects missing files, and a damaged sealed range requires a backup or a fresh crawl.

### Selection math

For a writing system with remaining vocabulary mass $M_s$ and $k_s$ slots already assigned, the next slot goes to the largest $M_s/(1+k_s)^2$. Cross-products compare the ratios using integers. Within a pool, words with higher document frequency come first. The evidence selector then evaluates the strongest single-word candidates across ranges. For each page it considers at most 66 pairs among its 12 strongest eligible terms, using the sum of their BM25 contributions. Literal spans compete on estimated usefulness divided by the square root of the span cost. There is a shared allowance of 166 uncompressed bytes per document for these additional spans, alongside a short initial excerpt. This is a selection heuristic. It gives no proof of relevance equivalence.

### Limits

Removing unselected words, positions and body text is irreversible. Search responses flag partial coverage. A missing term cannot prove that a page lacks it. Some exclusion queries conservatively omit projected pages. A first publication qualifies for projection when the cohort's estimated document sizes sum to at least 8 MiB and the range estimate fits 24 MiB. The estimates are admission costs, separate from the measured directory size. New edits, unusually large ranges and small collections can retain complete source groups. The experiment does not guarantee a per-page ceiling for arbitrary archives or a continuously growing crawl.

## Reproduce

Use a fresh scratch directory on Linux with GNU time and network access to Common Crawl. The harness creates all three stores and verifies the reference identities.

~~~sh
cargo build --release --locked --bin sift
git worktree add --detach ../sift-018 e8a673cd6a8189e37590d804ad401e5e83bb2b98
(cd ../sift-018 && cargo build --release --locked --bin sift)
S=./target/release/sift
OLD=../sift-018/target/release/sift
python3 -I benchmarks/evaluate19.py "$S" "$OLD" --output evaluate19.json
python3 -I tests/compact19.py "$S"
python3 -I benchmarks/soak18.py "$S" --experimental-projection --rounds 120 --output soak19.json
~~~

For an isolated experiment only, create a new store with `sift --dir ./scratch-projection --balanced --experimental-projection init`. The selection is persisted. Keep the originals separately if they will be needed again. Reverting to full coverage requires reimporting or recrawling into a new standard Balanced directory.
