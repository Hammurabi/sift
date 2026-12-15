# SIFT 0.14 development results

**SIFT matched all ten reference lists in order** at 1,158.33 live bytes per page, 71.2% below the full positional index. The earlier compact setting matched eight lists at 810.60 bytes per page. Strict evidence overlap increased from 26/81 to **79/81**. The wider vocabulary also matched all 28 new Boolean lists in order, while the separate 68-query comparison reached 619/665. The supplement is optional and requires a matching reference store at build time.

[Replayed measurements](measurements-0.14.json) · [Tested revision](https://github.com/Hammurabi/sift/tree/62b807168731446023d975ae38dc2cc87b9485a0) · [Linux and Windows](https://github.com/Hammurabi/sift/actions/runs/49501178357) · [Archive and layouts](https://github.com/Hammurabi/sift/actions/runs/49501178367) · [0.13 results](release13.md)

## Whole web pages

One Common Crawl WET object supplied 21,261 submissions. After 306 duplicate submissions, all stores contained 20,955 pages with the same ordered digest of document IDs, URLs and body fingerprints. Full positional postings with automatic display excerpts are the reference. The second control retains the entire text, so its strict results can include different URLs.

![Storage and overlap on 20,955 pages](coverage14.svg)

Each query contributes one point per distinct reference URL also present in the first ten results. An identical list requires the same order. Only 81 reference hits passed strict evidence filtering. There are no human relevance labels. A perfect score on this test would establish agreement on these particular queries only.

| Variant | Live B/page | Shared / 100 | Same order / 10 | By rank 50 / 100 | Strict / 81 | Extra / 665 | Strict extra / 606 | New / 280 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Full postings, auto display | 4028.56 | 100 | 10 | 100 | 81 | 665 | 606 | 280 |
| Full postings, complete text | 6602.66 | 100 | 10 | 100 | 79 | 665 | 551 | 280 |
| Impact 512 | 715.60 | 41 | 0 | 71 | 26 | 278 | 216 | 95 |
| 0.13 masks | 810.60 | 93 | 8 | 96 | 26 | 544 | 216 | 139 |
| Limited joint budget | 810.01 | 84 | 7 | 90 | 26 | 544 | 216 | 106 |
| Full joint budget | 934.72 | 98 | 9 | 100 | 46 | 587 | 323 | 268 |
| Joint + excerpts | 1092.85 | 98 | 9 | 100 | 79 | 587 | 503 | 268 |
| Joint + excerpts + pairs | 1158.33 | 100 | 10 | 100 | 79 | 591 | 503 | 268 |
| Lean | 1015.25 | 98 | 9 | 100 | 71 | 591 | 425 | 268 |
| Wide | 1227.92 | 100 | 10 | 100 | 79 | 619 | 528 | 280 |

Live bytes count allocated SQLite pages less the freelist, including tables, keys, links and overflow. The 512-byte writer target is soft. Rebuilding in place can leave allocated free pages behind. Raw results report file and directory bytes separately. These are serving-store measurements. The complete reference, temporary build memory, models and working disk space are excluded.

### Which changes paid for their space?

For a mix of ordinary and Boolean queries, **Wide** produced the strongest measured overlap. It costs another 69.59 bytes per page over the 4,096-term configuration with pairs. Besides doubling the vocabulary, Wide reduces individual champion lists from 32 to two. The exact columns carry all frequencies for covered expressions. This comparison cannot isolate the effect of vocabulary alone.

- **OR and AND.** On the original OR query, the 0.13 masks shared five hits. Complete joint columns restored all ten. Across the 28 new queries the number of shared URLs rose from 139 to 268, then to 280 with Wide. Every covered page can contribute even when it missed both individual shortlists.
- **Phrases.** The 4,096-term run selected 1,065 ordered pairs. That recovered the two missing results for `"new york"`, taking ordinary agreement from 98/100 to 100/100. The smaller phrase budget retained 175 pairs and stayed at 98/100.
- **Evidence.** Using the reference order and exact exclusion checks with local text raised strict overlap from 26/81 to 46/81. Adding 31,160 passages from 15,165 documents raised it to 79/81. Two reference URLs remain missing, one for the quoted phrase and one for the OR query. The 80 returned strict hits include one URL outside the reference top ten. The wider configuration also recovers only 44/86 strict multilingual results. The extra text matters even when the ordinary ranking is identical.
- **Compression.** For the 4,096 joint columns, 3,583 sparse corrections beat the direct representation. Choosing between them saved 132,657 payload bytes. At the tighter 1.2 MB budget only 1,688 terms fit. It is better to keep the 0.13 masks for this workload at about 810 bytes per page. The limited run lost nine original hits and 33 new Boolean hits at essentially the same cost.
- **Remaining gaps.** On the 68-query set Wide misses 46 reference results. The multilingual group accounts for 35, the structured group for 11. Additional terms and better language coverage deserve a separate test on judged queries before choosing a production default.

| Variant | Vocabulary | Keep | Joint terms | Joint B | Excerpt B | Pair count | Pairs B | Compiler s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0.13 masks | 4,096 | 32 | 0 | 0 | 0 | 0 | 0 | 3.07 |
| Limited joint budget | 4,096 | 32 | 1,688 | 1,199,953 | 0 | 0 | 0 | 5.19 |
| Full joint budget | 4,096 | 32 | 4,096 | 3,725,454 | 0 | 0 | 0 | 5.53 |
| Joint + excerpts | 4,096 | 32 | 4,096 | 3,725,454 | 2,834,570 | 0 | 0 | 6.36 |
| Joint + excerpts + pairs | 4,096 | 32 | 4,096 | 3,725,454 | 2,834,570 | 1,065 | 749,994 | 9.56 |
| Lean | 4,096 | 2 | 4,096 | 3,725,454 | 523,679 | 175 | 249,987 | 9.36 |
| Wide | 8,192 | 2 | 8,192 | 4,947,664 | 3,094,069 | 1,065 | 749,994 | 16.34 |

Keep is the number of individual champions retained per term. The control spends up to 1,200,000 bytes on exclusion masks. The limited joint run reallocates that budget to exact Boolean columns. Other joint runs allow 12,000,000 bytes. Excerpts allow 3,145,728 bytes and phrases 750,000 where enabled. Lean reduces those limits to 524,288 and 250,000. Timings are one compiler invocation per variant on a shared runner.

### Ten original queries

Ordinary overlap is on the left. The last three columns count verified hits shared with the reference and the reference total for each query.

| Query | Impact | Masks | Joint | With pairs | Strict Impact | Strict with pairs | Strict reference |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `news` | 3 | 10 | 10 | 10 | 3 | 10 | 10 |
| `information` | 3 | 10 | 10 | 10 | 3 | 10 | 10 |
| `travel` | 6 | 10 | 10 | 10 | 6 | 10 | 10 |
| `computer` | 5 | 10 | 10 | 10 | 3 | 10 | 10 |
| `contact` | 5 | 10 | 10 | 10 | 5 | 10 | 10 |
| `design` | 4 | 10 | 10 | 10 | 3 | 10 | 10 |
| `"new york"` | 6 | 8 | 8 | 10 | 0 | 0 | 1 |
| `science OR research` | 4 | 5 | 10 | 10 | 3 | 9 | 10 |
| `intitle:home` | 4 | 10 | 10 | 10 | 0 | 0 | 0 |
| `data -policy` | 1 | 10 | 10 | 10 | 0 | 10 | 10 |

### Other queries

These queries were kept out of compilation. The first four groups repeat 68 queries from 0.13. The last three add 28 Boolean searches. The raw report includes every query and records identical lists, hit counts and strict overlap on the original 68. Variants run on the same corpus and may share query words. This is a diagnostic sample.

| Variant | Single / 400 | OR / 80 | Structured / 80 | Multilingual / 105 | New OR / 100 | New AND / 100 | New minus / 80 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Full postings, auto display | 400 | 80 | 80 | 105 | 100 | 100 | 80 |
| Impact 512 | 175 | 21 | 37 | 45 | 27 | 40 | 28 |
| 0.13 masks | 395 | 26 | 53 | 70 | 35 | 41 | 63 |
| Limited joint budget | 395 | 26 | 53 | 70 | 44 | 41 | 21 |
| Full joint budget | 395 | 65 | 57 | 70 | 88 | 100 | 80 |
| Joint + excerpts | 395 | 65 | 57 | 70 | 88 | 100 | 80 |
| Joint + excerpts + pairs | 395 | 65 | 61 | 70 | 88 | 100 | 80 |
| Lean | 395 | 65 | 61 | 70 | 88 | 100 | 80 |
| Wide | 400 | 80 | 69 | 70 | 100 | 100 | 80 |

## Reversible storage and arithmetic tensor geometry

The [0.13 half-perimeter optimizer](release13.md#arithmetic-tensor-geometry) remains a candidate. The [new placement algorithm](../src/geometry.rs) also treats each sampled word and ordered pair as a set of documents. It tries to reduce the sum of weighted counts of blocks touched by these sets. Once a block contains a word or pair, placing another document sharing it can save a block incidence. The algorithm bounds its work in 4,096-document windows. It samples up to 64 positions per page and limits the number of neighboring candidates examined. The result is a heuristic. The actual codec, including the ordinal map, decides between source order, geometric swaps and this clustered order. Setting `--steps 0` keeps source order.

The total size of six independently encoded, complete-body tensor files fell from 59,493,734 to 59,087,068 bytes. That saves **406,666 bytes (0.68%)**, from 2,839.12 to **2,819.71 bytes per page**. The clustered layout won on all six. File totals include duplicate dictionaries and every stored ordinal map. The table isolates the group bytes that varied between trials. All 20,955 bodies passed verification. Each partition has its own term statistics. This measures reversible storage separately from the compact search benchmark.

For a set of documents sharing a sampled token or ordered token pair, let $f$ be its document frequency in a window of $N$ rows, $m$ one plus the maximum sampled multiplicity within a row, and $B$ its set of occupied storage blocks. The heuristic seeks to lower the sum of

$$
|B| \cdot c \cdot \lfloor\log_2 m\rfloor
\cdot (1+\lfloor\log_2(N/f)\rfloor)
$$

over sets with $2 \le f < N$. Here $c=3$ for an ordered pair and $c=1$ for a single token. Integer weights and ordinal tie breaks make selection deterministic. A greedy update considers at most 32 sets and 32 neighboring documents per set. This is a storage heuristic inspired by the earlier geometry work. It carries no guarantee about compressed size.

| Partition starting at | Pages | Source groups B | Geometric B | Clustered B | Saved vs 0.13 B |
| --- | ---: | ---: | ---: | ---: | ---: |
| 0 | 4,096 | 9,077,907 | 9,085,441 | 8,894,510 | 183,397 |
| 4,096 | 4,096 | 9,856,084 | 9,862,300 | 9,811,255 | 44,829 |
| 8,192 | 4,096 | 9,854,242 | 9,867,742 | 9,777,469 | 76,773 |
| 12,288 | 4,096 | 9,828,249 | 9,846,780 | 9,775,584 | 52,665 |
| 16,384 | 4,096 | 10,166,468 | 10,177,467 | 10,120,941 | 45,527 |
| 20,480 | 475 | 1,100,837 | 1,098,235 | 1,094,760 | 3,475 |

On XQuAD the additional trial produced no file savings. The writer kept the source order in all four cases, including deterministic shuffles with seed 42. Each run also builds a separate source-only control and checks document identity after decoding.

| XQuAD input | Pages | Source groups B | Geometric B | Clustered B | Final file B |
| --- | ---: | ---: | ---: | ---: | ---: |
| English natural | 240 | 64,603 | 65,006 | 65,207 | 83,390 |
| English shuffled | 240 | 64,988 | 65,244 | 65,207 | 83,775 |
| Arabic natural | 240 | 61,356 | 61,731 | 61,925 | 92,785 |
| Arabic shuffled | 240 | 61,765 | 62,052 | 62,035 | 93,194 |

## Build and use the supplement

Use the same input sequence for both stores. The reference keeps complete positional postings and may use automatic display tiers. The compact database can be copied to the serving host after the build. Back up existing stores first, and use matching readers and writers for the new records. The new options default to zero.

```sh
cargo build --release --locked --bin sift
S=./target/release/sift
"$S" --dir teacher import examples/pages.jsonl --tier auto
"$S" --dir teacher pack
"$S" --dir compact --impact --target-page-bytes 512 import examples/pages.jsonl --tier auto
"$S" --dir compact pack
"$S" --dir compact champions teacher --terms 4096 --keep 32 --reference-scores \
  --joint-bytes 12000000 --phrase-bytes 750000 --evidence-bytes 3145728
SIFT_CHAMPIONS=1 "$S" --dir compact search 'solar OR energy' --lexical
SIFT_CHAMPIONS=1 SIFT_PROOFS=1 "$S" --dir compact search solar --lexical --evidence-only
```

For **Wide**, change `--terms 4096 --keep 32` to `--terms 8192 --keep 2` with the same three byte limits. For **Lean**, keep 4,096 terms, use `--keep 2`, and set the phrase and evidence budgets to 250,000 and 524,288 bytes respectively.

In PowerShell set `$env:SIFT_CHAMPIONS="1"` and `$env:SIFT_PROOFS="1"` before launching the program. The same environment switches apply to a new server process. Use `--lexical` for direct comparison. The examples demonstrate the workflow on a small collection. The tables above use the archive replay below.

- **Build checks.** Both stores must be packed with matching document IDs, URLs, titles and normalized body fingerprints. The reference must have complete postings. The reference columns are indexed by document ID and capped at one million. The compiler scans at most two million vocabulary entries and selects up to 16,384 alphanumeric terms occurring in multiple documents. Its inputs exclude the benchmark queries.
- **Costs.** Each new budget requires `--reference-scores` and is limited to 64 MiB. The build returns separate payload counts for the three options. Reference columns, ordinary champion records and database pages add overhead. Building again replaces the previous supplement inside a transaction. The database can retain unused pages on disk.
- **Activation.** Omitting both environment variables restores compact search while leaving the supplement on disk. The reader checks the visible generation. Document inserts and deletes erase the records. Recompile after changing the indexed corpus. Older binaries cannot interpret the new record headers. To roll back, recompile without the three new budgets using this version before switching readers.
- **Limits.** Prefixes, field restrictions, metadata filters, vector searches, recency preferences and longer phrases stay on the existing paths. A missing exact operand disables joint evaluation of that expression. The prior compact and reference-score fallback still applies. Any independent rank signals, boosts, fusion, reranking or diversification can affect final order.

## How a page ranked seventh twice can finish first

The [cross-process test](../tests/joint14.py) puts one page seventh for each word in an OR search. Each individual top-three list discards it. Its combined BM25 score wins. Enlarging a vector cannot restore a document missing from both of those lexical lists.

[The joint codec](../src/joint.rs) represents a term by ordered document IDs and their exact integer weights. Each body occurrence contributes 5, each title occurrence 25 and each URL occurrence 2. At scoring time SIFT divides by five. For each selected term the compiler encodes both the full column and a sparse correction to the compact column. A zero in a correction removes a posting. It measures both, checks the smaller one by reconstructing the reference column and charges the encoded bytes plus a 32-byte link. The compiler defers terms above the larger of 64 documents and 4% of the ID range. Ties follow the reference vocabulary order.

The ID codec transmits each recursive median within the remaining interval using truncated binary. A full interval costs zero ID bits. Frequencies use variable-length integers with optional Zstandard compression. A BLAKE3 tag binds the term, generation, universe, block location, stored bytes and reconstructed weights. When all operands qualify, the normal Boolean matcher evaluates the expression before the cutoff, including exclusions. It then uses original term frequencies, document lengths, document frequency and quality. This path can read a full frequency list per term. No query latency improvement is implied.

[The phrase compiler](../src/bigrams.rs) visits the sealed positional index twice. It counts document support for adjacent tokens, then emits weighted counts for the selected pairs. Missing vocabulary positions stay as gaps, repeated terms can overlap and matches cannot cross field boundaries. Up to 32,768 frequent pairs compete for the byte budget. The compiler rejects inputs above 3.6 million distinct pair keys or eight million selected document-pair rows. A standalone two-token phrase can use these records. A phrase occurrence in a title or URL still cannot serve as a body citation.

## What qualifies as evidence

`SIFT_PROOFS=1` with `SIFT_CHAMPIONS=1` lets strict lexical search use the reference ranking for eligible terms. With no additional excerpts it verifies only locally retained text. The strict comparison separates this effect from the cost of the new text. Exclusions require complete operand lists on this path. Verification precedes pagination.

[The excerpt compiler](../src/proofs.rs) looks at the first 24 lexical hits for each selected word and scores short, disjoint body windows by the rank-weighted evidence they add per byte. It keeps at most four per document, groups 64 neighboring IDs, compresses them together and measures a fitting prefix. It skips publisher descriptions and avoids truncated end tokens. It cannot restore text that the reference discarded.

At query time each interval must independently satisfy the existing evidence verifier. A result carrying `evidence.source = "reference_passage"` reports UTF-8 byte offsets relative to the stored reference display. The hit's tier still describes the local row. The digest covers the normalized body. It does not authenticate the original HTML. Quoted phrases must have the literal spelling required by the verifier. These checks establish textual support only. They do not establish that the source is trustworthy or answers the question.

## Reproduce

```sh
cargo test --locked --release --all-targets --no-fail-fast
cargo build --locked --release --bin sift
python3 -I tests/joint14.py target/release/sift
python3 -I benchmarks/layout14.py target/release/sift
python3 -I benchmarks/web14.py target/release/sift
```

The initial Rust suites passed 308 library and 12 integration cases on Linux and 306 library and 12 integration cases on Windows. The initial runs skipped 12 and 11 platform-specific or opt-in cases respectively. CI separately exercises selected benchmarks and the Python integration suites on the built executables.

The WET replay uses Linux CPU affinity and fresh CLI processes. It verifies the ordered corpus digest, zero pending documents, paginated results, evidence spans, supplement opt-out, storage budgets and tensor reads. Only aggregate values are published. The layout experiment uses English and Arabic [XQuAD](https://github.com/google-deepmind/xquad) by Artetxe, Ruder and Yogatama under CC BY-SA 4.0, with file hashes checked by the existing loader. For the earlier Lucene comparisons, exact vector tests and deployment constraints see [0.13](release13.md).
