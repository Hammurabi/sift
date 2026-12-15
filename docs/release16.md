# SIFT 0.16 development results

**Atlas Passages reproduced all 106 ordinary and all 106 evidence-only rankings in order** at 1,020.25 bytes per page. This used 41.3% less serving storage than 0.15 Layered and 74.7% less than the positional reference. **Atlas Balanced** was the smallest tested profile to reproduce every ordinary ranking at 827.84 bytes per page. It shared 936 of 967 strict reference URLs.

[Build and search](#build-and-search) · [Storage and memory](#storage-and-memory) · [SciFact](#judged-retrieval-on-scifact) · [Compression](#compression-and-verification) · [Raw measurements](measurements-0.16.json) · [Reproduce](#reproduction-and-checks)

Atlas is an optional, immutable lexical index. One `atlas.sft` contains everything needed to serve the tested searches. The underlying idea is to predict the posting lists from the retained text and record every correction needed for exact scoring. A longer excerpt can therefore save posting bytes as well as provide a better citation. The Passages document frame cost 4,166,985 bytes more than Complete, while its posting frame was 493,877 bytes smaller. The net increase bought 29 additional strict matches in this run.

**Choosing a profile**

- Use **Passages** when verified evidence matters most. It reached 81/81 original, 606/606 additional and 280/280 Boolean strict URLs. It exceeded 1,000 bytes per page by 20.25 bytes.
- Use **Complete** to retain every compiled column and quotation from the ordinary Layered store. It cut serving storage by 51.4% and raised total strict overlap from 914 to 938. It still missed 29 strict URLs. **Balanced** saves another 17.13 bytes per page by trimming quotations, at a cost of two more strict misses.
- Under **650 bytes per page**, **Focus** reproduced 105 of 106 ordinary lists. Its only missing operand was `volkswagen`. **Compact** kept more strict matches, but missed the phrase `"climate change"` and the word `المدرسة`. No tested profile below 650 matched all lists.
- The ordinary CLI and HTTP service continue using the mutable index. Atlas has different query support, a measurable cold open and a resident reader. For example, Passages took 2.24 seconds to open and peaked at 287.89 MiB during the audit. Use the batch command to amortize startup.

## Web results

![Web storage and agreement](coverage16.svg)

[The replay](../benchmarks/web16.py) streamed one pinned Common Crawl WET object into the positional control, the Layered compiler and a passage staging compiler. There were 21,261 captures and 306 duplicates. We verified the same **20,955 pages** by ordered document ID, expanded URL and body digest. The compiler received no questions or target URLs. The benchmark removed the source stores before reopening each Atlas file.

**Shared** counts the intersection of each pair of top-ten URL lists, summed over the questions. On the original ten queries, 100/100 means all ten URLs matched on every query. **In order** requires whole lists to match, including order and empty results. **Strict** runs a separate search that requires retained body evidence. The denominator comes from the full positional index with its automatic display policy. The web set has no relevance judgments.

| Index | B/page | Original /100 | Extra /665 | Boolean /280 | Strict /81 | Strict extra /606 | Strict Boolean /280 | Strict lists in order /106 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Positional | 4028.56 | 100 | 665 | 280 | 81 | 606 | 280 | 106 |
| 0.15 Layered | 1738.48 | 100 | 665 | 280 | 81 | 590 | 243 | 84 |
| Passages | 1020.25 | 100 | 665 | 280 | 81 | 606 | 280 | 106 |
| Complete | 844.97 | 100 | 665 | 280 | 81 | 593 | 264 | 88 |
| Balanced | 827.84 | 100 | 665 | 280 | 81 | 593 | 262 | 88 |
| Focus | 563.27 | 100 | 655 | 280 | 81 | 556 | 246 | 81 |
| Compact | 575.25 | 100 | 652 | 280 | 81 | 566 | 251 | 81 |
| Dense | 426.42 | 100 | 630 | 280 | 78 | 530 | 210 | 75 |

The 68 extra questions cover 40 individual words, eight disjunctions, eight structured queries and 12 multilingual queries. The other 28 questions combine ten disjunctions, ten conjunctions and eight exclusions. The strict Boolean columns extend the [0.15 comparison](release15.md#web-retrieval). The 106 prompts have been reused across development runs. Focus and Passages were added after seeing results for earlier configurations. Treat the results as diagnostics on this archive.

## Storage and memory

SQLite figures use live bytes. Atlas figures count the entire single file, including the dictionary, metadata, document map, body fingerprints, excerpts, posting lists and integrity tags. At this corpus size the two frames plus 79 bytes of framing make up the whole file.

| Profile | File bytes | Columns | Export s | Peak export MiB | Open ms | Warm p50 ms | Warm p95 ms | Peak audit MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Passages | 21,379,393 | 213,919 | 11.81 | 557.20 | 2241.62 | 0.31 | 3.82 | 287.89 |
| Complete | 17,706,285 | 213,919 | 12.17 | 378.30 | 1790.98 | 0.25 | 2.27 | 229.96 |
| Balanced | 17,347,367 | 213,919 | 16.12 | 374.36 | 1762.64 | 0.24 | 2.24 | 227.28 |
| Focus | 11,803,398 | 58,272 | 11.42 | 262.59 | 1183.09 | 0.19 | 1.42 | 148.45 |
| Compact | 12,054,325 | 53,088 | 10.35 | 253.05 | 978.71 | 0.20 | 1.16 | 145.43 |
| Dense | 8,935,658 | 25,888 | 7.76 | 215.55 | 648.23 | 0.19 | 1.40 | 118.28 |

The machine ran Linux with the benchmark pinned to one logical CPU. Each audit opened one snapshot in a fresh process, then evaluated 106 questions in fixed order. Warm times cover ranking and evidence checks together. They exclude loading, reading the question file and serializing the final JSON. The SQLite controls start a new process per query. Comparing those timings directly would confound startup with search. Peak audit RSS includes opening the reader. These are single runs on a shared runner.

**Export** starts from a compiled store. The Layered source used 36,429,824 live bytes and the Passages staging store used 46,624,768. Each compiler also used a 67,796,992-byte temporary forward tape. Their shared input stream and overlapping processes make elapsed ingestion times unsuitable for independent throughput comparisons. The controls and private tapes are excluded from final serving size. If you keep the source, add its disk usage.

| Profile | Document frame B | Posting frame B | Layout savings B | Conditional savings before Zstd B | Queries with missing keys |
| --- | ---: | ---: | ---: | ---: | ---: |
| Passages | 12,041,853 | 9,337,461 | 465,702 | 2,471,891 | 0 |
| Complete | 7,874,868 | 9,831,338 | 187,811 | 1,983,353 | 0 |
| Balanced | 7,497,495 | 9,849,793 | 152,470 | 1,963,880 | 0 |
| Focus | 5,442,325 | 6,360,994 | 65,744 | 1,588,830 | 1 |
| Compact | 5,899,201 | 6,155,045 | 86,552 | 1,190,405 | 2 |
| Dense | 3,901,108 | 5,034,471 | 33,845 | 665,964 | 5 |

The layout column compares compressed document frames at identical content. The conditional column prices payloads against independently encoded direct lists **before** outer compression. These two savings cannot be added to estimate a smaller file. Complete, Balanced and Passages decode to the same 7,917,121 weighted postings and identical column hashes. Their stored text differs, which can also change the cost of predicting postings.

## Judged retrieval on SciFact

On 5,183 papers, **adding numeric terms to the same selection budget cost 6,237 bytes across the corpus**. This changed 39,569 word columns into 41,120. All 600 top-100 rankings then matched the full positional index, including order. The clean and typo batches returned 29,945 and 29,901 results respectively. Both ordered-list SHA-256 hashes match the reference. This is a second experiment using a paper-specific compile, separate from the web configuration.

| Configuration | Bytes per paper | Clean nDCG@10 | Typo nDCG@10 | Clean top ten shared | Clean lists in order at 100 | Typo lists in order at 100 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Positional | 1,654.84 | 0.6724 | 0.6349 | 3,000/3,000 | 300/300 | 300/300 |
| Complete from 0.15 Tail | 256.17 | 0.6724 | 0.6317 | 2,999/3,000 | 297/300 | 297/300 |
| Complete with numeric tail | **257.37** | **0.6724** | **0.6349** | **3,000/3,000** | **300/300** | **300/300** |

[The evaluator](../benchmarks/judged16.py) uses 300 BEIR SciFact test claims with 339 positives. It reuses the [0.15 projection](judged15.md), including a deterministic one-word perturbation per claim, top-100 depth, and 2,000 paired bootstrap resamples. nDCG@10 measures how highly judged relevant papers rank. Matching the reference still leaves room to improve retrieval. The numeric configuration put a relevant paper in the top ten for 81.0% of clean queries and 76.7% of typo queries. Its recall@100 was 0.8792 and 0.8781. Each paired nDCG@10 difference was zero. The first run without extra numbers lost 0.0031 on the typo set even though the same papers appeared in the top ten. Two lists changed order.

The numeric option was tested after observing the first result. It admits purely numeric tokens to the same rare-word competition, so it can displace other terms when the quota binds. The reader flagged at least one unknown operand on 69 clean queries and all 300 typo queries even when the final lists agreed. The overlap result alone cannot show whether every absent key was present in the original corpus. The experiment does not provide typo correction.

The numeric file occupies **1,333,960 bytes**, 84.4% less than positional live storage. The two temporary compiled stores used 859.82 and 862.98 live bytes per paper. The numeric audit took 1.18 s for 600 questions in one process, including a 121 ms open. Its in-process median and p95 were 1.68 and 2.88 ms, including strict evidence checks. Only ordinary URLs are graded. The baseline uses 600 separate CLI processes.

To reproduce the numeric variant on the evaluator's paper JSONL, use these commands. Omit `--numeric-tail` for the first variant. Both use a word-only compiler with no supplemental quotations, phrase columns or fields.

```sh
S=target/release/sift
"$S" --dir papers-source --impact --target-page-bytes 256 compile papers.jsonl \
  --terms 8192 --tier auto --tail-terms 57343 --supplement-bytes 12000000 \
  --evidence-bytes 0 --field-terms 0 --phrase-bytes 0 --numeric-tail
"$S" --dir papers16 atlas build papers-source --profile complete
"$S" --dir papers16 atlas check
```

## Build and search

Use the release build, fresh sibling directories and a trusted input. An Atlas build needs a current 0.15-style streaming compile with contiguous document IDs. An ordinary import, a stale generation or an existing destination will fail. This example uses the small JSONL fixture. Choose query words from your own collection when trying other inputs.

```sh
cargo build --locked --release --bin sift
S=target/release/sift
"$S" --dir source16 --staged --impact --target-page-bytes 256 --premium-percent 0 \
  compile examples/pages.jsonl --tier auto --terms 8192 --deep-evidence --layered-evidence
"$S" --dir atlas16 atlas build source16 --profile complete
"$S" --dir atlas16 atlas check
"$S" --dir atlas16 atlas search 'solar OR wind'
"$S" --dir atlas16 atlas search 'solar' --evidence-only
printf '%s\n' 'solar' 'solar OR wind' > questions16.txt
"$S" --dir atlas16 atlas audit questions16.txt --limit 10
```

On Windows use `target\release\sift.exe` and write the query list as UTF-8. `atlas search` opens the file every time. `atlas audit` opens it once for up to 4,096 newline-separated questions in a file of at most 4 MiB. Both commands accept limits from 1 to 100. Use `--` before a query beginning with a hyphen, after all flags.

### Recreate the web profiles

The following settings match the Layered input to the first five profiles. Replace `crawl.warc.wet.gz` with the pinned object or your own file. For a stream use `-` with `--format wet`. The benchmark uses a pipe and consumes the entire pinned input. Verify the import counts and stop reason before publishing.

```sh
SIFT_IMPACT_POSTINGS_BYTES=32 "$S" --dir web-source --staged --impact \
  --target-page-bytes 256 --premium-percent 0 compile crawl.warc.wet.gz \
  --format wet --limit 50000 --tier auto --terms 8192 --tail-terms 57343 \
  --field-terms 2048 --supplement-bytes 36000000 --phrase-bytes 3200000 \
  --evidence-bytes 10000000 --deep-evidence --layered-evidence \
  --script-tail 131072 --vacuum
for p in complete balanced focus compact dense
do
  "$S" --dir "web-$p" atlas build web-source --profile "$p"
  "$S" --dir "web-$p" atlas check
done
```

For Passages, run the same compile in a new directory `passage-source`. Change `--evidence-bytes 10000000` to `--evidence-bytes 0 --atlas-passages`. The extra staging table retains eligible text from the private compiler tape. Its size is included in the staging store's live bytes, outside the supplement budget. The final file includes its own text.

```sh
"$S" --dir web-passages atlas build passage-source --profile passages
"$S" --dir web-passages atlas check
```

The `--target-page-bytes 256` setting applies to the temporary Impact base. The whole store and final snapshot can both exceed that target. The final file is read-only. Keep original input and appropriate backups for rebuilding or upgrading. The benchmark removes temporary databases to verify independence. Normal commands leave your source intact.

### Storage choices

| Profile | Stored word and phrase columns | Evidence policy |
| --- | --- | --- |
| Complete | All selected by the source compiler | Keep displays and all saved intervals |
| Balanced | Same columns | Trim intervals with up to 32 bytes of surrounding context on each side |
| Focus | All source phrases and up to 32,768 extra words, with priority for Arabic script | Trim around high-scoring words and phrases with an 8-byte context search |
| Compact | Up to 36,000 extra words and 4,800 phrases | 12-byte context search |
| Dense | Up to 12,000 extra words and 1,600 phrases | 4-byte context search |
| Passages | All selected by the source compiler | Save each eligible tape prefix up to 16 KiB, subject to the original display policy |

Every profile keeps main words, title and URL operands, ranking signals, original lengths, URLs, titles, language codes, timestamps and body digests. Extra words come from the pooled long tail. A context search ends at a word boundary. Overlapping or nearby intervals can merge using the original intervening bytes. Focus, Compact, Dense and Passages discard publisher descriptions for compact-tier documents. The `balanced` Atlas profile is separate from the mutable `--balanced` writer.

### Query guarantees and limits

- Atlas supports lexical words, AND, OR, exclusions, stored two- and three-word phrases, and selected single-word title and URL fields. It rejects unsupported filters, prefixes and longer phrases. The CLI has no crawler, updater, HTTP endpoint, automatic spelling expansion, vector fusion or positional fallback inside this file.
- `complete` describes the source's compiled columns. Many possible words, phrases and fields were never compiled. `partial` and `missing` report absent operands, including words that might be absent from the source corpus. A missing positive operand contributes an empty list. A query with an exclusion and any missing operand returns no hits. An empty `missing` list says nothing about whether an excerpt survived.
- The ranker uses the ordinary Boolean matcher, integer field weights, original document norms and BM25, then applies the existing quality, freshness, SEO and PageRank boosts within the 1,101-candidate window. Time-dependent freshness can change close scores between runs. Internal tokenization may use in-memory SQLite. The search process opens no source index.
- `--evidence-only` checks original body text. Literal phrases have to occur continuously inside one retained segment. Up to three non-overlapping spans from one document can jointly prove separate conditions. Each carries its own UTF-8 byte range relative to the normalized body. No title or publisher description can establish a strict body match. Missing coverage can still produce false negatives.
- A file holds at most 100,000 documents, 500,000 keys and 50 million weighted postings, with two bounded frames of up to 256 MiB uncompressed each and a 512 MiB file limit. Other limits include two million prediction keys and 16 million predicted document rows. Split earlier if a limit is reached. Opening materializes the index in memory. Treat the size on disk and the peak resident memory as separate costs.

## Compression and verification

1. **Place similar documents together.** The [geometric placement pass](placement16.md) groups domains, title terms, phrase supports and quotations in Morton order within 4,096-document windows. It uses projected convex-hull widths and the cost of describing occupied blocks at two scales. The compiler actually compresses both the candidate and original orders, counts the ID mapping and keeps the smaller frame. Physical rank never breaks a search tie.
2. **Predict postings from saved text.** The reader can reconstruct approximate integer weights from titles, URLs, displays and quotations it already has. The writer compares direct coding with exact insertions, deletions and replacements. A prediction alone cannot establish that a document matches.
3. **Encode a phrase within the documents it could occur in.** Intersect the earlier lists for its words and encode ranks in that smaller set when it saves bytes. The exact phrase list still determines membership. Title and URL columns can use the same technique with the unrestricted word. [Conditional formats](edges16.md) explain the alternatives and the bounds on dependencies.
4. **Price each integer representation.** [The column codec](codec16.md) chooses among interpolative codes, combinatorial ranks, Elias–Fano and runs. It prices integer weights separately. The vocabulary shares byte prefixes and the two final frames use Zstandard.
5. **Verify before publishing.** The builder decodes its output and compares every retained column, weight and document record before publishing through a sibling directory. Reopen checks a BLAKE3 hash of the encoded file and a second hash of the reconstructed columns. The second catches changes such as differences in Unicode classification between readers. An ordered SHA-256 over document ID, expanded URL and body digest checks corpus identity against the source. Checksums detect corruption. They do not authenticate the publisher.

[Shared paragraph programs](grammar16.md) and [adaptive 64-byte vectors](dimensions16.md) are separate Python experiments. The web and SciFact measurements use native lexical search. No vector or grammar lookup is charged to those runs because neither is used. Atlas keeps selected content. Use the [reversible snapshot](release15.md#reversible-snapshots) when every body byte must survive.

## Reproduction and checks

[Native benchmark run](https://github.com/Hammurabi/sift/actions/runs/49524744806) · [Linux and Windows tests](https://github.com/Hammurabi/sift/actions/runs/49524744794) · [Tested revision](https://github.com/Hammurabi/sift/commit/8d22da9926af7c215f5e46fcb9af0d9f8c24da95) · [Measurements](measurements-0.16.json)

For the native benchmarks use Linux, GNU time, Python 3.11+ and a release build. The benchmarks fetch the pinned inputs and print aggregate JSON on lines beginning with `WEB16` and `JUDGED16`. The SciFact runner also accepts `--archive scifact.zip`. The web benchmark uses a fixed crawl object. Both need temporary working space. The web program's `--profiles` option accepts a subset of the six profiles for shorter trials.

```sh
cargo test --locked --release --all-targets --no-fail-fast
cargo build --locked --release --bin sift
python3 -I tests/atlas16.py target/release/sift
python3 -I benchmarks/judged16.py --self-test
python3 -I benchmarks/judged16.py target/release/sift
python3 -I benchmarks/web16.py target/release/sift
python3 -I benchmarks/report16.py
```

[The report checker](../benchmarks/report16.py) works offline. It recomputes overlap totals from the per-query counts, checks hash agreement, verifies storage accounting and paired SciFact deltas, and compares the chart to the stored measurements. Use `--write` to regenerate the SVG. The test scripts also check file corruption, destination reuse, absent operands, phrase boundaries, exact quotation offsets, Arabic text and recovery after removing the source.

The [raw report](measurements-0.16.json) includes the web query groups, per-question counts in `diagnostic_order`, reference and output hashes, CLI flags, timing and memory readings, per-mode byte counts, SciFact data fingerprints and both standalone experiment reports. The [0.15 results](release15.md), [0.14 results](release14.md) and [matched multi-engine trials](comparison12.md) remain available. The latter use a different corpus and retrieval contract. They cannot establish a relative speed or compression advantage for Atlas over Lucene.
