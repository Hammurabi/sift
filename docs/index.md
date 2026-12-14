# Packed positional index

SIFT 0.6 moves searchable terms and their positions from a writable FTS5 index into small immutable segments. The engine stores both forms inside `sift.sqlite3`. A search sees one committed generation, including pages that arrived seconds ago.

## Packing an existing directory

Stop automatic collection and any other writers. Back up the complete directory while it is closed. Use a 0.6 binary for every process that opens the upgraded store.

```sh
sift --dir ./sift-data stats
sift --dir ./sift-data pack
sift --dir ./sift-data check
sift --dir ./sift-data stats
```

The first write upgrades the schema to version 3. The read path also recognizes legacy versions 1 and 2. To downgrade, restore the pre-upgrade backup. Older readers have no way to search sealed segments.

`pack` takes the automatic collection lock. It records the highest pending ID, seals through that point, reclaims deleted slots and joins eligible adjacent runs. Its report includes `sealed`, `rewrites`, `before`, `after` and `elapsed_ms`. It needs temporary space for each replacement and its journal. If space runs short, release long-running readers, free disk space and rerun the command. Committed work survives interruption. One pending slice may scan the remaining FTS vocabulary, so allow time for large legacy migrations.

New stores pack automatically. A committed batch can trigger a rollover at **16,384 pending documents** or an estimated **32 MiB** of staging data. Timed maintenance can seal at **512 pending documents** and does at most one compaction per invocation. Small stores remain searchable in FTS5 until a threshold or explicit pack. Run `maintain` for routine work and `pack` to consolidate a finished import.

## What happens to a posting

1. Read the actual token, document, field and offset from FTS5. Preserve body positions even for pages whose display copy retains only 240 bytes.
2. Number documents locally in ascending ID order. A segment holds at most 65,536 slots and 4,194,304 tokens. Long-key inputs and available page space can reduce the batch. Encode document ID deltas separately from token counts and compress the map with Zstandard.
3. Convert increasing integers to gaps. Store the first value directly and subsequent values as `current - previous - 1`. Consecutive values give zero. Fit independent codes for document gaps, body positions and metadata positions.
4. Factor out a common field mask and implicit unit frequency where possible. A word occurring once in the entire segment has a short form. Other counts use Elias gamma codes when needed.
5. Group sorted keys by shared UTF-8 byte prefix. Each independent page holds posting payloads, suffixes and descriptors. Keep Zstandard compression when it saves more than the size threshold. The previous page's compression ratio helps choose the next page size for SQLite's overflow layout. Large posting lists can occupy their own page.
6. Compare per-document position totals with FTS5's column lengths, publish the segment and remove the old postings in the same transaction. A failure rolls back that segment. Readers can finish using the prior snapshot.

The integer encoder prices competing codes exactly. For a gap with bit length `l`, a split at `k` costs `k + 1` bits if `l <= k`, or `2*l - k` otherwise. A single sweep over a histogram finds the least expensive split and compares it with a fixed-width representation. Dense sequences can need **zero gap bits**. Headers and term data still take space. This is lossless and uses no trained model.

## Retrieval and updates

- Exact terms use a frequency decoder that skips fixed-width position bits where possible. Phrases retain ordered offsets and cannot cross a field boundary. Prefixes expand within the requested range. Boolean intersections use bitsets and population counts over local document IDs.
- Clean segments supply corpus counts directly from the directory. A miss skips the ID map. The per-thread cache holds up to 16 immutable maps with at most 3 MiB of ID and length arrays in total, plus up to eight small dictionary pages. Cache keys depend on the stored bytes.
- A fully sealed, deletion-free one-term search can select the highest BM25 scores before multiplying by the common positive inverse document frequency. Other searches combine evidence across the writable tail and all segments. When the scoring buffer fills, SIFT repeats the matching pass with final global statistics. Broad queries still have to read matching postings.
- Updates retire old IDs. A deletion immediately masks the old slot for search and suggestions. Compaction drops the obsolete bytes from live index pages. Normal maintenance prioritizes runs with at least one eighth of slots retired. It also favors small neighboring runs within a 3-to-1 size ratio. Explicit packing can combine more unequal neighbors within document, token and byte limits.
- The integrity check validates directory totals, ID coverage, per-page and map checksums, posting order, field offsets and live token counts. Checksums detect damaged data. Recovery requires a good backup.

