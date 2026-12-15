# Packed positional index

SIFT 0.8 moves searchable terms and their positions from a writable FTS5 index into small immutable segments. The engine stores both forms inside `sift.sqlite3`. A search sees one committed generation, including pages that arrived seconds ago.

## Packing an existing directory

Stop automatic collection and any other writers. Back up the complete directory while it is closed. Use a 0.8 binary for every process that opens the upgraded store.

```sh
sift --dir ./sift-data stats
sift --dir ./sift-data pack
sift --dir ./sift-data check
sift --dir ./sift-data stats
```

The first write upgrades the schema to version 5. Read-only search also recognizes versions 1–4. A 0.7 segment stays readable without a rewrite. A 0.6 segment can be read in place. A manual pack upgrades segments that predate the 0.7 cost table. Already-sealed 0.7 runs acquire the new encoding when normal compaction replaces them. The `stats` command reports the number still awaiting conversion in `index.legacy_segments`. Display blobs and host fields on old, unchanged rows keep their original encoding. To downgrade, restore the pre-upgrade backup. Earlier binaries cannot decode the new postings.

`pack` takes the automatic collection lock. It records the highest pending ID, seals through that point, reclaims deleted slots and joins eligible adjacent runs. Its report includes `sealed`, `rewrites`, `before`, `after` and `elapsed_ms`. It needs temporary space for each replacement and its journal. If space runs short, release long-running readers, free disk space and rerun the command. Committed work survives interruption. One pending slice may scan the remaining FTS vocabulary, so allow time for large legacy migrations.

New stores pack automatically. A committed batch can trigger a rollover at **16,384 pending documents** or an estimated **32 MiB** of staging data. Timed maintenance can seal at **4,096 pending documents** and does at most one compaction per invocation. Small stores remain searchable in FTS5 until a threshold or explicit pack. Run `maintain` for routine work and `pack` to consolidate a finished import.

## What happens to a posting

1. Read the actual token, document, field and offset from FTS5. Preserve body positions even for pages whose display copy retains only 240 bytes.
2. Start with local ordinals in ascending document ID order. A candidate permutation can then change interior ordinals. A segment holds at most 65,536 slots and 4,194,304 tokens. Long-key inputs and available page space can reduce the batch. Encode document ID deltas separately from token counts and compress the map with Zstandard.
3. Convert increasing integers to gaps. Store the first value directly and subsequent values as `current - previous - 1`. Consecutive values give zero. Fit independent codes for document gaps, body positions and metadata positions.
4. Factor out a common field mask and implicit unit frequency where possible. A word occurring once in the entire segment has a short form. Other counts use Elias gamma codes when needed.
5. Group sorted keys by shared UTF-8 byte prefix. Each independent page holds posting payloads, suffixes and descriptors. Keep Zstandard compression when it saves more than the size threshold. The previous page's compression ratio helps choose the next page size for SQLite's overflow layout. Large posting lists can occupy their own page.
6. Compare per-document position totals with FTS5's column lengths, publish the segment and remove the old postings in the same transaction. A failure rolls back that segment. Readers can finish using the prior snapshot.

The integer encoder prices competing codes exactly. For a gap with bit length `l`, a split at `k` costs `k + 1` bits if `l <= k`, or `2*l - k` otherwise. A single sweep over a histogram finds the least expensive split and compares it with a fixed-width representation. Dense sequences can need **zero gap bits**. Headers and term data still take space. This is lossless and uses no trained model.

## Inside 0.8

The [release measurements](performance.md) report results for the whole engine and the individual stages. See [running SIFT](operations.md) for RAM and write settings.

### Scoring without reading every metadata row

For a lexical candidate, let `b` be its nonnegative BM25 score. The full multiplier is `1 + 0.08 × quality + 0.04 × freshness + 0.03 × SEO + 0.05 × PageRank`. Each signal is in [0,1].

