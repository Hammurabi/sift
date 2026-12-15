# Judged retrieval and spelling robustness

[The evaluator](../benchmarks/judged15.py) compares six search configurations on the BEIR SciFact test split. Its relevance scores come from supplied test judgments. The Common Crawl URL-overlap benchmark measures agreement with another SIFT configuration. Keep those results separate.

## Run

Use Python 3.11 or later on a Linux host with `pidfd_open`, `memfd_create` and SQLite. Ubuntu 24.04 is the CI target. The Python harness uses only the standard library.

```sh
cargo build --locked --release --bin sift
python3 -I benchmarks/judged15.py --self-test
python3 -I benchmarks/judged15.py target/release/sift
```

The runner uses [the existing download helper](../benchmarks/suite/corpus.py) for the [original BEIR archive](https://public.ukp.informatik.tu-darmstadt.de/thakur/BEIR/datasets/scifact.zip). The expected ZIP SHA-256 is `536e14446a0ba56ed1398ab1055f39fe852686ecad24a6306c80c490fa8e0165`, recorded in [the 0.12 replay](measurements-0.12.json). The fallback uses pinned BeIR mirror revisions with checksummed document and query files. It also checks the positive label projection against the earlier query manifest. To run offline, pass the original archive with `--archive /path/to/scifact.zip`. A mismatch stops the run.

## Protocol

1. Keep all 5,183 corpus IDs and all 300 test queries. Use the original abstract as the body and the paper title as the title. Give each record a synthetic URL, a shared timestamp, quality 0.5 and language `en`. SIFT retains its ordinary title cleaning and length limits. A blank or whitespace-duplicate abstract receives a unique trailing token so each external ID can be retrieved. The report counts those adjustments.
2. Build each store from the same JSONL document stream. No queries or judgments go into the compiler. Compare the indexed URL set and ordered hash of URL and normalized body digest in every store. Translate each returned URL back to its original BEIR ID before scoring. A repeated or unknown URL fails the run.
3. Derive a lexical disjunction from each claim. Normalize Unicode to NFC, lowercase, extract alphanumeric words, discard the fixed stop list and terms over 80 UTF-8 bytes, then keep up to 12 distinct words in order. Disjunction avoids requiring every claim token to appear in an abstract. These transformations differ from the clipped passages and eight-term query preparation used in earlier SIFT engine comparisons.
4. Repeat with one deterministic spelling error per claim. Transpose two neighboring internal characters in the longest eligible term, preferring the center. If none qualify, append an `x` to the first token. Test all 300 perturbed queries with their original labels. The test measures robustness to a particular synthetic perturbation. It gives no estimate of real user typo rates.
5. For each configuration, run a clean pass and a perturbed pass with the same seeded query order. Each request is a separate CLI process asking for at most 100 results using `--lexical`. The expanded configuration changes the reader setting only. It can affect clean queries as well.

| Report key | Writer | Reader |
| --- | --- | --- |
| `full` | Full positional postings with automatic display tiers | Ordinary lexical |
| `impact256` | Impact with a 256-byte target | Ordinary lexical |
| `wide14` | Impact 512 with 8,192 reference terms, two champions per term, joint, phrase and excerpt budgets from [0.14](release14.md) | `SIFT_CHAMPIONS=1` |
| `compiled15` | `--impact --target-page-bytes 256 compile INPUT --terms 8192 --tier auto` | `SIFT_CHAMPIONS=1` |
| `expanded15` | Shares the compiled store | Also enables `SIFT_EXPAND=1` |
| `tail15` | Impact 256 with 8,192 main and up to 57,343 additional infrequent terms. A 12 MB supplement with field, phrase and supplemental passage budgets disabled | `SIFT_CHAMPIONS=1` |

The tail experiment reallocates space to single-word retrieval and changes several writer settings. It is an exploratory follow-up after the first five results. Its comparison with the default cannot isolate the effect of pooling alone. These are configurations of the binary supplied to the evaluator. The Wide baseline incurs a separate full reference build, measured under `full`. The byte target is a soft writer parameter. Compare the live store sizes when interpreting the quality tradeoff.

## Reading the report

The final line starts with `JUDGED15` followed by one JSON object. The object contains hashes, input counts and aggregate metrics. The temporary corpus and stores are removed. A missing positive receives zero credit and every query contributes equally to the mean. As in standard pooled evaluation, unjudged papers receive zero gain, so a relevant but unlabeled paper can be missed by these metrics.

| Field | Meaning |
| --- | --- |
| `ndcg10` | Sum of binary gains divided by log base 2 of rank plus one through position ten, normalized by the best possible result for that query |
| `mrr100` | Mean reciprocal rank of the first positive through position 100, zero on a miss |
| `recall100` | Mean fraction of each claim's positives returned in the top 100 |
| `success10`, `empty` | Fractions with at least one positive in the top ten, and with no hits |
| `ndcg10_vs_full`, `ndcg10_vs_unexpanded` | Mean paired difference and 95% percentile interval from 2,000 paired query bootstrap samples with seed 15057. The second comparison isolates expansion on the same store. |
| `p50_ms`, `p95_ms`, `p99_ms` | Nearest-rank process wall time including startup, opening the index, retrieval, output and exit. JSON parsing in Python is excluded. File caches can stay warm. |
| `cpu_s`, `peak_rss_kib` | Sum of user and system CPU time, and largest individual process RSS high-water mark from Linux wait4. A process may inherit memory at startup. |
| `kernel_write_bytes` | Kernel output-block count multiplied by 512. The value cannot establish physical SSD writes, device amplification or deferred writeback. |
| `docs_per_second` | Indexed documents per cumulative CLI build second, including packing and any supplementary compilation. Excludes fetching, preparing the input, integrity checks and any separate reference build. |
| `live_bpp`, `directory_bytes` | Live SQLite bytes per document excluding the freelist, and total apparent file lengths in the store directory after checking it |

The runner pins one logical CPU. Treat single-run process timings as end-to-end CLI observations. Use a persistent serving benchmark for throughput or production latency. Paired bootstrap intervals describe variability among these test claims and do not account for hardware variability or related claims about the same paper.

## Provenance

[SciFact](https://github.com/allenai/scifact) by Wadden et al. (2020), distributed for retrieval through [BEIR](https://github.com/beir-cellar/beir) by Thakur et al. (2021). The [source terms](https://github.com/allenai/scifact/blob/master/LICENSE.md) cover claims under CC BY 4.0 and abstracts under ODC-By 1.0.
