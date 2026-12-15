# Select a storage policy from real builds

[The tuning utility](../tools/tune15.py) compiles a representative sample several times and chooses a feasible allocation using graded relevance, verified body evidence, measured live bytes and CLI latency. Supply a JSONL page sample and a separate JSONL file of judgments. The sample is used for all builds. Queries and judgments never reach the compiler.

```sh
cargo build --locked --release --bin sift
python3 -I tools/tune15.py --binary target/release/sift \
  --sample sample.jsonl --judgments judgments.jsonl \
  --max-bpp 900 --trials 12 --repeats 3 --seed 1507 > plan.json
```

## Input

Sample rows use SIFT's usual JSONL fields. Use unique canonical HTTP(S) URLs, unique nonempty bodies and fixed timestamps. The tuner rejects incomplete imports, changed URLs and changes in ordered document fingerprints. Its sample limit is one million rows. Native compiler memory, vocabulary and token limits still apply. Use enough representative pages that fixed schema and dictionary costs resemble the intended deployment.

```json
{"url":"https://sample.example/solar","title":"Solar storage","text":"Solar panels charge batteries during daylight.","timestamp":1700000000}
{"url":"https://sample.example/wind","title":"Wind generation","text":"Turbines convert wind into electrical energy.","timestamp":1700000000}
```

Judgments map exact sample URLs to integer grades from 0 to 10. Unjudged URLs count as zero. Each query needs at least one positive. These two examples illustrate the format. A two-page store would be dominated by fixed overhead.

```json
{"family":"solar-storage","q":"solar","judgments":{"https://sample.example/solar":3}}
{"family":"wind-power","q":"wind","judgments":{"https://sample.example/wind":3}}
```

Keep variants, translations and paraphrases in the same family. The split also connects families sharing the same normalized request or a positive URL, transitively. After case folding, Unicode NFKC normalization and whitespace cleanup, each connected group belongs to exactly one side. The seeded group order reserves about one quarter for evaluation. At least two independent groups must remain. Scores average first within families and then across families. The corpus is shared, so this measures new query families on the same collection. It does not measure transfer to unrelated corpora.

## What gets optimized

The first four candidates cover a tight global vocabulary, a larger multilingual vocabulary, more body evidence and a broad vocabulary with fewer quotations. Additional candidates use a deterministic low-discrepancy sequence over document targets, term counts, title and URL term quotas, total supplemental bytes, phrase bytes, evidence bytes, vocabulary allocation and optional 32-byte Impact posting targets. All profiles use automatic tiers, Impact and a zero premium percentage. The utility clears inherited SIFT environment variables for child processes. It measures each newly compiled SQLite file directly.

A trial passes the hard sample cap only if

```text
(page_count - freelist_count) * page_size <= max_bpp * indexed_documents
```

The measured value must agree with the compiler's live byte count. Directory bytes and compiler payload components are reported separately. The cap excludes free pages, temporary working space, transient files, old stores, models and RAM. At most the current winner and one competing store survive between trials. They are deleted when tuning ends. If every candidate exceeds the cap, the CLI exits unsuccessfully and reports the smallest measured price. This is a finite search with 1–64 builds. A failed sweep does not exclude other possible configurations.

Feasible plans serve ordinary and strict lexical searches for the training families. Strict hits require verified spans. The default utility is

```text
0.50 * nDCG@10 + 0.20 * recall@100 + 0.30 * strict_nDCG@10
- 0.03 * live_bpp / max_bpp
- 0.02 * ln(1 + max(p95_ms, strict_p95_ms) / 50)
```

DCG uses exponential grade gain. Recall counts any positive grade. Strict recall is also reported. Use `--weights 0.5 0.2 0.3 0.03 0` to remove latency from selection while retaining the measurements. Latency includes process startup, local reads and output transfer for up to 100 results per invocation. It can fluctuate substantially. Repetitions add latency samples without adding weight to queries. Only the first result list per mode and query contributes relevance scores. Ties prefer fewer live bytes, then the earlier candidate.

The winning settings are frozen before running any held-out query. Inspect `winner`, its entry in `trials`, and `held_out` in the output. A small held-out set can be noisy. Repeatedly adjusting weights based on this report consumes the independence of the test set. Preserve a final unseen evaluation set for release comparisons.

## Reproduce the selected build

The JSON contains `build_args`, `build_env`, `search_env`, and copyable POSIX commands in `build_posix` and `search_posix`. Start in a clean environment with SIFT on PATH, `pages.jsonl` as input and no existing `./new-store`. The output contains aggregate metrics, compiler counters and hashes. Raw queries, judgments and results are excluded.

The default recipe uses exactly the measured settings. For a different deployment size, pass `--production-documents N` to scale the three byte budgets by document count, subject to the 128 MiB total and 64 MiB per-component maxima. A scaled recipe is an estimate. Check actual `compiler.live_bytes / compiler.documents` on the new store before deployment. Even unchanged flags can have different costs on different data.

```sh
python3 -I tools/tune15.py --self-test
python3 -I tools/tune15.py --self-test --binary target/release/sift
```

The offline test verifies connected groups, graded metrics, budget bounds and SQLite freelist exclusion. The native test adds two competing builds, ordinary and strict searches, held-out scoring and rejection of an impossible cap on a generated fixture. Fixture results are software checks only.
