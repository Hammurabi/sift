# SIFT 0.11

[Comparison across nine engines](comparison11.md) · [WET, graph and replay measurements](measurements-0.11-replay.json) · [Previous release](storage10.md)

The default still indexes every token position. Shorter display fields are possible with any retention setting. The two sparse writers, Balanced and Discovery, can discard searchable positions. Choose one only if the source can be fetched again or incomplete coverage is acceptable.

## Choosing a path

| Change | When it runs | How to check it |
| --- | --- | --- |
| 1. [Automatic capture quality](balanced11.md#automatic-capture-quality) | Live and WET captures with a sparse writer. JSONL quality stays as supplied. | Inspect premium counts and the byte ledger in `stats`. |
| 2. [Verified segment cache](segments11.md) | Read-only queries with a pinned SQLite snapshot | Compare `--no-segment-cache` against the default. |
| 3. [Tighter OR bounds](pruning11.md) | An upper bound proves a competitive page must contain a particular term. | Compare returned IDs and the `bench` bound counters. |
| 4. [Bulk ingestion](#bulk-ingestion) | File size, document limit and RAM permit direct packing. Automatic merge credit depends on write pacing. | Compare `--staged` against the reported `direct_pack` path through final consolidation. |
| 5. [Shorter digest index and shared links](#link-sets-and-document-identity) | New digest indexes and repeated weighted link sets | Compare database sizes, resolved edges and PageRank checksums. |
| 6. [Balanced writer](balanced11.md) | `--balanced` on automatic tiers, with a default soft target of 896 bytes | Measure phrase retention, nDCG and evidence coverage. |
| 7. [AVX2 decoding and scoring](pruning11.md#runtime-dispatch) | Detected at runtime on x86-64. Other CPUs and unsuitable batches use scalar code. | Run the codec benchmark and compare whole-query timings separately. |
| 8. [Crawler scheduling](crawler11.md) | Crawl family history survives restarts. Query demand requires `--learn-misses`. | Check refresh progress, useful captures and avoided renders. |
| 9. [Mapped scoring data](segments11.md#optional-mapped-scoring-file) | Build with `map-segments`, then read with `--mmap-segments`. | Compare file hits and total directory size. |
| 10. [Learned projections](projections11.md) | Optional local fit, 16/32/64-byte vector payloads or adaptive prefixes | Measure held-out neighbor overlap and judged retrieval on your collection. |
| 11. [Research evidence](research11.md) | Set `optimize` in a context or research request. | Inspect query coverage, grouped sources, quotations and token counts. |

### Upgrade safely

Stop writers and readers and back up the closed directory. Use 0.11 for all clients sharing the upgraded store. A writer open, including `init`, migrates the schema to version 8 in a transaction. A read-only search can open earlier supported stores before the migration. Existing packed segments stay in place. A downgrade requires restoring the backup. Keep the original embedding settings when opening a bound vector store.

```sh
sift --dir ./collection init
sift --dir ./collection check
sift --dir ./collection serve
```

The [upgrade test](../tests/release11.py) exercised a packed 0.10 store and a fresh store, checked both digest lookup plans, compared cache and mapping modes, removed a result, repacked, and verified integrity. The old writer rejected the upgraded directory. [Run log](https://github.com/Hammurabi/sift/actions/runs/49467894311/job/152280716265)

## Complete web pages

A [single Common Crawl object](https://github.com/Hammurabi/sift/actions/runs/49467483694/job/152279345969) fed six writers through pipes. Each submitted 21,261 records and retained the same 20,955 identities. The harness checked that no WET file remained. Each store passed `check` after packing. The fan-out shares one CPU and network stream, so the import time cannot compare individual writer speeds.

The table reports live SQLite bytes, final file lengths per page, Linux process output over import and final pack, and median query measurements. Four rounds alternate order. Each round repeats ten warm lexical queries twenty times, including field, negative and phrase queries. This includes result construction in process. It excludes HTTP, vector inference and crawling.

| Policy | B/page | Files B/page | Host MB | Searches/s | p95 µs | Same URLs / 100 | Same strict URLs / 81 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0.10 staged | 4054.0 | 4055.5 | 839.78 | 1,706 | 1128.9 | 100 | 81 |
| 0.11 staged | 4028.4 | 4029.9 | 817.95 | 2,070 | 1113.5 | 100 | 81 |
| 0.11 direct | 4077.4 | 4079.0 | 380.75 | 2,149 | 1159.2 | 100 | 81 |
| 0.10 Discovery | 757.4 | 759.0 | 169.25 | 10,734 | 118.8 | 31 | 18 |
| 0.11 Discovery | 735.9 | 737.5 | 152.41 | 11,107 | 134.4 | 31 | 20 |
| 0.11 Balanced | 1081.5 | 1083.1 | 240.68 | 6,690 | 221.7 | 46 | 26 |

![Whole-page storage and top-ten overlap](suite11-retention.svg)

Overlap compares the top-ten URL sets for each query against staged 0.11 with full postings. Strict search requires supporting text. It had 81 baseline results. All three full-index configurations returned identical ordered lists in both passes. The corpus has no human relevance labels. [The separate judged tests](comparison11.md#ranking) measure ranking quality.

Of 20,955 WET pages, 16,886 reached the 0.8 capture-quality threshold. Only nine Discovery and twelve Balanced pages earned complete premium storage. The writer stops promotion when its measured average exceeds the target. The 3% allocation is a ceiling on estimated bytes, with no guarantee on page counts.

## Bulk ingestion

Automatic direct packing uses a regular file of at least 16 MiB, or 4 MiB with a `.gz` suffix. It checks for a limit of at least 4,096 documents, at least 16 MiB of staging allowance, and 2 MiB of that allowance per concurrent producer. Archive seeding uses the compressed input budget. The continuous WET importer also checks the worker count. CCI discovery, ordinary live updates, and short or unknown-size stdin imports keep their existing paths.

```sh
sift --dir ./library import collection.jsonl
sift --dir ./control --staged import collection.jsonl
sift --dir ./pipe import - --format jsonl --direct-pack < collection.jsonl
```

The direct writer uses an in-memory FTS table and publishes a sealed segment transactionally. A larger batch may produce fewer commits but needs memory for decoding and segment assembly. The CLI batches at most eight times the usual document count and limits pending content to one quarter of its staging allowance, clamped to 1–8 MiB. The archive producer uses its own smaller bound. Test `pack` too, since consolidating segments costs writes.

![Import and consolidation host writes](suite11-writes.svg)

The direct writer reduced process output by **53.5%** against staged 0.11 on the full WET object. It used 1.2% more live bytes and p95 rose from 1.114 to 1.159 ms. These counters include filesystem output charged to the process. Device-level amplification, background work, and SSD endurance vary. See [automatic merge allowances](segments11.md#automatic-merge-allowance).

## Link sets and document identity

Fresh stores use an eight-byte prefix in the duplicate lookup index. They retain the complete 32-byte digest and compare it before deciding equality. Triggers reject identical digests and allow distinct digests sharing a prefix. Upgraded stores continue using their full unique index to avoid a table rewrite.

Each inline graph edge uses a 16-byte destination fingerprint and a one-byte weight. A 512-entry per-thread table remembers recently seen lists of at least four edges. A repeat can use a single 17-byte reference to the whole weighted list. SIFT compares the actual list before sharing it, keeps reference counts in the writer transaction and reclaims the list on the last removal. A first observation normally stays inline. Two copies alone may cost more than two inline lists. The integrity scan compares tag checksums, reference totals and a 128-bit multiset checksum in bounded space.

The [repeated-navigation fixture](../benchmarks/graph11.py) gave 10,000 documents the same twelve destinations. All runs resolved **119,988 edges** and produced identical PageRank checksums after twelve iterations. The payload measure includes inline lists, references and dictionary keys and values. Database totals also include SQLite overhead.

| Writer | Link payload | Live database | Import + pack host writes |
| --- | ---: | ---: | ---: |
| 0.10 staged | 2,039,796 B | 13.47 MB | 68.62 MB |
| 0.11 staged | 172,447 B | 11.32 MB | 61.16 MB |
| 0.11 automatic direct | 172,447 B | 11.34 MB | 33.14 MB |

The fixture deliberately repeats navigation. It does not estimate the frequency of repeated menus on the open web. [Raw run](https://github.com/Hammurabi/sift/actions/runs/49467483694/job/152279346046)

## Choosing a Balanced target

The [second full-object run](https://github.com/Hammurabi/sift/actions/runs/49468065097/job/152281281290) used direct packing on all reduced-coverage stores. Each run gets the same ten queries. The lower target can shorten both the display excerpt and the searchable text. The byte controller reacts to actual live occupancy, so the same policy can make different selections under different batch schedules.

| Policy and target | Live B/page | Files B/page | Searches/s | Same URLs / 100 | Same strict URLs / 81 | Host MB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Discovery 640 | 753.1 | 754.7 | 10,736 | 30 | 20 | 79.17 |
| Balanced 512 | 819.0 | 820.6 | 8,614 | 37 | 13 | 100.87 |
| Balanced 640 | 919.7 | 921.2 | 7,873 | 39 | 24 | 116.59 |
| Balanced 768 | 1024.2 | 1025.8 | 7,143 | 43 | 28 | 132.86 |
| Balanced 896 | 1132.5 | 1134.1 | 6,469 | 48 | 31 | 146.12 |

At 2 decimal TB, 70% reserved for the database and a 94% replacement threshold leave 1.316 TB of live space. Dividing by 1.5 billion gives about 877 bytes per page. Balanced 512 fell below that mark on this object but retained just 13 of 81 baseline URLs under strict evidence. A billion-page deployment would also pay for larger identifiers, link data, churn, frontier state and distribution changes. No billion-page run has been completed.

## Reader checks and regressions

* On the [skewed-term fixture](https://github.com/Hammurabi/sift/actions/runs/49468365192/job/152282274601), 2,048 OR and single-term queries over 20,480 documents returned 43,520 ranked IDs per reader. SIFT 0.10 and the 0.11 default, direct, uncached and mapped variants produced identical ordered IDs. A separate two-query loop recorded three mapped reads and 16,497 RAM hits, confirming both paths ran.
* The [codec run](https://github.com/Hammurabi/sift/actions/runs/49467264431/job/152278660232) measured 0.912 ns per scalar gap against 0.251 ns with AVX2, and 5.213 versus 3.662 ns per score. Those measurements time the kernels alone.
* A [10,000-document test](https://github.com/Hammurabi/sift/actions/runs/49467483694/job/152279346085) on one AMD EPYC 7763 logical CPU used a different mix including structured queries. The median of four rounds fell from **496.2 to 487.2 searches/s**. p95 went from 3.615 to 3.626 ms. Ingest fell from 5,077 to 4,987 documents/s. Live bytes dropped from 10,289,152 to 10,022,912. No top-ten URL changed across the eight queries.
* In the [50,000-document replay](https://github.com/Hammurabi/sift/actions/runs/49467483694/job/152279346122), SIFT served 15,663 internal-ID queries/s versus 14,435 for Lucene and 676 for SQLite FTS5. Lucene had a lower p95, 0.063 versus 0.132 ms. The same twenty queries, 98-token generated bodies and Lucene JAR were used in the [0.10 replay](measurements-replay.json). Different runners make cross-run speedups ambiguous.

## Reproduce

Build 0.10 from `0f16f31b8132fc962c765cfffb4df1162076e29e` in a separate checkout. Set `OLD` and `NEW` to absolute paths to the two locked release binaries. Use a Linux machine with Python 3.12 and GNU time. The WET runs require network access. Neither saves a WET file. Use the [suite instructions](../benchmarks/suite/protocol.md) to build both benchmark readers before running the final command.

```sh
python3 -I tests/release11.py "$NEW" "$OLD"
python3 -I benchmarks/validation11.py --old "$OLD" --new "$NEW" --full-object
python3 -I benchmarks/validation11.py --old "$OLD" --new "$NEW" --full-object --sweep
python3 -I benchmarks/graph11.py "$OLD" "$NEW"
python3 -I .github/check_versions.py "$OLD" "$NEW"
python3 -I benchmarks/suite/parity11.py
```

[Rebuild the two WET charts](../benchmarks/suite/storage11.py) from the checked-in JSON.

```sh
python3 -I benchmarks/suite/storage11.py docs/measurements-0.11-replay.json /tmp/sift-charts
```
