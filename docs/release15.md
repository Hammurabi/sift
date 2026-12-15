# SIFT 0.15 development results

**Layered reproduced all 106 ordinary top-ten lists in order on 20,955 pages.** It also reproduced all ten original strict evidence lists, including one empty list. The compiled index cost 1,738.48 live bytes per page, 56.8% below full positional storage. Of the 606 reference URLs in the larger strict comparison, 590 survived. The compiler reads the source once and makes repeated passes over a private compressed tape. It no longer needs a matching full index during the build.

**Standard** is a smaller starting point for mixed web searches. It uses 7.7% fewer live bytes than 0.14 Wide, improves overlap on the additional queries from 619 to 629 out of 665 and retains all 28 Boolean lists in order. **Micro** reached 826.24 bytes per page and 100/100 on the original queries, with lower agreement on broader searches and fewer verified passages. No measured profile combined a sub-900-byte web index with perfect overlap on every test.

**Tail** is the smallest tested SciFact configuration that matched the full index on clean nDCG@10. **Reversible snapshots** preserve complete bodies at 2,169.45 bytes per page with higher startup cost. The three experiments use different storage contracts.

[Build and search](#compile-once-from-the-source) · [Web replay](#web-retrieval) · [Judged relevance](#relevance-on-scifact) · [Reversible snapshots](#reversible-snapshots) · [Raw measurements](measurements-0.15.json) · [0.14 results](release14.md)

## Web retrieval

The [replay](../benchmarks/web15.py) submitted 21,261 captures from one pinned Common Crawl WET object. After 306 duplicates, every configuration contained the same ordered set of **20,955 pages**, verified by document ID, URL and body digest. The reference keeps complete positional postings with automatic display excerpts. Verbatim retains the full body as well, so its strict results can differ.

![Storage and agreement with the full index on web pages](coverage15.svg)

**What 100/100 means.** For each of ten fixed queries, intersect the first ten distinct result URLs with the full index's first ten. Sum those counts. A URL at rank ten earns the same point as a URL at rank one. The order column requires identical ranked lists. The old 41/100 meant 41 shared URLs across those ten queries. The archive has no human judgments. The [SciFact comparison](#relevance-on-scifact) measures retrieval against labeled papers.

| Configuration | Live B/page | Shared /100 | In order /10 | Strict /81 | Extra /665 | Strict extra /606 | Boolean /280 | In order /28 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Positional | 4028.56 | 100 | 10 | 81 | 665 | 606 | 280 | 28 |
| Verbatim | 6602.66 | 100 | 10 | 79 | 665 | 551 | 280 | 28 |
| Impact 512 | 715.60 | 41 | 0 | 26 | 278 | 216 | 95 | 0 |
| 0.13 masks | 810.60 | 93 | 8 | 26 | 544 | 216 | 139 | 6 |
| 0.14 Phrases | 1158.33 | 100 | 10 | 79 | 591 | 503 | 268 | 26 |
| 0.14 Wide | 1227.92 | 100 | 10 | 79 | 619 | 528 | 280 | 28 |
| 0.15 Micro | 826.24 | 100 | 10 | 46 | 587 | 321 | 267 | 26 |
| 0.15 Lean | 1004.50 | 100 | 10 | 72 | 629 | 464 | 280 | 28 |
| 0.15 Standard | 1133.71 | 100 | 10 | 79 | 629 | 543 | 280 | 28 |
| 0.15 Wide | 1390.55 | 100 | 10 | 79 | 631 | 562 | 280 | 28 |
| 0.15 Deep | 1558.06 | 100 | 10 | 78 | 650 | 549 | 280 | 28 |
| 0.15 Layered | 1738.48 | 100 | 10 | 81 | 665 | 590 | 280 | 28 |

The separate 68 queries yield 665 reference URLs. The 28 additional Boolean queries yield 280. Strict mode admits only retained, verified body evidence, leaving 81 and 606 reference hits for the original and additional sets. The query strings and per-family totals are in the [raw report](measurements-0.15.json). These are repeated diagnostic probes. None go into the compiler. Micro, Deep and Layered were added after earlier runs, so results on this archive are exploratory.

### Where the extra queries differ

| Configuration | Singles /400 | Disjunctions /80 | Structured /80 | Multilingual /105 | Strict multilingual /86 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 0.14 Wide | 400 | 80 | 69 | 70 | 44 |
| 0.15 Micro | 395 | 67 | 63 | 62 | 19 |
| 0.15 Lean | 400 | 80 | 71 | 78 | 36 |
| 0.15 Standard | 400 | 80 | 71 | 78 | 57 |
| 0.15 Wide | 400 | 80 | 71 | 80 | 72 |
| 0.15 Deep | 400 | 80 | 80 | 90 | 70 |
| 0.15 Layered | 400 | 80 | 80 | 105 | 81 |

The larger configurations spend more on separate capabilities. Deep reached all 80 structured hits and 90/105 multilingual hits. Its new phrase selector picked up the missing `"new york"` reference and the tenth `science OR research` result. In the same run, one `news` and two `computer` citations dropped out. Layered was introduced after observing that tradeoff. Layered recovered those three citations, retained both new ones and matched all 105 multilingual URLs in order. Its 16 remaining strict misses split across two disjunction hits, nine structured hits and five multilingual hits. The two settings differ in interval selection, script vocabulary and byte allowances. Their comparison does not isolate a single change.

<details>
<summary>Verified body quotations by original query</summary>

| Strict overlap | 0.14 Wide | 0.15 Micro | 0.15 Lean | 0.15 Standard | 0.15 Wide | 0.15 Deep | 0.15 Layered | Reference |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `news` | 10 | 5 | 10 | 10 | 10 | 9 | 10 | 10 |
| `information` | 10 | 3 | 10 | 10 | 10 | 10 | 10 | 10 |
| `travel` | 10 | 7 | 10 | 10 | 10 | 10 | 10 | 10 |
| `computer` | 10 | 3 | 8 | 10 | 10 | 8 | 10 | 10 |
| `contact` | 10 | 10 | 10 | 10 | 10 | 10 | 10 | 10 |
| `design` | 10 | 7 | 9 | 10 | 10 | 10 | 10 | 10 |
| `"new york"` | 0 | 0 | 0 | 0 | 0 | 1 | 1 | 1 |
| `science OR research` | 9 | 3 | 5 | 9 | 9 | 10 | 10 | 10 |
| `intitle:home` | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| `data -policy` | 10 | 8 | 10 | 10 | 10 | 10 | 10 | 10 |

</details>

### Storage and build resources

| Build | Live MiB | Directory MiB | Tape MiB | Peak RSS MiB | CPU s | Kernel writes MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Positional | 80.51 | 80.54 | — | 168.2 | 18.30 | 779.77 |
| Verbatim | 131.95 | 131.98 | — | 198.7 | 18.26 | 803.11 |
| 0.15 Micro | 16.51 | 16.54 | 64.66 | 300.4 | 30.16 | 230.28 |
| 0.15 Lean | 20.07 | 20.11 | 64.66 | 297.4 | 31.86 | 207.73 |
| 0.15 Standard | 22.66 | 22.69 | 64.66 | 298.5 | 32.23 | 219.48 |
| 0.15 Wide | 27.79 | 27.82 | 64.66 | 350.0 | 32.98 | 229.77 |
| 0.15 Deep | 31.14 | 31.17 | 64.66 | 336.4 | 34.47 | 275.11 |
| 0.15 Layered | 34.74 | 34.77 | 64.66 | 336.3 | 35.56 | 285.97 |

SQLite live bytes count pages in use, including indexes, metadata and the supplement. Directory bytes also include free space and auxiliary files present at inspection. The tape column reports the private SQLite file's logical size after compilation. It is separate from the published directory. It excludes other temporary files, staging and any vacuum work. CPU time and maximum resident memory come from GNU time. Kernel writes are output blocks multiplied by 512. The measurements do not establish physical SSD writes, peak temporary storage or independent throughput. The controls include packing as a separate step, and all importers shared a logical CPU and the same incoming stream.

| Compiler | Main terms | Tail terms | Phrases | Field keys | Passages | Payload MiB | Vacuum saved MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0.15 Micro | 4096 | 0 | 922 | 128 | 0 | 4.43 | 0.88 |
| 0.15 Lean | 8192 | 0 | 968 | 128 | 8726 | 6.18 | — |
| 0.15 Standard | 8192 | 0 | 1036 | 512 | 33285 | 8.38 | — |
| 0.15 Wide | 16384 | 0 | 3833 | 512 | 61160 | 12.92 | — |
| 0.15 Deep | 8192 | 57343 | 13216 | 4096 | 72561 | 17.75 | 1.59 |
| 0.15 Layered | 8192 | 188415 | 13216 | 4096 | 61221 | 21.47 | 1.60 |

On a deliberately clustered synthetic fixture with 32,768 slots, the [pruning tests](blocks15.md) decoded 12 of 64 tiled operand payloads, skipping 81.25%. Both AND and OR produced the same IDs and floating-point scores as exhaustive evaluation at depths 10 and 1,101. The columns used 11,830 bytes compared with 11,355 unsplit. This is a demonstration of safe pruning under favorable data placement. Real latency depends on the query and collection.

## Relevance on SciFact

**The tail profile matched the full index's clean nDCG@10, recall@100, MRR@100 and success@10 with 48.0% fewer live bytes per paper.** It pooled 31,377 additional keys and 52,271 exact postings in 332,576 charged bytes. The paired mean clean nDCG@10 difference was zero with a bootstrap interval of [0, 0]. This is agreement on judged metrics. It does not imply identical result lists, complete coverage of the vocabulary or identical behavior on arbitrary queries.

![Judged retrieval on SciFact](scifact15.svg)

| Configuration | Live B/doc | Clean nDCG@10 | Typo nDCG@10 | Clean recall@100 | Typo recall@100 | Clean p95 ms | Typo p95 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| full | 1654.84 | 0.6724 | 0.6349 | 0.8792 | 0.8781 | 7.69 | 7.68 |
| impact256 | 538.97 | 0.5072 | 0.4669 | 0.7931 | 0.7481 | 32.25 | 32.30 |
| wide14 | 1430.40 | 0.6060 | 0.5273 | 0.8542 | 0.8248 | 34.48 | 33.00 |
| compiled15 | 1262.07 | 0.6308 | 0.5988 | 0.8526 | 0.8581 | 33.33 | 33.26 |
| expanded15 | 1262.07 | 0.6329 | 0.6249 | 0.8709 | 0.8692 | 51.71 | 54.03 |
| tail15 | 859.82 | 0.6724 | 0.6317 | 0.8792 | 0.8781 | 32.51 | 32.99 |

The [SciFact protocol](judged15.md) keeps 5,183 documents, 300 test claims and 339 positive judgments. It converts each claim to a lexical OR of up to twelve distinct words. Each synthetic typo perturbs one term per query. nDCG@10 rewards relevant papers near the top. Recall@100 counts the fraction of labeled positives found in the first hundred, averaged over queries. Every query contributes, including misses. The process times include executable startup, opening the index and emitting results. They are unsuitable for estimating warm server throughput.

The tail setting is a specialist configuration for word retrieval. It omits supplemental phrase, field and quotation columns and preserves the sparse Impact base. Its 32.51 ms clean p95 was **4.2 times** the full index's 7.69 ms. The full index remains the speed choice here. Tail was designed after observing the first five configurations, so a fresh evaluation corpus is needed before treating this result as a generalization estimate.

```sh
"$S" --dir papers15 --impact --target-page-bytes 256 compile papers.jsonl \
  --terms 8192 --tier auto --tail-terms 57343 --supplement-bytes 12000000 \
  --evidence-bytes 0 --field-terms 0 --phrase-bytes 0
SIFT_CHAMPIONS=1 "$S" --dir papers15 search 'protein OR expression' --lexical
```

Expansion on the **same Standard store** improved typo nDCG@10 by 0.0261 with a 95% paired bootstrap interval of [0.0062, 0.0466]. On clean queries the difference was 0.0021 with an interval of [−0.0056, 0.0100]. Expansion cost additional latency and remains optional. These scores use the supplied relevance labels. Earlier [engine benchmarks](../README.md#search-performance) use different input preparation.

## Compile once from the source

Use a fresh output directory for each build. These examples use a POSIX shell and a release binary.

```sh
cargo build --locked --release --bin sift
S=target/release/sift
"$S" --dir index15 --staged --impact --target-page-bytes 256 --premium-percent 0 \
  compile examples/pages.jsonl --tier auto --terms 8192
"$S" --dir index15 check
SIFT_CHAMPIONS=1 "$S" --dir index15 search 'solar OR wind' --lexical
SIFT_CHAMPIONS=1 SIFT_PROOFS=1 "$S" --dir index15 search 'solar' --lexical --evidence-only
```

For Windows PowerShell, use `target\release\sift.exe`, set `$env:SIFT_CHAMPIONS = "1"` and `$env:SIFT_PROOFS = "1"` before searching, and put the build command on one line. The same reader flags work before `serve`. For WET, replace `examples/pages.jsonl` with `archive.warc.wet.gz --format wet`. A nonseekable stream can use `- --format wet` or `- --format jsonl`. Increase `--limit` explicitly for large streams. Check the returned `stop`, `indexed` and `duplicate` values. The compiler can publish the selected prefix on a requested count limit. It rejects `--discard-wet`.

Use `SIFT_EXPAND=1` together with `SIFT_CHAMPIONS=1` for [optional spelling and alias expansion](language15.md). The default is off. Turning off `SIFT_CHAMPIONS` bypasses the supplement and its additional passages. The base Impact store remains usable. Treat the compiled store as immutable. A change to the visible generation, including a ranking update, can disable the supplement even if the body text is unchanged. Build the next generation in a new directory or use [incremental shards](shards15.md).

### What the compiler keeps

1. The [writer](../src/compile15.rs) reads the external source once. During the normal compact import it records word ordinals, field boundaries, body fingerprints and eligible display text in an anonymous SQLite file. Gaps retain their positions. The tape is read again for frequency counts, posting construction and, when needed, final phrase verification. It closes before publication. No separate full positional store is required.
2. The compiler contracts the sparse document, word and field counts into an integer weight for each selected word and document. A body occurrence contributes 5, a title occurrence 25 and a URL occurrence 2. Original lengths and quality values remain available for scoring. The [vocabulary selector](language15.md) reserves a quarter of candidate slots for script diversity. `--global-vocab` selects by global frequency instead.
3. [Block maxima and bitmap intersections](blocks15.md) prune complete columns for a single term, flat AND or flat OR. Other fully covered Boolean expressions use exact frequencies with the Boolean matcher. A partially covered flat OR may combine complete columns with the compact lists. Other missing operands, filters, prefixes and vector searches can fall back to the base index. Results for that fallback can differ from full postings.
4. A bounded candidate table proposes repeated adjacent pairs and triples. A second count checks actual keys, fields, positions and weights. Every retained column must decode to its input rows. A BLAKE3 tag binds a column to the term, generation and document universe. The reader fetches and verifies the column before skipping tiles. The benchmark counts avoided decoding, with no assumption that the corresponding disk reads disappeared.
5. The compiler selects quotation windows separately. The ordinary setting considers up to 28 highly ranked documents per selected main word. `--deep-evidence` raises that to 80 and considers up to 512 documents for each of the first 4,096 saved phrases. The writer can retain up to four disjoint intervals per document. `--layered-evidence` reserves ordinary word windows before adding deeper candidates as described below. The reader checks the local display and any eligible intervals independently. It never stitches two fragments into a matching phrase. [Evidence rules and offset semantics](api.md) apply. If an exclusion occurs inside an optional OR branch, the verifier can decline a valid quotation because it lacks proof that this branch qualified.

### Capacity and limits

| Option | Default | Scope |
| --- | ---: | --- |
| `--terms` | 8,192 | Main terms nominated, up to 16,384 |
| `--tail-terms` | 0 | Extra infrequent terms, with at most 65,535 main and ordinary tail terms combined |
| `--script-tail` | 0 | Up to 131,072 further non-ASCII alphabetic keys outside those two vocabularies |
| `--field-terms` | 256 | Popular title keys and URL keys per field |
| `--supplement-bytes` | 0 | A zero derives 560 bytes per indexed document, clamped to 256 KiB through 128 MiB |
| `--phrase-bytes` | 750,000 | Maximum allocation for pairs and triples |
| `--evidence-bytes` | 3,145,728 | Maximum compressed quotation payload |
| `--vacuum` | off | Rebuild SQLite pages after writing. This takes additional temporary space and writes |

The optional tail chooses words with at least one letter and document frequency at most 512, prioritizing frequency. The optional script tail then chooses remaining non-ASCII alphabetic words within the same frequency limit, prioritizing frequency, shorter character count and UTF-8 lexical order. This heuristic does not determine the language of a word. The writer sorts the combined tail and pools up to 96 exact score columns per compressed block. A predecessor lookup identifies one possible block and a byte comparison verifies the requested key. This saves an individual SQLite record and checksum for each of many small lists. A tail word by itself adds neither a phrase column nor a quotation. Blocks can be omitted when the payload allowance runs out.

The main writer prices compressed columns and reserves space for other components. When demand exceeds the allocation it ranks main candidates by square root of document frequency per byte, with a 1.35 multiplier for non-ASCII words. Inspect the returned `compiler` object for selected and actually stored counts. The supplement allowance excludes the base index and SQLite page overhead. The Impact target is also a soft parameter. **Measure `live_bytes / documents` for actual size.** Directory bytes, tape size, kernel output blocks and RAM are separate quantities. The [profile tuner](tune15.md) rejects candidate builds that exceed a specified measured sample cap.

Split the source before exceeding one million document IDs, 40 million token occurrences, two million vocabulary keys or 96 MiB of key text per shard. The tape limit is 262,144 SQLite pages and up to 16 KiB of eligible body text per document. Both phrase and evidence sub-budgets are capped at 64 MiB. Compilation uses significant memory for the vocabulary and posting coordinates. A sibling staging directory is checked before renaming it to the destination. An ordinary failure cleans up its own staging directory. A process crash can leave unpublished files behind.

### Keeping a quotation when a new one competes with it

Suppose five useful excerpts need four slots. Dropping an excerpt throws away evidence. Copying the shortest gap from the original page instead can fit all five in four slots. `--deep-evidence --layered-evidence` tries this after reserving the ordinary word windows. Every extra candidate begins with an exact source range and must pass both the per-document and global budget checks.

For $m$ ordered disjoint intervals with lengths $\ell_i$ and intervening gaps $g_i$, the minimum source bytes that cover them in at most $k$ pieces are

$$
L_k = \sum_i \ell_i + \sum_{j=1}^{\max(0,m-k)} g_{(j)},
$$

where $g_{(j)}$ are the gaps sorted from shortest to longest. Every reduction in piece count fills a gap, and filling the smallest gaps achieves the lower bound. SIFT first merges touching or overlapping ranges, then proposes one additional interval at a time. At most one extra bridge is needed for each proposal. A proposal exceeding 1,024 total text bytes for that page is declined. The descriptor overhead is charged separately. The stored quotation contains every byte of any bridge, including punctuation and whitespace. The local cover for fixed intervals is exact. The order of proposals and the final allocation across pages remain heuristic. A tight budget can still remove a citation.

### Archive profile commands

The replay uses a decompressed stream or a gzip WET input and the same staged writer for every profile. For a local copy named `archive.warc.wet.gz` the equivalent settings follow. Start with `S` set as above, no other SIFT variables and one new directory per build.

```sh
# 0.15 Micro
SIFT_IMPACT_POSTINGS_BYTES=32 "$S" --dir store-micro --staged --impact --target-page-bytes 256 --premium-percent 0 \
  compile archive.warc.wet.gz --format wet --limit 50000 --tier auto --terms 4096 --global-vocab --field-terms 64 --phrase-bytes 700000 --evidence-bytes 0 --vacuum

# 0.15 Lean
SIFT_IMPACT_POSTINGS_BYTES=32 "$S" --dir store-lean --staged --impact --target-page-bytes 256 --premium-percent 0 \
  compile archive.warc.wet.gz --format wet --limit 50000 --tier auto --terms 8192 --field-terms 64 --supplement-bytes 7700000 --phrase-bytes 720000 --evidence-bytes 900000

# 0.15 Standard
"$S" --dir store-standard --staged --impact --target-page-bytes 256 --premium-percent 0 \
  compile archive.warc.wet.gz --format wet --limit 50000 --tier auto --terms 8192

# 0.15 Wide
"$S" --dir store-wide --staged --impact --target-page-bytes 256 --premium-percent 0 \
  compile archive.warc.wet.gz --format wet --limit 50000 --tier auto --terms 16384 --supplement-bytes 23000000 --phrase-bytes 1600000 --evidence-bytes 5500000

# 0.15 Deep
SIFT_IMPACT_POSTINGS_BYTES=32 "$S" --dir store-deep --staged --impact --target-page-bytes 256 --premium-percent 0 \
  compile archive.warc.wet.gz --format wet --limit 50000 --tier auto --terms 8192 --tail-terms 57343 --field-terms 2048 --supplement-bytes 32000000 --phrase-bytes 3200000 --evidence-bytes 8000000 --deep-evidence --vacuum

# 0.15 Layered
SIFT_IMPACT_POSTINGS_BYTES=32 "$S" --dir store-layered --staged --impact --target-page-bytes 256 --premium-percent 0 \
  compile archive.warc.wet.gz --format wet --limit 50000 --tier auto --terms 8192 --tail-terms 57343 --field-terms 2048 --supplement-bytes 36000000 --phrase-bytes 3200000 --evidence-bytes 10000000 --deep-evidence --layered-evidence --script-tail 131072 --vacuum
```

## Reversible snapshots

The [new snapshot format](../src/factors15.rs) took **45,460,815 bytes** across six files, down from 59,087,068 with the earlier format. That is **2,169.45 versus 2,819.71 bytes per page**, a 23.1% decrease. Each partition reopened and all 20,955 bodies passed verification. File totals include headers, ordering and per-partition overhead. This is separate from the compact SQLite ranking comparison.

| First ordinal | Bodies | v1 bytes | v2 bytes | Saved bytes | Selected | Peak build RSS MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | 4096 | 10911507 | 8549487 | 2362020 | v2 | 200.2 |
| 4096 | 4096 | 11635381 | 9032552 | 2602829 | v2 | 220.4 |
| 8192 | 4096 | 11586050 | 8987622 | 2598428 | v2 | 206.9 |
| 12288 | 4096 | 11483544 | 8787415 | 2696129 | v2 | 205.8 |
| 16384 | 4096 | 11874682 | 8889808 | 2984874 | v2 | 206.4 |
| 20480 | 475 | 1595904 | 1213931 | 381973 | v2 | 101.3 |


The [arithmetic tensor geometry optimizer](release13.md#arithmetic-tensor-geometry) and [shared-block clustering](release14.md#reversible-storage-and-arithmetic-tensor-geometry) compete with the original document order using measured compressed size. Clustering won the initial placement on all six parts. The geometric cost by itself proved insufficient to choose the smallest file.

For the chosen placement, `--factor-trial` compares two complete serialized files. The v2 candidate retains exact titles, URLs, text, original ordinals and row coding choices. Each group can share earlier byte sequences through content-defined boundaries, with literal bytes for the residual. Each group also tries direct compression. The builder keeps the smaller group and then keeps the smaller full file, preferring v1 on ties. The reader regenerates the vocabulary and word positions and checks their digest before use. The main structural change is removing redundant derived data from disk. Only five groups chose explicit chunk references. The aggregate saving cannot be assigned to chunk reuse alone.

Reconstruction increases startup work. The reported resident score structures alone total 139,791,930 bytes if all six partitions are loaded. This excludes the vocabulary, bodies and other allocations. Each partition scores against its own statistics. The result establishes reversible storage on this archive. There is no global ranking or latency comparison across partitions here.

```sh
"$S" --dir snapshot15 tensor build examples/pages.jsonl --bits 255 --steps 1800 --factor-trial
"$S" --dir snapshot15 tensor check
"$S" --dir snapshot15 tensor search 'solar energy' --text
```

For larger collections use the [snapshot partition procedure](release13.md#build-a-reversible-snapshot) on an unchanged, complete source. A source containing only excerpts is rejected. Older readers cannot open v2 files.

### A second mathematical test

[Exact integer rank-one rectangles](factor15.md) separate a weighted frequency matrix into shared term and document vectors plus a sparse residual. The implementation verifies the reconstructed matrix and computes the equivalent linear scores directly from factors. On English and Arabic XQuAD, it matched every document score for 2,380 questions and 512 signed probes. After compression the overlapping variant cost 720 extra bytes and the unit-only variant cost 329 extra bytes. The engine retains its ordinary sparse representation. This experiment measures linear term-frequency scores only.

## Other experiments and tools

- **[Vector allocation](semantic15.md)** uses shared prototypes, sparse corrections, Walsh–Hadamard coordinates and an optional rank-sensitive objective. The independent synthetic holdout shared 374/400 nearest neighbors with the float control, compared with 369/400 at fixed 32 bytes per code. Both indexes used 7,670 total bytes. Ranking preserved 34/40 first hits versus 36/40 and evaluated 5,167 codes versus 4,213. This standalone Python index needs supplied embeddings. Its numbers are independent of the Rust lexical and citation tests.
- **[Dimensions and feature selection](dimensions15.md)** measures 2,380 English and Arabic XQuAD questions. Wider signed lexical projections and word-internal trigrams both helped. Fixed 64-byte codes beat the ranking allocator on nDCG@10 in all twelve configurations. A separate combinatorial codec fits up to 36 selected axes from 65,536 possibilities and two-bit occurrence weights into one 512-bit integer.
- **[Incremental shards](shards15.md)** handles JSONL, WET and a subset of WARC. A local manifest publishes replacements for affected partitions. The tool also supports optional routing, remote HTTP search, reciprocal rank fusion and a trained eight-weight integer reranker. The replay files, route summaries and older generations require additional disk. Distributed throughput and the trained ranker's relevance remain unmeasured.
- **[Measured policy selection](tune15.md)** tries real sample builds, enforces a measured live byte cap and keeps related query families together during evaluation. It can trade relevance and verified quotations against space and latency. It does not guarantee the same cost on a larger corpus.

## Reproduce the comparisons

Use the [tested Rust revision](https://github.com/Hammurabi/sift/tree/6a046a9378f175bc2b244c8284bf9fccbada0425) and Linux with Python 3.11 or later, GNU time and the normal build dependencies. The archive replay streams the same input to eight builds on a shared logical CPU, checks the ordered corpus digest and tests opt-out behavior. The SciFact runner verifies input and judgment hashes. These two runners require access to their public data sources unless an offline option is supplied. The separate integer factor and dimension experiments are included alongside this report.

```sh
cargo test --locked --release --all-targets --no-fail-fast
cargo build --locked --release --bin sift
S=target/release/sift
python3 -I tests/compile15.py "$S"
cargo test --locked --release --lib blocks15 -- --nocapture
python3 -I benchmarks/web14.py "$S"
python3 -I benchmarks/web15.py "$S"
python3 -I benchmarks/judged15.py "$S"
python3 -I benchmarks/factor15.py
python3 -I benchmarks/dimensions15.py --workers 4
python3 -I benchmarks/combinadic15.py
python3 -I tools/semantic15.py --self-test
python3 -I tools/semantic15.py --holdout-test
python3 -I tools/tune15.py --self-test --binary "$S"
python3 -I tools/shards15.py --self-test --binary "$S"
```

The [Linux and Windows workflow](https://github.com/Hammurabi/sift/actions/runs/49514269418) also runs the earlier regression suites. See [the archive and SciFact workflow](https://github.com/Hammurabi/sift/actions/runs/49514269321) and [the historical controls](https://github.com/Hammurabi/sift/actions/runs/49514269430). [Prior results and engine comparisons](../README.md#search-performance) use different corpora, settings or timings. No new cross-engine performance claim follows from this run.
