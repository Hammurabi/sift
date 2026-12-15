# Ranking and exploration

## Try a four-page graph

The sample contains three independent sites linking to a storage guide. The guide links back to a field report. Use a fresh directory for reproducible scores.

```sh
sift --dir ./demo import docs/graph.jsonl
sift --dir ./demo rank --iterations 50
sift --dir ./demo inspect https://energy.example/storage
sift --dir ./demo search storage --explore
```

Every import computes page signals. `rank` rebuilds graph scores on demand. Run it after a meaningful batch of additions, replacements or removals. This is a writer operation. Schedule it separately from ingest and leave room for scratch tables and the write-ahead log. Readers can continue using the last committed snapshot. Scores can lag changes until the next rebuild.

## Automatic updates

Every six hours by default the automatic service builds a bounded in-memory graph. It reads up to **12,500** recently indexed link sources, resolves up to **200,000** stored links and includes matching target pages even when they have no links of their own. Small collections include isolated records too. The update uses at most 20 iterations and publishes in batches of 128 rows. Each write checks the document ID and URL fingerprint to avoid applying an old score to a replacement.

This is an approximation on larger collections. Omitted sources contribute no outgoing votes during the calculation. Pages outside the working graph retain their previous score. Queries can see a mixture of older and newer scores during publication. A later automatic pass can update them. For a consistent full-graph rebuild use `rank` during a quiet period. The old scores and incoming votes depend on actual stored links. CCI and WET alone do not provide these links.

## How authority works

Skim extracts followed public links from pages it can index. Discovery hints such as sitemaps never become votes. Each source retains up to 16 outgoing targets selected deterministically, with preference for other hosts. Each edge costs 17 bytes before SQLite overhead, comprising a 128-bit target fingerprint and one byte of weight. These fingerprints let a target arrive later or change its internal document ID. Resolved cross-host links receive weight 4 and same-host links weight 1. We normalize weights within each source. A host boundary is a useful heuristic, and a weak defense against coordinated spam.

The rebuild uses a damped random walk with damping 0.85 and uniform redistribution from dangling pages. Explicit rebuilds use RAM for up to 16 link sources per MiB of the configured target, capped at 12,500 sources. Larger graphs alternate between two SQLite scratch tables in the store. Both paths preserve the full graph. They stop at the requested iteration limit or when mean mass change falls below 1e-9. Unchanged stored scores need no update. For raw probability `p` and `N` documents, a connected document receives `N·p / (1 + N·p)`. A page at mean mass scores 0.5. Isolated pages get 0. No global web graph is implied.

**WET contains extracted text and limited metadata.** It does not contain a reliable outgoing link graph. Archive pages can acquire incoming votes from other sources. Live HTML or JSONL records with a `links` array provide outgoing votes. JSONL should contain absolute HTTP(S) URLs that are eligible to be followed. The importer accepts a bounded set of links. Old records can be reimported to recover page features and links.

## What SEO means in this engine

The SEO number is an inspectable on-page heuristic. It is separate from authority and from factual reliability. `inspect` reports which signals were present. Short snippets never have to stand in for the original document when recomputing these signals.

| Signal | Points |
| --- | ---: |
| Descriptive title distinct from URL and opening text | 22 |
| Description between 30 and 320 characters | 12 |
| HTTPS | 8 |
| Short URL with few query parameters | 10 |
| Declared language | 5 |
| At least 240 alphanumeric characters | 23 |
| Vocabulary variety in the opening words | 20 |

Divide by 100 for the stored score. Tokenization and language affect these heuristics. In particular, languages with little whitespace can score differently. Avoid using this score as an admission rule. The relevance multiplier adds up to 8% for page quality, 4% for capture freshness, 3% for SEO and 5% for local authority. Filter-only browsing uses capture order.

## How SIFT chooses a passage

The snippet selector scans the retained text for up to eight distinct query anchors, prioritizing longer terms. Within a 300-character window it rewards whole words, phrases and coverage of different terms. A tighter cluster wins a tie. Repeating the same term cannot earn the score of multiple distinct matches. A query for `solar storage` can therefore show a paragraph where the terms occur together even if a header repeats “storage” many times.

A bounded ring of positions maps matching characters back to the original text. Matching ignores Arabic vocalization and tatweel and handles case changes without rewriting the displayed passage. Each snippet is a contiguous excerpt with ellipses where text was omitted. If the matched text falls outside the retained portion, SIFT can only show the retained opening. The selector changes which evidence is displayed. BM25 still uses the complete indexed text.

## How Explore changes the result set

The ordinary search path computes a bounded candidate window and orders just the needed prefix. For hybrid queries, lexical and semantic ranks combine using reciprocal rank fusion. If a model reranker is configured, SIFT can rescore up to 30 hits.

Explore works over that same leading window, after reranking. It fixes the strongest hit. It removes query terms from candidate text, weights titles twice and builds normalized TF-IDF vectors from retained text. It combines text similarity, same-host similarity and a diagonal regularizer into a positive semidefinite matrix. The resulting kernel is

```text
K = (0.85 × text cosine + 0.15 × same host + 0.12 × identity) / 1.12
```

A pivoted Cholesky update measures how much of each remaining direction is unexplained by the selected pages. The selection score combines this residual with a rank prior and query-term coverage. A page can move up at most six places. Explore preserves filter constraints and the first hit. A different angle does not prove that two sources are independent or correct. Use the ordinary order for navigational lookups and compare both modes for broad research questions.

No additional per-document embeddings are required. The reported scores describe relevance before the Explore permutation. Their order can therefore differ from display order.

## Compression without dropping phrase search

SIFT computes document frequencies and average length across all live segments and the pending FTS5 tail. Title, body and URL frequencies use weights 5, 1 and 0.4. A packed posting records exact positions for every indexed field. The [packed index](index.md) can migrate those positions from an existing directory with `sift --dir ./sift-data pack`.

The vector reader keeps the same asymmetric similarity score. Exhaustive scans visit each row once, and the selection step partitions candidates at the requested cutoff before sorting the winners. Equal scores still prefer the smaller document ID.

### Earlier FTS5 layout

New stores put body text in the first FTS5 column. [SQLite's position-list format](https://www.sqlite.org/fts5.html#the_fts_index) omits a column marker for that column. SIFT remaps BM25 weights to keep title, body and URL weights at 5, 1 and 0.4 respectively. Existing stores keep their physical order. The packer reads fields by name, so it can migrate either column order.

In an [isolated comparison of 10,000 WET conversion records](https://github.com/Hammurabi/sift/actions/runs/49242274197), changing the order cut the optimized FTS data payload from 38,942,122 to 32,040,408 bytes. The 41 test queries returned identical ordered document IDs and BM25 scores. This measures the FTS payload alone. Metadata, page signals, graph edges, vector keys and SQLite overhead are separate costs.