The Common Crawl seed path streams WET over HTTP. Sealing removes the corresponding writable postings. Local file imports follow the [explicit cleanup rules](operations.md#streaming-and-cleanup). Display text follows the selected retention tier. Searchable terms can reveal content beyond a snippet. Redact sensitive material before importing it.

## Reproduce the measurements

Build the locked release binary and use Python with SQLite support for FTS5 contentless deletion and `dbstat`. The two `--wet` commands access Common Crawl. The other workloads are local. Every run creates a temporary directory.

```sh
cargo build --release --locked
python -I tests/packed.py ./target/release/sift
python -I benchmarks/index.py ./target/release/sift
python -I benchmarks/index.py ./target/release/sift --wet
python -I benchmarks/scale.py ./target/release/sift
python -I benchmarks/scale.py ./target/release/sift --wet
```

The [comparison](https://github.com/Hammurabi/sift/actions/runs/49291326558) optimizes the FTS5 tree before measuring. It repeats the same workload after packing in place. Each phase warms the queries and times 400 serial lexical top-ten searches on one logical CPU. The comparison checks ordered result URLs independently of the timing loop. It measures allocated pages for FTS5 and packed tables and indexes with `dbstat`. Live database size excludes free pages and sidecars. A file can retain reusable free pages after a merge.

| Corpus | Format | Index bytes | Live database bytes | Searches/s | p50 | p95 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Web, 4,906 | Optimized FTS5 | 16,703,488 | 23,646,208 | 773 | 1.095 ms | 3.123 ms |
| Web, 4,906 | Packed | 13,283,328 | 20,217,856 | 1,352 | 0.708 ms | 1.258 ms |
| Generated, 10,000 | Optimized FTS5 | 3,743,744 | 10,366,976 | 617 | 1.294 ms | 2.760 ms |
| Generated, 10,000 | Packed | 1,949,696 | 8,564,736 | 1,237 | 0.778 ms | 1.779 ms |

The web run streamed 5,000 eligible records from the November 2026 Common Crawl object selected by `pilot-a`. SIFT retained 4,906 after duplicate detection. Packing took 2.04 seconds for these pages and 0.41 seconds for the generated corpus. All ten web and eight generated queries returned the same ordered top-ten URLs across formats.

The [Linux release tests](https://github.com/Hammurabi/sift/actions/runs/49291326655) also measure two isolated operations. A synthetic dense list of 65,536 documents took 15.87 bits per document for that term. The decoder processed 65.7 million documents/s for frequencies and 23.0 million/s for full positions. The vector test alternated the old and new readers over 128 rounds with identical top-30 results on 4,096 codes. Throughput increased from 1,972 to 4,112 searches/s at 256 dimensions and from 1,644 to 2,940 at 512. These memory-resident measurements exclude model inference and network requests.

The [larger workload](https://github.com/Hammurabi/sift/actions/runs/49291530595) exercises automatic packing, live-tail reads and consolidation. Its timings use 100 serial searches per phase. The inputs and query mix differ from the small comparison.

| Corpus | Pending before pack | Final segments | Mixed searches/s | Packed searches/s | Packed p95 | Live bytes/page |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Web, 20,955 | 8,552 | 6 | 154 | 506 | 2.65 ms | 4,157 |
| Generated, 120,000 | 5,312 | 4 | 113 | 201 | 21.20 ms | 860 |

The mixed measurements include newly arrived pages in FTS5 as well as sealed runs. Both corpora retained the ordered top ten on all ten queries after consolidation. The web sample completed one WET object and held 2,321 full and 18,634 passage records. The generated workload used 50% compact records and included two queries that match the entire collection. The broad Boolean query exercises the second pass. A large writable tail can materially slow searches, especially when terms occur often. Check `pending_documents` and compare both phases when measuring a live deployment.

These measurements exclude HTTP, external models, cold-cache load, parallel clients and simultaneous crawling. Matching a small query suite is a regression check. Search relevance and capacity at a billion documents still need separate evaluation. A search currently probes each segment's dictionary. Segment count, common terms, stale slots and the writable tail can dominate latency as the corpus grows.

## Implementation

[Codec](../src/posting.rs) · [Term directory](../src/lexicon.rs) · [Segments and scoring](../src/packed.rs) · [Boolean and phrase matching](../src/matcher.rs) · [Unicode normalization](../src/tokenize.rs) · [Schema](../src/packed.sql)
