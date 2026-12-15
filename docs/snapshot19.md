# SIFT 0.19a rolling snapshots

**Historical report.** The 0.19a branch subsequently merged into main at [e6328e6b](https://github.com/Hammurabi/sift/commit/e6328e6b86932cdc00df3298e7eb231e0d15ab9c). The original measurements and failed release checks below are unchanged.

[d27d999d](https://github.com/Hammurabi/sift/commit/d27d999d2949f2767db3a2ece378c6ca3eb9dc5f) · [run 49648388935](https://github.com/Hammurabi/sift/actions/runs/49648388935) · [Web measurements](snapshot-0.19a.json) · [Continuous updates](snapshot-soak-0.19a.json) · [Earlier projection](release19.md)

The replay streamed the same 21,261 captures to three writers on one logical CPU. Each retained **20,955 unique pages**. Before scoring, the harness checked the ordered IDs, expanded URLs and body digests against the frozen SHA-256. The builder received no benchmark queries. These examples were used throughout development and are not an independent relevance test.

- WET object `crawl-data/CC-MAIN-2026-47/segments/1793958855894.80/wet/CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz`
- Ordered identity `8c2d6846222b698b65d1dd68909ecd160ba5a339f11ae7db0e37c8b3a8c0e8db`
- Warm reader and update comparator [e8a673cd](https://github.com/Hammurabi/sift/commit/e8a673cd6a8189e37590d804ad401e5e83bb2b98), the pinned 0.18a Balanced build
- Historical size comparator [0.16 Atlas Balanced](release16.md#storage-and-memory), a standalone file of 17,347,367 bytes, or 827.84 B/page. It matched all 106 ordinary and 88 of the 106 strict lists. Its audit combined ranking and evidence in a single request. The warm timings below use ordinary search only.

Two checks failed during the original evaluation, `phrases_match_prior` and `no_measured_regression`. [Release checks](../benchmarks/evaluate19.py) retain the original top-ten comparisons. The historical size test includes live and pending directory sizes. The separate 1,000 B/page test includes publication, edit and swap peaks.

## One collection through publication and replacement

The first published collection contained **16,430,043 bytes**. Its five Atlas files used 15,213,531 bytes. SQLite and the remaining files used 1,216,512 bytes. The total includes unused database pages and all sidecars. It excludes process memory, the externally streamed archive, independent backups and the executable. These are logical file lengths, so allocation units and filesystem metadata can cost extra.

| Published component | Bytes | B/page |
|---|---:|---:|
| Compressed documents and retained evidence | 8,944,988 | 426.87 |
| Compressed scores and dictionary | 6,268,088 | 299.12 |
| Atlas headers, frame sizes and checksums | 455 | 0.02 |
| SQLite database and sidecars | 1,216,512 | 58.05 |
| Entire published directory | 16,430,043 | 784.06 |

The last change grouped dictionary entries and posting bytes into separate streams before compression and reduced the number of ranges from seven to five. The published collection shrank by 1,126,662 bytes compared with [the preceding build](https://github.com/Hammurabi/sift/commit/3ec108111d783f9b6c94f2dd5f2a83e2aa89ddd8). All four ordered positional hashes stayed identical.

| State | Total bytes | Live pages | Total B/page |
|---|---:|---:|---:|
| Initial import through publication, peak | 17,666,075 | 20,955 | 843.05 |
| After publication | 16,430,043 | 20,955 | 784.06 |
| After searches | 16,430,043 | 20,955 | 784.06 |
| Reader active | 16,430,043 | 20,955 | 784.06 |
| Recrawl waiting to publish | 16,508,355 | 20,955 | 787.80 |
| Recrawl published | 16,431,038 | 20,955 | 784.11 |
| Removal published | 16,472,270 | 20,954 | 786.12 |
| Recrawl and removal, peak | 16,608,230 | 20,954 | 792.60 |
| Replacing the affected range, peak | 19,495,079 | 20,954 | 930.38 |
| Settled after replacement | 16,429,095 | 20,954 | 784.06 |

The monitor samples every 5 ms. The reported peak also includes synchronous writer observations and the known size of simultaneously live snapshots. The denominator for the edit and removal window is the smaller live count. Initial import uses the final unique count. Observations do not establish an upper bound for every workload. The benchmark uses a configured budget of 1,000,000,000,000 bytes. It checks observed bytes per page independently.

A live recrawl compiled one document. Withdrawal compiled none. Forced compaction replaced one dirty range, reused **4 files** (12,173,294 bytes), and retired the previous range and edit file. The coexisting snapshot files alone occupied 18,253,815 bytes. The reader answered 114 continuity probes. The replacement became visible in 3.629 s. The harness compared ordered result hashes for all four sets before and after the swap and verified the remaining document identities.

The published directory was **917,324 bytes smaller** than the 0.16 standalone Balanced file on the same IDs. The historical comparison covers serving storage. It excludes the original compiler’s temporary files.

## Search agreement

Ordinary and strict checks compare against the positional index with the pinned 0.16 Passages hashes. Strict hits require body spans and a matching digest. The term and phrase tests use the original 0.18a Balanced ordered results. A shared hit counts once per query, regardless of its position. An identical list requires every result in the same position.

| Search set | Control | Shared top-ten hits | Identical lists | Responses flagged partial |
|---|---|---:|---:|---:|
| Ordinary | Positional | 1045 / 1045 | 106 / 106 | 3 |
| Evidence only | Positional | 967 / 967 | 106 / 106 | 3 |
| Sampled words | 0.18a Balanced | 224 / 224 | 32 / 32 | 14 |
| Sampled phrases | 0.18a Balanced | 24 / 28 | 15 / 16 | 15 |
| Sampled phrases | Positional | 28 / 28 | 16 / 16 | 15 |

Phrase probe 1 (zero-based) has **41 positional candidates**. The previous Balanced reader reported a partial list from 18 candidates. Only six of the two top tens overlap, so their union has 14 distinct URLs. The new reader matched 10 of the positional ten and 6 of the older ten. The original 0.18a comparison remains a release requirement.

At a diagnostic depth of 50 the candidate contained 28/28 of the prior top-ten hits and 28/28 of the positional top-ten hits. This diagnostic does not count towards either top-ten score.

All four sets matched the positional reference in order, including all 16 phrase lists. The compiler contains no query or URL allowlist. The selection rules favor repeated phrases, long terms, words in highly ranked documents, and languages with relatively few pages. Budgets were adjusted after inspecting outcomes, so these results describe this replay only.

The 32 words and 16 adjacent phrases are chosen by sorting hashes of lexical candidates drawn from positional snippets after import. A partial response means the projection cannot prove complete coverage, even if its ranked URLs match here. The separate multilingual fixture has 24 author-graded synthetic questions and does not measure internet-wide relevance.

## Paired performance

The candidate handled **44.8% more warm queries per second**. Its p99 latency rose by **69.1%**. Initial publication and single-edit publication were slower, and the RAM import used more memory.

The reader test alternates the order of the two programs over four rounds. Each round warms 106 questions and measures 1,060 searches with the result cache off. Reader numbers are medians. Publication and update numbers are individual observations. The new importer stages the WET capture in memory, so its import process peak includes indexing. The previous importer publishes in a separate process.

| Metric | 0.18a Balanced | 0.19a | Change |
|---|---:|---:|---:|
| Queries/s | 13,557.87 | 19,629.65 | +44.8% |
| p50 µs | 59.53 | 38.25 | -35.7% |
| p95 µs | 116.14 | 105.79 | -8.9% |
| p99 µs | 178.93 | 302.65 | +69.1% |
| Reader peak MiB | 290.71 | 186.54 | -35.8% |
| Reader process s | 3.71 | 2.82 | -24.1% |
| Import process peak MiB | 105.80 | 618.37 | +484.5% |
| Initial publication s | 19.26 | 30.54 | +58.6% |
| Recrawl import ms | 8.17 | 6.13 | -25.0% |
| Withdrawal ms | 6.29 | 5.98 | -4.9% |
| Idle refresh ms | 5.89 | 5.70 | -3.3% |
| Edit publication ms | 11.30 | 12.73 | +12.6% |
| Removal publication ms | 11.67 | 5.37 | -54.0% |

The offline rolling test started with 16,384 synthetic documents and 4 files. Two HTTP readers issued **22,509 searches** during 120 rounds of 64 replacements. No request fell back to another engine. HTTP p95 was 2.27 ms. Visibility after import took 960 ms at the median, 1120 ms at p95 and 2041 ms at most. The reader reopened with 16,384 documents after termination. Synthetic text compresses unusually well and is excluded from all web storage comparisons.

## Revisions on the same pages

Each line is one complete run. The first four runs relied on sampling for checkpoint overlap. Starting at `33336510`, the writer also records database and WAL lengths synchronously before truncation. The two phrase columns show overlap with the original 0.18a list and the positional list. All storage columns use total B/page. [Machine-readable series](snapshot-history-0.19a.json)

| Revision | Files | Published | Initial publication peak | Live edit peak | Swap peak | Ordinary /106 | Strict /106 | Terms /224 | Prior /28 | Positional /28 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| [72246b56](https://github.com/Hammurabi/sift/commit/72246b56c0609e07a095bfe4ae06bf2648fae274) · [run 49639033021](https://github.com/Hammurabi/sift/actions/runs/49639033021) | 2 | 1,044.48 | 6,272.40 | 1,053.03 | 1,985.50 | 105 | 106 | 219 | 23 | 27 |
| [1483e046](https://github.com/Hammurabi/sift/commit/1483e0469613087ef471f332677dc151d6268b25) · [run 49640368475](https://github.com/Hammurabi/sift/actions/runs/49640368475) | 1 | 862.19 | 864.48 | 870.73 | 1,667.79 | 106 | 106 | 222 | 22 | 26 |
| [0e92b03b](https://github.com/Hammurabi/sift/commit/0e92b03bf9c97714e78722e687dcd0b4a52e5919) · [run 49641817170](https://github.com/Hammurabi/sift/actions/runs/49641817170) | 7 | 891.50 | 950.49 | 900.05 | 1,011.82 | 106 | 100 | 224 | 22 | 26 |
| [2b3dcd69](https://github.com/Hammurabi/sift/commit/2b3dcd69ccca4dde5784a866d9745d9ef4ea8fb4) · [run 49643494478](https://github.com/Hammurabi/sift/actions/runs/49643494478) | 7 | 846.75 | 905.74 | 855.30 | 955.78 | 106 | 90 | 224 | 22 | 26 |
| [33336510](https://github.com/Hammurabi/sift/commit/33336510c6cd7bbc50cdd579c7a1a399c1db4c87) · [run 49645400307](https://github.com/Hammurabi/sift/actions/runs/49645400307) | 7 | 863.09 | 922.07 | 871.63 | 979.38 | 106 | 105 | 223 | 21 | 25 |
| [cfa71ea1](https://github.com/Hammurabi/sift/commit/cfa71ea150df58b5f9c3bacaf0eb86c1c58cd52c) · [run 49646418413](https://github.com/Hammurabi/sift/actions/runs/49646418413) | 7 | 800.66 | 859.64 | 809.20 | 907.89 | 105 | 104 | 221 | 22 | 21 |
| [3ec10811](https://github.com/Hammurabi/sift/commit/3ec108111d783f9b6c94f2dd5f2a83e2aa89ddd8) · [run 49647480078](https://github.com/Hammurabi/sift/actions/runs/49647480078) | 7 | 837.83 | 896.81 | 846.37 | 950.70 | 106 | 106 | 224 | 24 | 28 |
| [d27d999d](https://github.com/Hammurabi/sift/commit/d27d999d2949f2767db3a2ece378c6ca3eb9dc5f) · [run 49648388935](https://github.com/Hammurabi/sift/actions/runs/49648388935) | 5 | 784.06 | 843.05 | 792.60 | 930.38 | 106 | 106 | 224 | 24 | 28 |

A wider vocabulary experiment between the displayed runs [stopped before publication](https://github.com/Hammurabi/sift/actions/runs/49644664353) when it exceeded the compiler's limit. No web scores are attributed to that revision.

## Compatibility and failure cases

The reader opened two 6,000-page synthetic collections written by the preceding [ungrouped](https://github.com/Hammurabi/sift/commit/33336510c6cd7bbc50cdd579c7a1a399c1db4c87) and [grouped](https://github.com/Hammurabi/sift/commit/cfa71ea150df58b5f9c3bacaf0eb86c1c58cd52c) writers. Each test removed one document, rewrote one of two files and checked the four surviving phrase hits after reopening. The [bootstrap test](../tests/ram_bootstrap.py) also exercises malformed input and a deliberately incomplete load. The [range test](../tests/rolling19.py) compares a live replacement and its independent backup across three ranges.

## How to reproduce

Check out the measured revision linked above and build the pinned 0.18a control in a separate directory. On Linux, run these commands from the candidate checkout. The web test reads the archive over HTTPS and requires GNU time. The remaining tests use local data.

~~~sh
cargo build --release --locked --bin sift
S=target/release/sift
git worktree add --detach ../sift-018 e8a673cd6a8189e37590d804ad401e5e83bb2b98
cargo build --release --locked --bin sift --manifest-path ../sift-018/Cargo.toml
GITHUB_SHA=$(git rev-parse HEAD) PREVIOUS=e8a673cd6a8189e37590d804ad401e5e83bb2b98 \
  python3 -I benchmarks/evaluate19.py "$S" ../sift-018/target/release/sift --output replay.json
python3 -I benchmarks/peaks19.py replay.json
python3 -I benchmarks/test_peaks19.py
python3 -I tests/compact19.py "$S"
GITHUB_SHA=$(git rev-parse HEAD) python3 -I benchmarks/soak18.py "$S" --rolling --rounds 120 --output rolling.json
~~~

A successful replay means the measurements completed. Inspect `merge_eligible`, the individual checks and the raw observations to decide whether to promote the build.

## Using the experimental writer

Keep the original WET file if you will need to rebuild. Use a new directory and a bounded input for the initial publication.

~~~sh
sift --dir ./trial --ram-mib 4096 --balanced --snapshot-swap --ram-bootstrap --staged import input.wet.gz --format wet --tier auto
sift --dir ./trial --ram-mib 4096 --balanced --snapshot-swap --no-seed --no-crawl --snapshot-interval 1s
~~~

From another terminal, submit further changes to the same directory without `--ram-bootstrap`.

~~~sh
sift --dir ./trial import changes.wet.gz --format wet
sift --dir ./trial check
~~~

The first import stages the capture in RAM and builds the vocabulary once. It partitions the result into ID ranges of up to 4,352 rows. An interrupted or oversized initial load cannot publish a subset of the input. The first import accepts at most 32,768 unique pages with additional limits on capture bytes, expanded bytes, token count and vocabulary. The reader's RAM setting is separate from the compiler's transient allocations.

Subsequent writes queue edits and mark retired document IDs. The writer validates each replacement, publishes the manifest transaction, and reclaims the old files before rewriting the next range. The reader switches to the new generation and reuses unchanged ranges. Large frames store dictionary prefixes, widths, suffixes, codec tags and posting bytes in separate streams before compression. They group quote lengths and encode each start as a gap from the previous end. The writer verifies that both documents and integer posting lists survive decoding before publication. This reader accepts older frames. Older readers cannot open the grouped variant. A full recrawl is a sequence of publications. Readers can observe a mixture of old and new ranges during that sequence.

The configured disk budget still reserves half for published files and half for writes. The measured 930.38 B/page peak does not imply that a configured budget of 1,000 B/page would admit the same archive. Rolling replacement reduces observed overlap, but the writer still enforces the two reservations. The published projection cannot recreate discarded source content. Short tokens, uncommon words and unindexed phrases may have partial coverage. Separate evidence intervals retain their original byte offsets and cannot manufacture adjacency across a gap.
