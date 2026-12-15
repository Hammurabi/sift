# How many pages will fit?

SIFT works in decimal bytes for drive budgets. One TB is 1,000,000,000,000 bytes. A MiB is 1,048,576 bytes. The budget persists in the directory. It does not allocate the whole disk up front.

| Operating budget | Main file cap, before page rounding | Admission begins comparing replacements near | Bytes per page at that threshold for 1.5 billion pages |
| ---: | ---: | ---: | ---: |
| 1 TB | 700 GB | 658 GB | 439 |
| 2 TB | 1,400 GB | 1,316 GB | 877 |

The last column gives the maximum average cost that the page target would allow. It assumes every byte in the main file goes toward that many documents. A crawl queue, blocked URLs, metadata, index structures and fragmentation consume part of the same allocation. At 1,200 bytes per page, 1.5 billion pages would use 1.8 TB before the operating reserve. That estimate cannot fit the default policy on a 2 TB drive.

## Measured on SIFT 0.12

On [20,955 whole pages](release12.md#whole-pages), the full positional index tables alone used **2,748 bytes per page**. Keeping the positions while shortening the display text brought the complete live database to **3,246 bytes per page**. At the same average, 1.5 billion pages would need approximately 4.87 TB before additional operating space.

Impact at a 512-byte target used about 716 live bytes per page and retained 41 of the 100 reference top-ten URLs. [Adding packed E5 vectors](release12.md#packed-vectors) brought the live footprint to about 784 bytes per page, leaving roughly 93 bytes per page below the 2 TB replacement threshold. This arithmetic assumes the same data mix. It excludes a large live frontier and any growth in link data, vocabulary or fragmentation. Short normalized passages use different URLs and represent much less text per record.

## Measured on SIFT 0.10

On [20,955 pages](storage10.md), the default writer used 4,054 live bytes per page. Lossless token compression used 3,939. The 640-byte discovery target produced 757 live bytes per page. Discovery retained 31 of 100 baseline hits in the top tens. Its smaller footprint depends on sparse positional coverage.

Dividing the 2 TB replacement threshold by the measured discovery mean gives 1.74 billion pages on paper. This extrapolation assumes a constant average across vastly more domains, negligible frontier overhead and no growth in metadata. It does not establish capacity on a full drive. Measure a representative live collection before provisioning.

## Measured on SIFT 0.9

The [0.9 replay](live.md#larger-collections) used 84,914,176 live bytes for 20,955 web pages, about **4,052 bytes per page** with default settings. Of those, 57,581,568 bytes belonged to index tables. The 120,000 generated pages needed 99,594,240 live bytes, about 830 each. Use the web figure for planning a similar crawl. A small generated vocabulary is much easier to compress.

The [retention test](live.md#space-versus-supporting-text) measured 3,439 bytes per page with shared URL prefixes and a 256-byte display target. Even with zero display data, the measured index tables alone consume **2,748 bytes per page**, over three times the 877-byte target. Those tables also contain fixed overhead. Retest as vocabulary and host coverage change.

## Measured on SIFT 0.8

Both the [paired comparison](https://github.com/Hammurabi/sift/actions/runs/49434714172) and [larger replay](https://github.com/Hammurabi/sift/actions/runs/49433595378) used fresh stores. The latter used the first 0.8 build with the same disk format. Sizes are SQLite live page counts after packing. The web prefix and complete object share input, so these two observations are correlated.

| Packed corpus | Index bytes | Live database bytes | Index B/page | Live B/page |
| --- | ---: | ---: | ---: | ---: |
| Templates, 4,096 | 163,840 | 2,416,640 | 40 | 590 |
| Web, 4,906 | 13,131,776 | 19,648,512 | 2,677 | 4,005 |
| Generated, 10,000 | 1,986,560 | 8,306,688 | 199 | 831 |
| Web, 20,955 | 57,524,224 | 84,832,256 | 2,745 | 4,048 |
| Generated, 120,000 | 23,666,688 | 99,557,376 | 197 | 830 |

The complete web object averaged **4,048 live bytes per page**. At the same average, 1,316 GB would hold around **325 million pages** before replacement pressure. This division assumes no extra queue or graph growth and an unchanged mix of languages, duplicates, term frequencies and retention tiers. The sample is too small to treat that as a capacity guarantee.

The 120,000 generated pages cost about 830 bytes each. The web sample's positional index alone used 2,745 bytes per page. Even deleting all snippets would leave that sample above the 877-byte target. The gap calls for different indexing or coverage tradeoffs. See [measurements and limitations](performance.md).

## Measured on SIFT 0.7

The [one-CPU comparison](https://github.com/Hammurabi/sift/actions/runs/49423718142) imported a prefix of the same November 2026 WET object as the [larger consolidation run](https://github.com/Hammurabi/sift/actions/runs/49423718090). Each store used automatic tier selection for web pages. The measurements are after explicit packing.

| Packed corpus | Index bytes | Live database bytes | Index B/page | Live B/page |
| --- | ---: | ---: | ---: | ---: |
| Web, 4,906 | 13,107,200 | 19,836,928 | 2,672 | 4,043 |
| Web, 20,955 | 57,356,288 | 85,766,144 | 2,737 | 4,093 |
| Generated, 120,000 | 23,273,472 | 99,135,488 | 194 | 826 |
| Templates, 4,096 | 167,936 | 2,813,952 | 41 | 687 |
| Generated, 10,000 | 1,953,792 | 8,265,728 | 195 | 827 |

The complete object averaged **4,093 live bytes per web page**, up from 4,043 in its prefix. Sharing does not guarantee falling average size. Compared with the 0.6 full-object measurement below, 0.7 used 1.54% fewer live bytes and 0.56% fewer index bytes. The web index alone averaged 2,737 bytes per page.

At that measured cost, 1,316 GB divided by 4,092.87 bytes gives **about 322 million pages** before allowing for a populated frontier, vectors or churn. This calculation assumes constant cost per page. Reaching 1.5 billion pages at the same threshold would require another **78.6% reduction**. The generated set is short and repetitive, and half of its documents use compact display copies. Its 826 bytes per page do not establish the same capacity for the web.

These byte counts include the live pages of the main database. A production installation also needs room for its queue, sidecars, model data, deletions and compaction. A single archive object is a small, order-dependent sample. Measure more than one slice of your intended corpus.

## Measured on SIFT 0.6

The [one-CPU comparison](https://github.com/Hammurabi/sift/actions/runs/49291326558) and [larger consolidation test](https://github.com/Hammurabi/sift/actions/runs/49291530595) read the same November 2026 archive object with `--seed pilot-a`. The smaller sample is a prefix of the larger one. Both use automatic tier selection.

| Packed corpus | Index bytes | Live database bytes | Live bytes / document |
| --- | ---: | ---: | ---: |
| First 4,906 retained web documents | 13,283,328 | 20,217,856 | 4,121 |
| Complete object, 20,955 retained web documents | 57,679,872 | 87,109,632 | 4,157 |
| 120,000 generated documents | 23,728,128 | 103,145,472 | 860 |

The full object produced 2,321 full and 18,634 passage records. Its searchable index alone cost about **2,753 bytes per page**. The other live database pages added another 1,404 bytes per document. Average size grew slightly between the two web samples. For 1.5 billion documents on 2 TB, the whole store would need to cut the measured bytes per document by **about 79%** under the current admission policy. Even 1 billion would allow only 1,316 bytes per document. The generated corpus contains short, repetitive records and uses the compact tier for half of them.

These are measurements from specific stores with no model vectors or populated crawl frontier. Term distributions, stored excerpts, vocabulary growth and churn change the footprint. Use the [benchmark procedure](index.md#reproduce-the-measurements) on representative input.

## Earlier reference point on SIFT 0.1

The [bounded archive check](https://github.com/Hammurabi/sift/actions/runs/49239740582) used seed `pilot-a` and a fresh store. SIFT submitted the first 1,000 eligible records of one WET object and retained 988 after deduplication. The object was `CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz`.

| Measurement | Result |
| --- | ---: |
| Full / passage / compact | 206 / 782 / 0 |
| Vectors / queued URLs | 0 / 0 |
| Live database bytes | 5,472,256 |
| Files including SQLite sidecars | 5,505,024 |
| Total bytes per retained document | 5,572 |

This is a small, order-dependent sample with fixed schema overhead and a young vocabulary. The observed average was over six times the 877-byte target. Before pursuing a billion-page deployment, repeat on multiple segments and test any proposed compression change against query recall and retained evidence.

## Does size per page fall with scale?

The [0.1 release experiment](https://github.com/Hammurabi/sift/actions/runs/49242274197) started with the same WET object, tested prefixes and added two more files for a total of 50,000 eligible records. The first four rows use automatic retention. The fifth uses the same final inputs with forced compact retention. No duplicates enter the denominator twice.

| Retention | Documents | Live B/doc | Files B/doc | FTS tables B/doc | Compressed display B/doc |
| --- | ---: | ---: | ---: | ---: | ---: |
| Automatic | 988 | 5,539 | 5,572 | 4,166 | 712 |
| Automatic | 9,810 | 5,588 | 5,693 | 4,279 | 720 |
| Automatic | 20,955 | 5,482 | 5,515 | 4,169 | 727 |
| Automatic | 48,780 | 5,534 | 5,547 | 4,220 | 728 |
| Compact | 48,780 | 4,859 | 4,874 | 4,220 | 179 |

Live bytes exclude free SQLite pages. Files include SQLite sidecars after checkpointing. FTS tables and compressed display text are components of live bytes. No vectors or live crawl jobs were present. Variation in page length and language can obscure the benefits of sharing a vocabulary. Allocated bytes per page stayed close to 5.5 kB for automatic retention. Compact excerpts alone reduced live bytes by about 12%. The identical FTS allocation explains why further shrinking snippets has limited returns.

SIFT 0.2 uses a [different field layout](ranking.md#compression-without-dropping-phrase-search) on fresh stores and adds per-page signals, graph state and a change signature. Measure a fresh store when comparing versions. The old figures above are a baseline.

## Measure your corpus

1. Choose a fresh directory on the intended drive. Set a filesystem quota or use a dedicated volume if the physical ceiling is mandatory. Keep any user-supplied source files, logs and backups outside the store. Account for those files separately if they share a disk.
2. Set the operating budget at or below the available capacity. Account for existing files and filesystem overhead. Run `init`, then collect `stats` for the empty store.
3. Populate the expected crawl queue and suppression list. Record the new `database_used_bytes` as fixed overhead. Include the actual queue size you expect to maintain.
4. Import a sample that covers languages, domains, page lengths and duplicate rates. Use the same model settings and tier mix as the planned service. Start with 10,000 records, then repeat at 100,000 and a million if practical.
5. Stop writers and record `stats` before and after `pack`. Run `check`. Repeat after several rounds of normal replacements, deletes and refreshes. Keep the worst observed byte cost when planning.
6. Separately measure peak total directory size and remaining disk space under concurrent reads and writes. A stalled reader may keep old WAL frames alive. Retain additional headroom if peak usage grows during churn.

```sh
sift --dir ./pilot init --budget-bytes 1000000000000
sift --dir ./pilot stats
sift --dir ./pilot import representative.jsonl.gz --limit 100000
sift --dir ./pilot stats
sift --dir ./pilot pack
sift --dir ./pilot check
sift --dir ./pilot stats
```

Use the retained `documents` count after deduplication. Let `B` be the budget, `F` the measured fixed overhead and `C` the observed incremental bytes per retained document.

```text
C = (database_used_bytes - F) / documents
approximate pages before replacement pressure = floor((0.70 × 0.94 × B - F) / C)
```

This estimate changes with corpus composition, free pages, growth of the dictionary and the number of vector keys. `database_used_bytes` omits unused database pages. `bytes` counts allocated file lengths including SQLite sidecars. A filesystem quota applies to the actual allocated storage. Watch all three measurements.

## Throughput and quality

The built-in benchmark measures warm serial top-ten retrieval. To qualify a deployment, test cold queries, several simultaneous clients and concurrent ingestion. Track p50, p95 and p99 latency together with hit quality. Compare exact phrases, operator-heavy queries, rare terms, frequent terms, multilingual terms and empty results. Evaluate hybrid recall against a lexical baseline with judged queries. A 32-byte binary code alone says nothing about ranking quality.

For the crawler track pages actually indexed per second, changes per transferred byte, jobs deferred by robots or rate limits, and unique origins covered. A 1 Gbit/s link carries at most 125,000,000 bytes per second before overhead. At 2,500 fetches per second that leaves 50,000 bytes per fetch including headers, robots, retries and other traffic. Slower origins and politeness gates further reduce useful throughput.
