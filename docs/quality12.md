# Held-out source recovery and ranking fidelity

The [0.12 benchmark](../benchmarks/quality12.py) asks three separate questions.

* Does the engine retrieve the page that supplied the query words?
* Does its first page of results match the full 0.11 reader, including order?
* With evidence required, can the original page still surface from the retained text?

A high score on one measure can coexist with a low score on another. A phrase may be in the index while its source sentence has been omitted from the display copy. Several pages could answer the same query, but the web fixture knows only one source.

## Reproduce

Run `python3 -I benchmarks/test_quality12.py` for offline tests of split integrity, source recovery, rank agreement and replay behavior.

Use an idle Linux host with Python 3.12, a locked release build of this revision and a [0.11 checkout](https://github.com/Hammurabi/sift/tree/daf1fe2cf4a5b6e80c8e839dbeec09000d926268) built separately with the same toolchain. Set `OLD` and `NEW` to the two absolute executable paths. Run from the 0.12 repository root.

```bash
set -euo pipefail
work=$(mktemp -d)
python3 -I benchmarks/suite/corpus.py web "$work/web" --limit 18000
python3 -I benchmarks/suite/corpus.py arabic "$work/arabic"
python3 -I benchmarks/quality12.py --old "$OLD" --new "$NEW" \
  --web "$work/web" --arabic "$work/arabic" --output "$work/quality12.json"
echo "$work/quality12.json"
```

[Fixture preparation](../benchmarks/suite/corpus.py) streams November 2026 Common Crawl WET data. Only normalized passages and fixture metadata remain in the local input folders. The benchmark creates temporary stores and training files and removes them on exit. Share the aggregate JSON, keeping the text files local. Omit the Arabic preparation and `--arabic` for a web-only experiment. Compare runs with the same input and probe hashes.

To sweep independent budgets, repeat the command with `--sweep` and a fresh output filename. The `excerpt-*` series preserves every posting at display budgets of 64, 256, 512 and 768 bytes. The `postings-*` series holds the display budget at 64 bytes and varies the estimated posting allowance. [Results and controls](release12.md#retained-evidence)

## Split and controls

The first 2,000 English passages supply a temporary full 0.12 teacher store. The script draws 512 pairs of distinct content words. [The trainer](../tools/distill.py) compares the teacher's top ten for each pair as an OR query against the results after removing each term. It writes a model once, before measuring any test policy. Training and test passages are disjoint after normalization. A query's identity is the sorted set of its lowercase words after removing Boolean operators. Identities cannot overlap between training and test, though individual terms may repeat. Related passages and near-duplicates can still occur across the split.

Every test policy indexes the next 16,000 web passages. With the Arabic fixture it also indexes 240 paragraphs from the [Arabic XQuAD adaptation](../benchmarks/suite/protocol.md#inputs-and-judgments). All policies receive the same automatic-tier JSONL rows in the same order. The script replaces the numeric URL path with a prefixed ID to avoid accidental matches for pure number queries. It uses a constant title, a uniform quality of 0.5 and a synthetic January 2100 timestamp so freshness age remains zero throughout the run. The experiment isolates lexical compression and ranking. Live quality estimation, variable page ages, network crawling and model inference are outside this test.

| Policy | What changes |
| --- | --- |
| `0.11-full` | Full 0.11 reference for ordered agreement |
| `0.12-full` | Full current writer and reader |
| `balanced` | Automatic Balanced selection, 896-byte soft target |
| `discovery` | Automatic Discovery selection, 640-byte soft target |
| `impact-exact` | Compact evidence at an 800-byte target with `SIFT_IMPACT_POSTINGS_BYTES=0` to keep all positions |
| `impact` | Automatic impact-priced selection at 800 bytes |
| `distilled` | The same writer with the teacher's term weights |

Every run forces staged ingestion, calls `pack`, runs the integrity check and verifies the document count. The script rejects a mutable tail or incomplete ingestion. The measured directory bytes include SQLite overhead, plus the fitted model for the distilled run. Live database bytes are reported separately. Relative model overhead changes with collection size.

## Queries

Five groups each contribute 2,000 distinct web queries from 2,000 distinct sources. Each source contributes to one group only. Sampling uses fixed seeds. The order of groups in the table determines eligibility for later groups.

| Group | Selection |
| --- | --- |
| Numeric | 2–12 ASCII digits and the nearest content word within eight positions, in source order |
| Single | One term present in 2–48 test web documents |
| Union | Two words each present in at most 20 test web documents, joined with OR |
| Phrase | Three consecutive ASCII words in quotes, including at least two content words |
| Conjunction | Two distinct source words, both required |

Content words contain 3–32 ASCII letters and exclude a fixed list of common words. Document-frequency limits control the cost of returning up to 100 complete hits and bias the sample toward narrower queries. The source may appear well below the top ten for ambiguous terms. The first 16,000 usable test passages come from archive order. These probes are generated, not a traffic sample.

Arabic questions are scored separately, using the optional [XQuAD](https://github.com/google-deepmind/xquad) fixture. Each question supplies up to eight filtered terms joined with OR, with its annotated passage as a positive. Identical adapted questions share the union of their positive IDs. This mixed index includes English distractors. Its scores can differ from those of the standalone Arabic comparison.

## Reading the output

The script emits one `QMETA12` line for the inputs and one `QUALITY12` line per policy. The saved JSON contains the same information in `meta` and `rows`. The benchmark fails if the full reader or any full-posting excerpt setting differs from the 0.11 ordered results through rank 100.

| Field | Definition |
| --- | --- |
| `metrics.web` | Aggregate over the 10,000 generated web probes only |
| `metrics.arabic` | Optional adapted Arabic questions only |
| `recall10`, `recall100` | Mean fraction of known positives found within each cutoff |
| `mrr10` | Reciprocal rank of the first known positive in the first ten, averaged with zero for misses |
| `ndcg10` | Mean binary-gain normalized discounted cumulative gain at ten |
| `overlap10` | Sum of shared top-ten URLs divided by all top-ten reference hits over the group |
| `ordered10` | Number of queries whose first ten URLs match in the same order, including identical empty responses |
| `strict_source_hits` | Number of the first 500 shuffled web probes that return the source in ten with evidence required |
| `web_ndcg10_per_kb` | Web nDCG@10 divided by total kilobytes per indexed document, using decimal kilobytes |
| `results_sha256` | Digest of all ordered results up to rank 100, including misses |

Known-source recall and nDCG on generated text measure source recovery. They cannot establish general user relevance. Compare against the [labeled retrieval tests](../benchmarks/suite/protocol.md) before selecting a policy.

## Timing

The Python client and its children share one logical CPU. Each policy gets a fresh process, one reader worker, and a persistent loopback HTTP connection. The server response cache is disabled and the client verifies no cache hits. Requests are lexical, with a limit of 100. Times include request handling, full hits, snippet construction and JSON decoding. The script records the first request separately, the first 1,000 calls, the entire first pass, and then the same first 1,000 queries replayed in order. It rejects a changed result on replay. A fresh reader can still use the operating system page cache. These timings describe process startup effects and reader reuse on this particular query mix. They should not be compared directly with a native top-ten ID benchmark.
