# Impact indexing and full positional coverage

Use `--impact` on the writer to select text for search and text for citations separately. Existing stores remain readable without the option. Supply it again for each writer. An explicit JSON tier still bypasses all sparse policies.

| Goal | Writer settings | Consequences |
| --- | --- | --- |
| Full lexical coverage with short excerpts | `--impact` with `SIFT_IMPACT_POSTINGS_BYTES=0` | All body, title and URL positions remain searchable. A hit may fall outside the saved excerpt. |
| Automatic space tradeoff | `--impact` | An 800-byte soft target, shared feedback and separate evidence and posting allowances. Some terms may be omitted. |
| Fixed posting estimate | `--impact` with `SIFT_IMPACT_POSTINGS_BYTES=240` | Override the body posting estimate. Accepts 32 to 1,048,576. This is a cost estimate, with no per-page guarantee. |
| Prefer words learned from teacher searches | Add `SIFT_IMPACT_MODEL=./prior.json` | Give these terms extra weight in the excerpt and occurrence selectors. |

```sh
SIFT_IMPACT_POSTINGS_BYTES=0 sift --dir ./precise --impact --display-budget-bytes 128 import pages.jsonl
sift --dir ./precise pack
sift --dir ./precise search '"charging station"' --lexical
sift --dir ./precise search '"charging station"' --lexical --evidence-only

sift --dir ./small --impact --target-page-bytes 800 --premium-percent 3 import pages.jsonl
sift --dir ./small --impact stats
```

With a zero posting budget, capture quality and lexical coverage follow the default full writer. This enables the same ranking for the same documents, metadata, filters and lexical scoring. The display tier can change. Excerpt-dependent rerankers, evidence filters, tier filters, and admission under pressure can produce different results. Full postings can substantially exceed the mean page target.

## How the two selectors spend space

For automatic budgets, SIFT scales the target using observed live database bytes after 512 documents. Each scaled target supplies roughly three eighths for estimated body postings. The display allowance defaults to one seventh with a floor of 64 bytes. `--display-budget-bytes` overrides that allowance. A size probe prices actual compressed display bytes and the stored title. Schema pages, URL lengths, title and link data, vectors, compression ratios and batch schedules can dominate the final size.

**Search.** Short bodies that fit the posting estimate retain every occurrence. For longer bodies, reserve a contiguous opening for phrases, then consider up to 1,024 hashed spellings anywhere else in the source. Prefer identifiers with both letters and digits, apply an optional teacher weight, and scale by local self-information and a bounded log-frequency bonus. The estimator charges for a first posting, punctuation-delimited subwords and long spellings. Later positions cost slightly less.

The next occurrence of a term competes for space according to the increase in saturated frequency per estimated byte. For $f(j)=j/(j+1.2)$ the difference $f(j)-f(j-1)$ is proportional to $1/((5j+6)(5j+1))$. A heap spends the budget in order of estimated marginal benefit, allowing at most sixteen extra occurrences per spelling. A second pass checks spelling and emits actual occurrences in source order. A reserved gap marker prevents phrases from crossing omitted words. Hash collisions, raw spelling differences and this approximation of SQLite token boundaries can affect selection. The retained stream determines frequencies and document lengths for BM25.

**Citation.** Independently score windows in the first 32 KiB, favoring distinct terms, teacher priorities and title reuse. Keep one original source slice of at most 1,536 bytes. The selector checks the next character at the 32 KiB boundary. A body with no complete word in the allowed window can have an empty excerpt. An excerpt can include words omitted from the sparse lexical stream, and search can find a word outside the excerpt. Use `--evidence-only` when a quotation must cover the query. With lexical exclusions, strict mode skips rows with incomplete postings. Rows with a complete lexical stream retain normal negative-query behavior.

The sparse and premium counters are shared with [Discovery](density.md) and [Balanced](balanced11.md). Complete postings with a reduced display use ordinary class 0 and do not consume the sparse counters. The premium ledger can fund complete text and all postings for eligible automatic captures. Explicit zero posting budget bypasses that ledger.

## Distill a local ranking prior

Train on an offline, fully indexed teacher collection with an independent set of queries. Pin a training split before tuning. Leave evaluation documents and queries out of training. One UTF-8 query per line, up to 16 distinct plain terms. The trainer removes punctuation and boolean operators, lowercases, sorts, and deduplicates terms. It handles a query as a flat OR. Do not supply private query logs for a model you plan to share. The artifact contains readable term strings.

```sh
python3 -I tools/distill.py --sift ./target/release/sift --dir ./teacher \
  --train-queries train.txt --holdout heldout.txt --out prior.json
SIFT_IMPACT_MODEL=./prior.json sift --dir ./student --impact import pages.jsonl
```

The [training tool](../tools/distill.py) refuses sparse teachers, changes to the teacher during training and overlaps with a supplied holdout after normalization. The holdout check detects matching term sets, not paraphrases or shared source documents. The operator controls the document split. Training can require one lexical search per distinct query plus another for each single-term ablation. All searches run locally with optional model settings cleared.

For a query, the teacher's top ten supply a gain based on lexical score and reciprocal rank. Dropping a term and rerunning the search measures the loss in normalized discounted gain against those original results. Repeated queries add proportionally to demand. Log-scaled summed loss produces an unsigned 8-bit priority per term. Training limits the table to 4,096 terms and 256 KiB serialized. Unseen terms retain the built-in scoring rule. No model service or inference is needed during crawling.

The writer loads the model once and includes a canonical digest of the priorities, lexical setting and format version in each automatic-tier capture signature. A retrained file takes effect after restarting the writer and reimporting or revisiting content. Old postings never recover omitted terms without a new capture. Evaluate untrained and trained policies at matched actual size using unseen queries. Measure ranking agreement separately from human relevance and verifiable citation coverage.

```sh
cargo test --locked --release --test impact12
python3 -I tests/distill12.py ./target/release/sift
```