A one-byte cache entry reserves zero for an unknown document. The other 255 codes partition [1,1.20] into intervals. The lower bound falls as the cache ages. With elapsed seconds `d` and `T = 30 days` in seconds, the largest possible freshness loss is `0.04 × d / (T + d)`. The upper endpoint stays valid. Timestamp, quality or rank changes invalidate the generation. The cache also expires after six hours or a clock reversal.

Multiply the endpoints by `b`. If a candidate's upper endpoint is strictly below the kth largest lower endpoint, at least k other records beat it. Keep equality for the document-ID tiebreaker and round the bounds outward. The requested prefix accounts for pagination and the exploration or reranking window. Survivors get their original full-precision scores. The API still reports the entire candidate window. Hybrid fusion uses exhaustive scoring. Cache misses use the complete interval. Flat scores can require all 1,101 lookups.

### Skip integer decoding

Long lists can separate document IDs and frequencies from field offsets. The compressed dictionary page still has to be read and verified. Only phrase, position and integrity operations need the position stream on a split list. Small lists retain the compact single-stream option.

For a fixed term, write weighted frequency as `t`, document length as `L` and mean corpus length as `A`. Up to the positive IDF factor the score is

```text
2.2 / (1 + 0.3/t + 0.9 × L/(t × A))
```

Each document contributes a line with intercept `0.3/t` and slope `0.9 × L/t`, evaluated at `1/A`. The lower envelope represents the best possible term score. During packing the writer compares intersections with integer cross-products. The reader evaluates the envelope at the current mean, inflates the bound to allow for floating-point rounding and skips uncompetitive 512-ordinal blocks before decoding their integer streams. Eligible single-term and flat Boolean queries can use this path. Shared virtual postings and unsupported plans retain the exact general path. The earlier 128-document scorer still handles other eligible lists.

### Segment directory and document order

A query on four or more clean segments can populate a bounded, per-reader dictionary in RAM. Each word maps to a sorted list of segment ordinals or a dense bit mask. An empty set records a miss. Cold lookups still pay for discovery. The reader publishes a mask only after a complete scan. A segment change invalidates that store's layout. Boolean queries visit the union of the relevant segments to preserve global term statistics even for AND.

The packer treats each observed pair of neighboring tokens as a nonzero entry in a sparse document × left token × right token tensor. Four minimum hashes summarize each row. Sorting by these sketches proposes a document order with similar passages nearby. The two endpoint IDs remain fixed. A signed ID map preserves public IDs, deletion ranges and phrase offsets. SIFT tests a candidate only when adjacency improves and RAM permits. It compares compressed dictionary pages plus map bytes before publishing the winner. The losing trial never reaches SQLite.

### Short display columns

A title recoverable from the retained passage can use a checked reconstruction code. For other related short records, the writer can group four to eight nearby rows from the same transaction. The ID, length, title and text columns share one compressed payload. The writer requires a 25% estimated saving including references and a page overhead allowance. Deleting a member replaces only its small display group. Position data continues to cover the full indexed body in all retention tiers.

## What changed in 0.7

**Integer codes.** In addition to fixed and split codes, the encoder evaluates Rice codes for skewed gaps and combinatorial ranks for dense membership. For a block of 32 possible ordinals with `k` holes, there are `C(32,k)` distinct patterns. The encoder stores the count and the rank of the actual pattern using a small table of binomial coefficients. It prices headers and selects an extension only when the result saves at least a byte. This changes neither position precision nor field weights.

**Shared passages.** The packer reconstructs body token ordinals from the inverted lists in memory. It finds content-defined boundaries after 32–256 tokens. The hash groups candidates, then a full token comparison establishes equality. A passage must recur at least three times across two or more documents to qualify. SIFT represents a repeated passage by virtual postings and a compressed set of document and start-offset pairs. A real document ID never owns the shared copy. Deleting the first page leaves the other placements intact.

