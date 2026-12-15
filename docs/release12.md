# SIFT 0.12

**Choose how much text to save independently of what people can search.** Keeping all positions and shortening excerpts saved 41.6% on normalized web passages and 19.4% on whole pages. For a citation-heavy collection, start with the default or the 768-byte display setting below. For URL discovery, smaller stores trade away matches.

[Cross-engine measurements](comparison12.md) · [Storage and quality data](evidence-0.12.json) · [Methods](../benchmarks/suite/protocol.md) · [0.11 results](release11.md)

## Upgrade

Stop all processes and back up the directory before opening it with a writer. SIFT 0.12 upgrades the database to **schema 9**. This can happen on `serve`, `pack` and `check`. The read-only search path accepts schema versions 1 through 9. Use 0.12 for every process after migration. Restore the backup to downgrade. [Packing and recovery](index.md#packing-an-existing-directory)

Changing a capture policy affects new or revisited pages. Reimport original content to replace older excerpts or restore discarded postings. Packing existing data cannot recover missing text. To switch a populated vector store to packed routing, reimport into an empty directory.

Three follow-up fixes keep overlong words from turning into false quotation matches, preserve document-ID ties when the residual cosine clamps to −1 and flush batches of pending vector deletions during removal and blocking. Reimport pre-fix Impact captures to apply the updated excerpt selector. The new capture signature allows unchanged source pages to be processed again.

## Eleven changes

| Change | How it works | How to use it |
| --- | --- | --- |
| 1. Independent excerpts | Save one citation window while retaining all searchable positions. | [Impact with zero posting limit](impact12.md) |
| 2. Selective postings | Price additional occurrences by estimated gain per byte. Separate omitted words with a gap marker. | [Automatic Impact](impact12.md#how-the-two-selectors-spend-space) |
| 3. Progressive vector search | Check a safe upper bound after 128 and 256 signs before completing wider scores. | [Built into sign scoring](geometry12.md#which-candidates-can-be-skipped) |
| 4. Residual quantization | Use 32 bytes of signs plus 16 bytes of corrections and normalization. | [Fit a projection](geometry12.md#fit-and-check-a-model) |
| 5. Packed routing | Replace six SQLite expression indexes with three compressed prefix directories. Codes and directories remain in SQLite. | [Choose packed on the first write](vectorindex12.md) |
| 6. Adaptive ranking | Adjust the contributions of text and vector ranks by query type. | [Enable or fit fusion weights](hybrid12.md) |
| 7. Position compression | Compare lossless encodings on actual posting lists and keep a smaller eligible layout. | [Automatic during packing](positions12.md) |
| 8. Teacher term priorities | Use changes in a full lexical teacher’s ranking after dropping one term at a time to weight the sparse selector. | [Train an optional term table](impact12.md#distill-a-local-ranking-prior) |
| 9. Semantic clusters | Share a learned correction across residual codes assigned to the same centroid. | [Set the cluster count during fitting](geometry12.md#what-occupies-48-bytes) |
| 10. Multilingual retrieval | Use one external encoder for Arabic and English queries and documents. | [Reproduce the XQuAD experiment](hybrid12.md#arabic-and-english-benchmark) |
| 11. Larger evaluation | Separate ordered ranking, source recovery, relevance, evidence and vector approximation. | [Probe protocol](quality12.md) and [engine comparison](comparison12.md) |

## Speed

On 100,000 normalized web passages, the [rotated comparison](comparison12.md#local-readers-after-10080-warm-up-searches) measured **5,520 queries/s** and **0.548 ms p95** for 0.12 full against 5,434 and 0.561 ms for 0.11. The test exceeded the 5,000 queries/s and sub-0.6 ms targets on this workload. The exact excerpt policy recorded 5,491 and 0.552 ms. Each query returned up to ten IDs on one logical CPU. The 1.6% median increase over 0.11 is specific to these machines and repeated queries.

The [sequential run](comparison12.md#first-pass-and-display-lookup) also retrieved one stored document per search. Default 0.12 reached 4,655 queries/s and Exact reached 3,183. The token codec takes time to decode. A [generated workload](../.github/check_versions.py) including filters and exclusions fell from 595 to 585 queries/s, with identical top-ten lists on its eight queries. Do not extrapolate the rotated timings to HTTP, cold indexes, server concurrency or embedding inference.

In the follow-up replay, the 0.11 control and patched 0.12 build served the 10,240 held-out [HTTP queries](quality12.md#timing) with a 100-hit limit and the response cache disabled. First-pass rates were 1,398 queries/s on 0.11 full, 1,379 on 0.12 full and 1,943 on Exact. This workload includes snippets, loopback transport and JSON decoding.

## Whole pages

One complete November 2026 Common Crawl WET object streamed to all writers. Each kept 20,955 pages from 21,261 input records. Live bytes count allocated database pages in use after packing. Directory totals, host writes, input hashes, and the ten query strings are in the [data](evidence-0.12.json). The stream was discarded. Timings for concurrent ingestion cannot measure a single writer’s indexing speed.

![Full page URL agreement and passage citation results](coverage12.svg)

| Writer | Live bytes/page | Top-ten URLs shared with 0.11 full | Equal ordered lists | Shared strict hits out of 81 |
| --- | ---: | ---: | ---: | ---: |
| 0.11 full | 4,028 | 100/100 | 10/10 | 81 |
| 0.12 full | 4,029 | 100/100 | 10/10 | 81 |
| Token compression | 3,913 | 100/100 | 10/10 | 81 |
| Full postings + short excerpts | 3,246 | 100/100 | 10/10 | 46 |
| Balanced | 1,083 | 46/100 | 0/10 | 26 |
| Impact | 878 | 46/100 | 0/10 | 31 |
| Discovery | 736 | 31/100 | 0/10 | 20 |
| Impact, 512-byte target | 716 | 41/100 | 0/10 | 26 |

### Whole-page speed and writes

On the replay host, the native CLI benchmark ran 200 searches per round on one logical CPU. The order of the writer configurations reversed on alternating rounds. These medians cover four rounds with the same ten search strings. Host output includes both ingestion and packing. The figures describe Linux process writes and cannot predict SSD wear.

| Writer | Queries/s | p95 ms | Host output, MB |
| --- | ---: | ---: | ---: |
| 0.11 full | 2,071.9 | 1.122 | 818.4 |
| 0.12 full | 2,249.5 | 1.093 | 817.6 |
| 0.12 full, direct | 2,242.5 | 1.171 | 380.8 |
| Full postings + short excerpts | 2,660.5 | 1.031 | 825.8 |
| Impact, 512-byte target | 8,473.9 | 0.173 | 167.0 |

Direct packing reduced host output by 53.4% relative to staged full 0.12, at a cost of 1.3% more live space. Shortening excerpts saved space after packing but slightly increased host writes.

### Interpreting overlap

**100/100 means the same URLs appeared in the corresponding top tens.** These ten queries have no human relevance judgments. The strict comparison reruns them with `--evidence-only`. The reference returned 81 hits in that separate run. A shorter excerpt may cause another document to replace a hit, even when the ordinary search ranks the same URLs.

With a 64-byte display budget and all postings, the live size was 3,244 bytes per page. Limiting the estimated posting cost to 384, 512, 768 and 1,024 bytes instead yielded 1,072, 1,223, 1,477 and 1,705 bytes per page and retained 55, 58, 64 and 63 of 100 URLs respectively. Increasing an allowance can change which documents win. At a 256-byte target with the premium pool disabled, Discovery used 615 bytes and kept 30 hits, Impact used 630 and kept 37, and Balanced used 715 and kept 32.

None of these whole-page settings achieved 90/100 below 800 bytes, full coverage below 3,000 bytes or Discovery below 500 bytes. The full index tables alone averaged 2,748 bytes per page. [Capacity and operating reserve](sizing.md)

## Retained evidence

Use this writer when ordinary lexical search and quoting both matter.

```sh
SIFT_IMPACT_POSTINGS_BYTES=0 sift --dir ./papers --impact --display-budget-bytes 768 import pages.jsonl
sift --dir ./papers pack
sift --dir ./papers search '"solar energy"' --lexical --evidence-only
```

The [held-out test](quality12.md) indexed 16,000 English passages alongside 240 Arabic passages. Every full-posting display setting matched the ordered 0.11 results through rank 100 on 10,000 generated web questions and 240 adapted Arabic questions. Each recovered the known source in the ordinary top ten for 83.35% of web queries. The table shows a different test, requiring the source to appear in the top ten with matching text on 500 web probes.

| Display budget | Directory bytes/passage | Source with supporting text |
| --- | ---: | ---: |
| Default full | 1,514 | 418/500 |
| 768 bytes | 1,324 | 417/500 |
| 512 bytes | 1,169 | 332/500 |
| 256 bytes | 1,007 | 217/500 |
| 64 bytes | 870 | 68/500 |

This explains why the smallest setting can work for URL search and disappoint a research assistant. The evidence check verifies text coverage. A person still needs to assess whether that text supports a particular claim.

### Spending fewer bytes on postings

| Policy | Total bytes/passage | Web top-ten overlap | Web source recall@10 | Web nDCG@10 |
| --- | ---: | ---: | ---: | ---: |
| 0.12 full | 1,514 | 100% | 83.35% | 0.6940 |
| Full postings + 64-byte display | 870 | 100% | 83.35% | 0.6940 |
| 512 posting estimate + 64-byte display | 854 | 94.57% | 80.92% | 0.6715 |
| 384 posting estimate + 64-byte display | 770 | 77.56% | 68.81% | 0.5591 |
| Balanced | 893 | 70.46% | 68.98% | 0.5628 |
| Impact | 698 | 59.12% | 54.26% | 0.4364 |
| Impact with teacher weights | 691 | 55.36% | 49.22% | 0.3930 |
| Discovery | 603 | 18.44% | 22.91% | 0.1871 |

Overlap counts shared web hits across 57,775 reference hits. The separate source-recovery measure credits the single page that supplied the query words. The 512-byte posting estimate changed 3,724 ordered top tens, despite high aggregate overlap. Keeping all postings cost only 16 more bytes per passage here.

The teacher used 2,000 separate training passages and 512 training queries to produce a 10,244-byte table of 794 terms. Its bytes count toward the total. The trained policy **lost 5.04 percentage points** of web source recall against automatic Impact. Term priorities remain opt-in. The [adapted SciFact and Arabic evaluations](comparison12.md#ranking) use labeled questions and different fixtures.

## Packed vectors

A 64-byte sign code represents **512 binary decisions**. Each coordinate keeps its sign and loses its magnitude. In the E5 experiment, the encoder produced 384 coordinates. Padding to 512 before projection preserved the original dot products without adding information. Retrieval also depends on the encoder, indexing policy, candidate routing and fusion weights.

The [synthetic test](../benchmarks/vector12.py) compared each engine's results with exact float cosine neighbors on 10,000 noisy 512-dimensional vectors and 128 new queries. It requested 100 results per query. Database cost includes vector rows and lookup structures, excluding the common document store. The fitted artifact appears in the next column.

| Code and routing | Database B/vector | Including shared model B/vector | Float top ten found in ten | Float top ten found in 100 |
| --- | ---: | ---: | ---: | ---: |
| 0.11 or 0.12, standard 64 B | 149.1 | 149.1 | 47.11% | 68.05% |
| Packed 64 B | 79.1 | 79.1 | 49.45% | 76.48% |
| Packed 32 B | 46.3 | 46.3 | 27.89% | 64.92% |
| Packed 16 B | 29.9 | 29.9 | 15.31% | 45.23% |
| Packed 48 B residual | 62.3 | 517.6 | 47.19% | 76.95% |

The packed 64-byte layout cut vector storage by **47.0%** here. The 48-byte residual version also needs a shared 4.55 MB fitted file. Both the candidate pool and the quantized scores can change the answer. The separate [exhaustive quantization diagnostic](geometry12.md#held-out-synthetic-check) removes routing from the comparison.

### Whole-page hybrid trial

In the [paired replay](https://github.com/Hammurabi/sift/actions/runs/49481140483/job/152324666242), one compressed stream fed a full 0.12 index and a second index using Impact at a 512-byte target, packed 64-byte codes and multilingual E5 small with a 64-token input limit. Both stores passed integrity checks and matched on all 20,955 document identities. The vector store used **784.2 live bytes per page** or **786.2 bytes per page** counting the directory. Vector tables cost 79.6 bytes per page, including routing. These figures exclude the shared encoder and tokenizer files.

| Search on the same input | Live bytes/page | Top-ten URLs shared with full lexical | Ordered lists preserved |
| --- | ---: | ---: | ---: |
| Full lexical control | 4,028.6 | 100/100 | 10/10 |
| Compact vector store, lexical search | 784.2 | 42/100 | 0/10 |
| Same store, adaptive hybrid search | 784.2 | 40/100 | 0/10 |

All ten hybrid queries used the semantic channel. The run met the 850-byte storage target. Adding semantic ranking did not restore agreement with the full lexical ranking. A different result can still be relevant. These ten queries have no judgments to decide which list a person would prefer.

The separate vector-free 512-byte Impact store above shared 41 hits. Automatic selection responds to cumulative database size, so adding vector rows can change the posting choices. Use the **42 versus 40** comparison to isolate ranking with identical stored documents. The benchmark records the wall time for the entire paired build, including the loopback encoder.

## Multilingual search

[Multilingual E5 small](hybrid12.md#arabic-and-english-benchmark) encoded 100 held-out Arabic and English paragraph pairs. Each direction has 100 questions and 100 possible target documents. The number in each cell is the count of annotated parent paragraphs found in the top ten. The residual fit used 140 other pairs. The encoder's pretraining data is outside this evaluation.

| Question → corpus | Lexical OR | Float cosine | 64 B vector | Adaptive hybrid, packed | 48 B residual hybrid |
| --- | ---: | ---: | ---: | ---: | ---: |
| Arabic → Arabic | 95 | 98 | 96 | 96 | 97 |
| English → Arabic | 16 | 98 | 91 | 91 | 93 |
| Arabic → English | 15 | 96 | 86 | 86 | 91 |
| English → English | 98 | 100 | 95 | 95 | 100 |

The English-to-Arabic residual result includes one query that fell back to lexical retrieval. Equal fusion, adaptive fusion and the 64-byte vector alone tied on recall@10 in all directions. Lexical OR beat those three on English-to-English queries. The stores were small enough to scan every vector, so the scores say little about approximate search on a large index. One perfect row does not establish general 100% accuracy.

## Reproduce the results

Use Linux with a stable Rust toolchain, Python 3.12 and GNU time. Build separate release executables from the [0.11 control](https://github.com/Hammurabi/sift/tree/daf1fe2cf4a5b6e80c8e839dbeec09000d926268) and the revision under test. Set `OLD` and `NEW` to the absolute paths. Start with a new output directory. Networked tests download public fixtures or model files. The archive streams directly to the importers and the script removes temporary stores.

```bash
set -euo pipefail
out=$(mktemp -d)
python3 -I benchmarks/validation12.py --old "$OLD" --new "$NEW" --full-object --output "$out/pages.json"
python3 -I benchmarks/validation12.py --old "$OLD" --new "$NEW" --full-object --sweep --output "$out/sweep.json"
python3 -I .github/check_versions.py "$OLD" "$NEW"
python3 -I benchmarks/test_quality12.py
python3 -I benchmarks/test_evidence12.py
python3 -I benchmarks/suite/test_suite.py
python3 -I benchmarks/suite/report12.py docs/measurements-0.12.json "$out/charts"
python3 -I benchmarks/evidence12.py docs/evidence-0.12.json "$out/charts"
```

[Prepare the held-out queries and run both quality passes](quality12.md#reproduce). The [comparison protocol](../benchmarks/suite/protocol.md) includes the version-pinned native readers and the 2,048-query differential test. That test returned the same 43,520 ordered IDs across 0.11 full, 0.12 full, token compression and Exact.

For the optional vector tests, create an isolated Python environment and install the pinned packages in the [multilingual instructions](hybrid12.md#arabic-and-english-benchmark).

```bash
export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1
python3 -I tools/projections.py residual-test
python3 -I benchmarks/vector12.py --old "$OLD" --new "$NEW"
python3 -I benchmarks/hybrid12.py "$NEW"
```

### Measurement provenance

The [48 matched trials and rotated readers](https://github.com/Hammurabi/sift/actions/runs/49474170039), [vector comparison](https://github.com/Hammurabi/sift/actions/runs/49475326856/job/152305408329), [generated and parity tests](https://github.com/Hammurabi/sift/actions/runs/49475326856/job/152305408724) and [multilingual run](https://github.com/Hammurabi/sift/actions/runs/49475682897/job/152306555096) used the engine source in `85a15fb`. The multilingual run used a pinned model after an earlier download failed. These results predate the three edge-case fixes. The raw bundles retain input hashes and measured versions.

The [patched build](https://github.com/Hammurabi/sift/actions/runs/49480955485) at `79d0ea4` passed 276 Rust tests on Linux and 274 on Windows, plus the workflow's integration checks. [Passage replay](https://github.com/Hammurabi/sift/actions/runs/49481509076/job/152325875720) reproduced the storage, citation and ranked-result hashes across all 17 runs with both releases. The [whole-page replay](https://github.com/Hammurabi/sift/actions/runs/49481509076/job/152325875266) repeated 21 runs after an upgrade check. All recorded lexical and strict overlap counts matched. Complete-posting Impact stores used 16,384 fewer bytes after the word-boundary fix. The evidence bundle uses the patched results for both replays.
