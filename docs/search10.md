# Search during ingestion

## Choosing results

```sh
sift --dir ./web search 'solar cells lang:en,ar category:research,news prefer:recent'
sift --dir ./web search '"solar cells" -jobs -lang:fr,de' --lexical --evidence-only
```

The same operators work in the API's `q` field.

* `lang:en,ar` accepts either stored language tag. `-lang:fr,de` excludes both. Each list takes up to 16 exact tags. Use the codes in your source, such as `eng` for some Common Crawl feeds.
* `prefer:recent` raises the score of recently captured pages inside the retrieval window. The extra multiplier is `1 + 0.6 / (1 + age_in_days / 2)`. A new capture gets a 60% boost, a two-day-old capture 30%, and a ten-day-old capture 10%. This uses the stored capture timestamp. Publication time can be much earlier. The preference leaves metadata-only browsing in its existing newest-first order. Without the operator, normal relevance scores are unchanged.
* `--evidence-only` requires positive matches in retained body text. A publisher summary, title, URL or isolated discovery keyword cannot supply body evidence. A quoted phrase requires identical spelling. Always check the returned spans against the claim you intend to support.

Discovery pages may have only selected terms in their positional index. A reserved position separates nonadjacent runs so a quoted phrase cannot bridge a gap. Search and suggestions reject the reserved U+F8FF character. Ordinary negative terms test the indexed words. For a strict evidence query with a negative term, SIFT omits sparse discovery pages because an omitted word could violate the exclusion. Metadata exclusions such as `-site:example.org` still apply normally.

## One directory, many windows

Each pending document needs an eight-byte ID and a four-byte length in the reader's directory. A long document costs the same directory space as a short one. Keyword frequencies accumulate directly against those IDs. Phrase and prefix searches resolve whole documents in windows of up to 4,194,304 tokens. Each window releases its positions after producing frequencies. SIFT combines those frequencies before scoring, so sealed and pending results use the same document frequencies and mean length.

The directory still has a 65,536-document limit and shares a memory allowance with deletion masks and frequency caches. Beyond either limit, the exact streaming path takes over. This design adds no index files, writes, checkpoints or request-triggered merges. A broad positional query can still be expensive because SQLite can revisit the same vocabulary range for several windows.

## Which candidates deserve a read?

A strict query might find adequate evidence in the first ten hits, or only after a thousand misses. The packed lexical path keeps the original 1,101-candidate retrieval window. It visits higher score bounds first and holds fully scored pages in a heap. A page can be checked for evidence once its score strictly exceeds every unseen upper bound. Ties resolve by ascending document ID. Verification stops after finding enough supported pages for the requested range and one lookahead result. A failed verification consumes no page slot. The display and evidence readers reuse the same excerpt offsets.

The upper bounds depend on the standard rank multiplier. Explicit recency, vector fusion and caller-managed transactions use the exhaustive ranking path for strict verification. Exhaustive here still means the candidate window. The `candidates` count reports retrieval before body verification. Use `has_more` to paginate.

Repeated scalar metadata filters can also share work. After 48 probes in a 256-ID range, a query builds a 256-bit eligibility mask for that range. The query keeps up to 256 such masks and checks the ID range on every lookup. URL expansion and category classification avoid speculative page scans. No query-specific masks survive across requests.

## Vector recall under filters

| Request | Exact scoring | Above the threshold |
| --- | --- | --- |
| Plain vector or hybrid | Up to 4,096 codes | Six indexed bands, up to 96 rows per probe |
| With metadata restrictions | Up to 16,384 codes | Six indexed bands, up to 192 rows per probe |
| Structured query with an explicit vector | All available codes in the lexical window | Same rule at any collection size |

Filtered retrieval counts only accepted neighbors toward the 1,101-hit semantic window. This lets a language or site with few pages survive a large set of excluded neighbors. Probing is approximate above the indicated thresholds. Even an exact scan here scores the stored binary codes, which differ from full-precision embeddings.

## Regression checks

```sh
cargo test --locked --release --lib live_directory_spans_multiple_token_windows
cargo test --locked --release --lib reader_preserves_window_and_observes_committed_rank_changes
cargo test --locked --release --lib semantic_filter_and_structured_ranking_survive_global_truncation
cargo test --locked --release --lib filter_range_reuse_respects_gaps_and_tag_collisions
cargo test --locked --release --lib strict_exclusions_require_complete_lexical_coverage
```

The directory test uses actual FTS-style length headers with synthetic padding counts. The ranking test compares results to exhaustive evaluation in a caller-managed transaction, including deep pages and rank changes. The vector fixture places the sole eligible page in the middle of 5,000 identical codes. These are correctness checks. Throughput depends on the corpus, cache state and workload.