The writer stages at most 32 MiB of encoded term records for this decision. It streams oversized runs directly. This limit applies to the staging tape only. Token arrays, candidate edits, compressed page trials, dictionaries and SQLite caches also consume memory. The writer compares complete compressed page streams, placement bytes and an overhead allowance before selecting sharing. A corpus with many duplicate passages can still be smaller using ordinary positional lists. The real document frequency stays in the term directory in either representation.

Phrase matching restores absolute positions before comparing offsets, including across passage boundaries. A keyword query can distribute frequencies directly to real documents without materializing positions. For dense overlaps SIFT accumulates by local document ordinal. Dense one-term searches with metadata filters can scan each document range once and intersect sorted IDs. Sparse matches keep individual row lookups. All queries reapply deletions.

**Metadata and display copies.** New rows can refer to the host already contained in the canonical URL. Short display copies compete against the original Zstandard frame using title or URL prefix reuse, raw bytes, compressed suffixes and range asymmetric numeral systems (rANS). The extra header and checksum must fit inside the old byte count. The long-text path still uses Zstandard. No external model or shared dictionary file is needed.

**Routing.** Eligible segments store checksummed slices of a blocked Bloom filter. SIFT groups the same slice across segments so a range lookup can rule out absent words before visiting individual dictionaries. Filters are optional and skipped on small or poorly amortized segments. Queries start using them at four segments. A missing or invalid filter falls back to an exact lookup. A possible match always goes through the term dictionary. Prefix queries still visit the corresponding dictionary range. Segments published before the four-segment threshold can acquire filters when they are rewritten.

**Block-max scoring.** Fully packed stores without retired slots use a specialized scorer for flat AND or OR queries of 2–16 ordinary terms. It calculates global document frequencies, partitions the ordinal space into 128-document windows and builds an optimistic BM25 bound from the maximum frequency per term and the shortest document in the window. The threshold can rise only after a filter-qualified result enters the heap. A strict comparison plus floating-point slack preserves ties. The disjunction path also tests which terms are necessary to beat the cutoff. This skips scoring work after the frequency lists are read. At the buffer limit the engine streams a second pass. Mixed stores, phrases, exclusions and nested expressions retain the general evaluator.

## Retrieval and updates

- Exact terms use a frequency decoder that skips fixed-width position bits where possible. Phrases retain ordered offsets and cannot cross a field boundary. Prefixes expand within the requested range. Boolean intersections use bitsets and population counts over local document IDs.
- Clean segments supply corpus counts directly from the directory. A miss skips the ID map. The per-thread memory plan budgets immutable maps and dictionary pages separately. Cache keys depend on the stored bytes.
- A fully sealed, deletion-free one-term search can select the highest BM25 scores before multiplying by the common positive inverse document frequency. Other searches combine evidence across the writable tail and all segments. When the scoring buffer fills, SIFT repeats the matching pass with final global statistics. Broad queries still have to read matching postings.
- Updates retire old IDs. A deletion immediately masks the old slot for search and suggestions. Compaction drops the obsolete bytes from live index pages. Normal maintenance prioritizes runs with at least one eighth of slots retired. It also favors small neighboring runs within a 3-to-1 size ratio. Explicit packing can combine more unequal neighbors within document, token and byte limits.
- The integrity check validates directory totals, ID coverage, per-page and map checksums, posting order, field offsets and live token counts. Checksums detect damaged data. Recovery requires a good backup.

