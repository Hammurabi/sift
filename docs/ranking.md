# Ranking and exploration

## Try a four-page graph

The sample contains three independent sites linking to a storage guide. The guide links back to a field report. Use a fresh directory for reproducible scores.

```sh
sift --dir ./demo import docs/graph.jsonl
sift --dir ./demo rank --iterations 50
sift --dir ./demo inspect https://energy.example/storage
sift --dir ./demo search storage --explore
```

SIFT computes page signals during ingestion. Run `rank` after a meaningful batch of additions, replacements or removals to recompute local authority across the entire graph. Schedule this writer operation separately from ingest and leave room for scratch tables and the write-ahead log. Readers can continue using the last committed snapshot.

## When a page changes

SIFT compares the canonical URL, title and whitespace-normalized body digest. When all three match an existing page, an accepted update can keep its ID and lexical postings. For example, a page that changes only its outgoing links keeps its search positions. SIFT updates the link sample, preserves the previous PageRank and incorporates the new votes at a later graph refresh. An otherwise identical capture with a newer timestamp needs only a timestamp change. A changed title or body requires new postings.

## Automatic updates

Every six hours by default the automatic service builds a bounded in-memory graph. The [RAM target](operations.md#memory-budget) allows up to 16 link sources per MiB, capped at **12,500 sources** and **200,000 outgoing links** per pass. The graph includes matching targets even if they have no links of their own. Collections that fit entirely within the source limit also include isolated pages.

| Available link sources | How a refresh works |
| --- | --- |
| At or below the limit | Read all link sources and run the same uniform-start iteration as an explicit in-memory rebuild. |
| Above the limit | Reserve one quarter of the slots for the newest source IDs and use the remainder to walk older IDs in descending order. Save the cursor after publication and wrap around at the oldest source. |

For example, `--ram-mb 256` allows 4,096 sources. On a larger graph, each pass reads the newest 1,024 sources and up to 3,072 older ones. The cursor survives restarts. An interrupted pass may replay the same window.

The sampled solver recovers an initial mass from each previous score `s` using `s / (1 - s)`. New pages start at unit mass before normalization. The first iteration measures the difference between that estimate and one PageRank step. Later iterations propagate the differences along outgoing edges, including a uniform correction for dangling pages. Changes below `1e-12` per source can skip propagation. Positive score changes of at most `1e-9` avoid a database write on this path.

Live updates run for up to 20 iterations and publish in batches of 128 rows. Each write checks the document ID, URL fingerprint and previously read score. For sampled source rows it also checks that the outgoing links still match. If a concurrent edit invalidated the row, the next refresh can reconsider it.

**Live authority is approximate on larger collections.** Omitted sources contribute no outgoing votes during that calculation. Pages outside the working graph retain their previous score, including old targets that have lost their last incoming link. Queries can see a mixture of older and newer scores during publication. Use `rank` during a quiet period to recompute all scores and clear obsolete ones in a single transaction.

## How authority works

Skim extracts followed public links from pages it can index. Discovery hints such as sitemaps never become votes. Each source retains up to 16 outgoing targets selected deterministically, with preference for other hosts. Each inline edge costs 17 bytes before SQLite overhead, comprising a 128-bit target fingerprint and one byte of weight. A repeated list of four or more targets can share the same weighted edges through a 17-byte reference. [Storage and lifetime](release11.md#link-sets-and-document-identity) explain when sharing pays off. These fingerprints let a target arrive later or change its internal document ID. Resolved cross-host links receive weight 4 and same-host links weight 1. We normalize weights within each source. A host boundary is a useful heuristic, and a weak defense against coordinated spam.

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

A bounded ring of positions maps matching characters back to the original text. Matching ignores Arabic vocalization and tatweel and handles case changes without rewriting the displayed passage. Each snippet is a contiguous excerpt with ellipses where text was omitted. BM25 uses the complete indexed text, so the match may fall outside the retained excerpt.

To audit the text behind a hit, run `sift --dir ./demo search storage --evidence`. SIFT can return up to three non-overlapping spans of retained text with UTF-8 byte offsets. The spans can cover terms in different paragraphs. Keep them separate when quoting. The digest identifies the whitespace-normalized body, and the offsets refer to the retained text.

Use `--evidence-only` to require coverage of the positive query expression in retained body spans before pagination. This can yield fewer hits and requires checking additional candidates. Compact records are excluded because their display text may be a publisher description. A matching title or URL alone cannot verify a quotation from the body.

## How Explore changes the result set

The ordinary search path computes a bounded candidate window and orders just the needed prefix. For hybrid queries, lexical and semantic ranks combine using reciprocal rank fusion. If a model reranker is configured, SIFT can rescore up to 30 hits.

Explore runs after any model reranking. It keeps the first hit fixed and diversifies up to 30 results. It compares title and snippet terms, ordered word sequences, host names and groups of overlapping excerpts. This reduces the chance of seeing the same article from several mirrors before a different perspective.

### Reading source groups

When two or more snippets overlap substantially, their results can share a positive integer `source_group`. The label belongs to the current Explore window. It can change with the query or ranking, and a matching group member can appear on a different results page.

SIFT compares sets of distinct four-word sequences from each snippet. A group needs at least five shared sequences and a Dice similarity of at least 0.75, calculated as twice the intersection size divided by the sum of both set sizes. Each new member must meet the threshold against the first representative. This prevents a chain of partial matches from joining two unrelated excerpts.

The label indicates similar wording. Shared templates can produce false matches, and short excerpts or paraphrases can conceal copies. Neither the label nor its absence establishes authorship, independent corroboration or factual accuracy.

### The diversification score

The greedy selection maximizes the increase in a relevance-weighted log determinant among eligible candidates. The similarity calculation uses a positive semidefinite Gram matrix. Each page divides its feature weight as follows.

| Feature | Weight |
| --- | ---: |
| Host identity | 0.15 |
| Normalized, rarity-weighted four-word sequences when at least five distinct sequences are present | 0.22 |
| Shared excerpt group when assigned | 0.18 |
| Normalized TF-IDF after removing query terms and giving title words twice the weight of snippet words | Remaining weight |

For each feature, multiply the similarity by the geometric mean of the two pages' weights. Add 0.12 to each diagonal entry and divide the matrix by 1.12. A pivoted Cholesky update measures how much of each remaining direction is unexplained by the selected pages. The selection score combines this residual with a rank prior and query-term coverage. A page can move up at most six places. Explore preserves filter constraints and the first hit.

No additional per-document embeddings are required. The reported scores describe relevance before the Explore permutation. Their order can therefore differ from display order.

## Compression without dropping phrase search

SIFT computes document frequencies and average length across all live segments and the pending FTS5 tail. Title, body and URL frequencies use weights 5, 1 and 0.4. A packed posting records exact positions for every indexed field. The [packed index](index.md) can migrate those positions from an existing directory with `sift --dir ./sift-data pack`.

The vector reader defaults to asymmetric similarity. Exhaustive scans visit each row once, and the selection step partitions candidates at the requested cutoff before sorting the winners. Equal scores prefer the smaller document ID. [Binary projections](projections11.md) describes the optional learned transform, variable-width codes and Hamming similarity. With `SIFT_VECTOR_MODE=rerank`, a text query scores only vectors in the lexical candidate window. The optional cross-encoder still runs after rank fusion.

### Earlier FTS5 layout

New stores put body text in the first FTS5 column. [SQLite's position-list format](https://www.sqlite.org/fts5.html#the_fts_index) omits a column marker for that column. SIFT remaps BM25 weights to keep title, body and URL weights at 5, 1 and 0.4 respectively. Existing stores keep their physical order. The packer reads fields by name, so it can migrate either column order.

In an [isolated comparison of 10,000 WET conversion records](https://github.com/Hammurabi/sift/actions/runs/49242274197), changing the order cut the optimized FTS data payload from 38,942,122 to 32,040,408 bytes. The 41 test queries returned identical ordered document IDs and BM25 scores. This measures the FTS payload alone. Metadata, page signals, graph edges, vector keys and SQLite overhead are separate costs.