The Common Crawl seed path streams WET over HTTP. Sealing removes the corresponding writable postings. Local file imports follow the [explicit cleanup rules](operations.md#streaming-and-cleanup). Display text follows the selected retention tier. Searchable terms can reveal content beyond a snippet. Redact sensitive material before importing it.

## Reproduce the measurements

See the [current measurement guide](performance.md) for releases since 0.7.

### Earlier 0.7 measurements

The [0.7 comparison](https://github.com/Hammurabi/sift/actions/runs/49423718142) builds [0.6](https://github.com/Hammurabi/sift/tree/68506cf8829e1bf5d883a11da123876d49ff1000) and the candidate with the same Rust toolchain. The two processes build separate stores. For the web sample a single HTTPS response feeds both standard input pipes in 64 KiB blocks. The benchmark never writes the archive to disk. The harness checks the same ordered document IDs, URLs and content digests, then verifies candidate counts and top result URLs, titles and snippets. It alternates the two executables across four rounds of 200 serial searches per phase and pins the process to one logical CPU on Linux.

| Packed corpus | Build | Index bytes | Live database bytes | Searches/s | p95 | Pack time |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Generated, 10,000 | 0.6 | 1,949,696 | 8,564,736 | 1,415 | 1.63 ms | 0.36 s |
| Generated, 10,000 | 0.7 | 1,953,792 | 8,265,728 | 1,405 | 1.63 ms | 0.37 s |
| Templates, 4,096 | 0.6 | 159,744 | 2,994,176 | 986 | 2.04 ms | 0.44 s |
| Templates, 4,096 | 0.7 | 167,936 | 2,813,952 | 1,058 | 1.76 ms | 0.51 s |
| Web, 4,906 | 0.6 | 13,283,328 | 20,217,856 | 1,631 | 1.06 ms | 2.00 s |
| Web, 4,906 | 0.7 | 13,107,200 | 19,836,928 | 1,523 | 1.14 ms | 2.20 s |

All 28 queries matched on candidate count and ordered top-ten URL, title and snippet in both phases. Each timing is the median of four rounds, except for pack time, which measures one consolidation. Live bytes count SQLite pages in use. Index bytes include the writable FTS5 structures, packed tables and their SQLite indexes. Free pages, the write-ahead log and other files can raise actual disk use. The stores had no vectors or populated frontier.

The web prefix retained 4,906 of 5,000 eligible records. SIFT shared 347 passages across 1,875 placements. The placement table used 5,877 payload bytes and represented 138,941 repeated token positions. The index shrank 1.33% and the live database shrank 1.88%. Packing took 0.20 seconds longer. Packed web throughput fell 6.6%. A [second run](https://github.com/Hammurabi/sift/actions/runs/49423323563) with the same engine code measured a 7.5% drop and identical byte counts. The two hosted jobs had different absolute timings. Timing ratios compare the two executables within each run.

The regular template fixture already compresses well as a stream of positional gaps. SIFT rejected sharing on both synthetic workloads. Extra tables raised index allocation by 8,192 bytes on templates and 4,096 bytes on the generated fixture. Savings in document storage outweighed that cost. The complete live stores shrank 6.02% and 3.49% respectively.

#### Searches per second before and after explicit packing

| Corpus | 0.6 before pack | 0.7 before pack | 0.6 after pack | 0.7 after pack |
| --- | ---: | ---: | ---: | ---: |
| Generated | 637 | 651 | 1,415 | 1,405 |
| Templates | 308 | 307 | 986 | 1,058 |
| Web | 817 | 793 | 1,631 | 1,523 |

Automatic packing had not triggered on these smaller inputs. Larger stores below exercise a mixture of writable and packed data. These are warm, single-client lexical searches with ranking and snippets. They exclude HTTP caching, model calls and concurrent crawling.

#### Isolated operations

The [Linux diagnostics](https://github.com/Hammurabi/sift/actions/runs/49424165298) break down three operations on synthetic inputs.

- **Dense integers**. A single term occurs at offset zero in all but one document out of every 128. Its 65,024 postings took 711 bytes with the adaptive codec and 8,135 with the legacy codec. Less regular lists saved between 0 and 2.2% in the same diagnostic.
- **Routing**. Of the 127 irrelevant segments per test query, the Bloom filters excluded 90.64% over 1,024 lookups. The filter data occupied 172,032 bytes across 128 segments. The test also checked every required segment.
- **Display text**. The 128 short samples used 13,363 bytes with the adaptive encoder and 16,088 with Zstandard. The adaptive path encoded 190,141 and decoded 708,771 records/s. The corresponding Zstandard rates were 327,611 and 924,195 records/s.

These figures isolate favorable and unfavorable patterns. Whole-index costs include the remaining terms, maps, dictionaries and SQLite structures.

With both release binaries available locally, run the offline fixtures and migration checks as follows. The last command streams the same Common Crawl sample into both temporary stores.

```sh
python -I tests/sharing.py ./target/release/sift
python -I benchmarks/test_stream.py
python -I benchmarks/migration.py ./sift-0.6 ./target/release/sift
python -I benchmarks/compare.py ./sift-0.6 ./target/release/sift
python -I benchmarks/compare.py ./sift-0.6 ./target/release/sift --workload wet
```

The [larger run](https://github.com/Hammurabi/sift/actions/runs/49423718090) checks automatic packing and consolidation on a whole web archive object and 120,000 generated documents. It compares the new scorer with the general scorer on a query that forces a second pass, then intentionally damages optional routing data in a disposable fixture.

| Corpus | Pending before pack | Final segments | Mixed searches/s | Packed searches/s | Packed p95 | Live bytes/page |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Generated, 120,000 | 5,312 | 4 | 122 | 333 | 8.24 ms | 826 |
| Web, 20,955 | 8,552 | 6 | 166 | 505 | 2.62 ms | 4,093 |

Each phase ran 100 warm serial top-ten searches on one logical CPU. The mixed phase still had searchable FTS5 records. The packed phase had none. Both corpora returned the same ordered URLs on all ten queries before and after packing. On the generated data, five other queries retained their top 100, including a four-term disjunction that exceeded the scoring buffer. Repeating them with 224 deliberately corrupted filter slices in a temporary store also returned the same results.

The web job streamed a complete November 2026 WET object after three HTTP 503 responses and backoff. Of 21,261 eligible records, 306 were duplicates. The 20,955 retained pages included 2,321 full and 18,634 passage records. SIFT shared 630 passages across 3,039 placements. The 10,021 bytes of placement data represented 201,386 repeated token positions. This web run used no optional routing filters. The generated store used 87,552 bytes of them. No WET files remained.

See [sizing](sizing.md) for the gap to the storage target. The tests measure retrieval on these particular inputs. They do not establish web relevance, useful pages fetched per second, or the behavior of a billion-document collection.

### Running the other workloads

Build the locked release binary and use Python with SQLite support for FTS5 contentless deletion and `dbstat`. The two `--wet` commands access Common Crawl. The other workloads are local. Every run creates a temporary directory.

```sh
cargo build --release --locked
python -I tests/packed.py ./target/release/sift
python -I benchmarks/index.py ./target/release/sift
python -I benchmarks/index.py ./target/release/sift --wet
python -I benchmarks/scale.py ./target/release/sift
python -I benchmarks/scale.py ./target/release/sift --wet
```

### Earlier 0.6 measurements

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

These measurements exclude HTTP, external models, cold-cache load, parallel clients and simultaneous crawling. Matching a small query suite is a regression check. Search relevance and capacity at a billion documents still need separate evaluation. Version 0.6 probed every segment dictionary. Segment count, common terms, stale slots and the writable tail can dominate latency as the corpus grows.

## Implementation

[Score intervals](../src/bounds.rs) · [Impact streams](../src/streams.rs) · [Permutation](../src/ordering.rs) · [Segment directory](../src/segment_directory.rs) · [Display columns](../src/columns.rs) · [Shared passages](../src/sharing.rs) · [Routing](../src/routing.rs) · [Block maxima](../src/pruning.rs) · [Display text](../src/text_codec.rs) · [Codec](../src/posting.rs) · [Term directory](../src/lexicon.rs) · [Segments and scoring](../src/packed.rs) · [Boolean and phrase matching](../src/matcher.rs) · [Unicode normalization](../src/tokenize.rs) · [Schema](../src/packed.sql)
