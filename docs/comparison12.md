# SIFT 0.12 and other search engines

[Method and reproduction](../benchmarks/suite/protocol.md) · [Source metadata, hashes and raw results](measurements-0.12.json) · [Earlier SIFT comparisons](comparison11.md)

One serial client on one logical CPU. Each dataset runs on its own machine. The web test uses 100,000 English Common Crawl passages and 240 known-hit queries. The science and Arabic tests use separate, adapted relevance judgments. The tables group results by architecture and coverage. A dash marks a missing or inapplicable measurement.

**Full postings with shorter excerpts.** SIFT exact + excerpt used 867.6 bytes per web passage (58.4% of the default’s 1,484.4). It kept every indexed position and shortened 66 of 66 sampled bodies. It matched the default’s aggregate scores on both labeled tests. A matching term can lie outside the saved text. [Citation and ranking checks](quality12.md)

The exact row uses `--impact` with `SIFT_IMPACT_POSTINGS_BYTES=0`. The ordinary [impact policy](impact12.md), balanced and discovery can drop occurrences. The tokens row keeps the entire display text. All five variants enable the token codec. The web speed probes carry no relevance judgments.

## Web storage

The uncompressed TSV contains 143,529,808 bytes, including 139,352,018 body bytes, 22,169,252 body tokens and 12,611,806 distinct term–document pairs. Each passage has a synthetic URL, constant title and at most 1,536 normalized UTF-8 body bytes. Original HTML, arbitrary URLs and crawler state would change the budget.

![Storage and indexing](suite12-storage.svg)

Logical file lengths include the display copy. Input/store above 1 means the store is smaller than its TSV. The field check counts exact matches on a deterministic sample after reopening. A shortened body counts as a field mismatch even when every term remains indexed. PISA includes a separate compressed display database. Typesense rebuilds a search index in RAM.

| Engine | MiB | B/doc | Input/store | Index MiB | Proxy MiB | Bits/token | Bits/pair | Exact fields |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.10 | 144.20 | 1,512.0 | 0.95 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SIFT 0.11 | 141.66 | 1,485.4 | 0.97 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SIFT 0.12 | 141.57 | 1,484.4 | 0.97 | 45.29 | — | 17.14 | 30.12 | 66/66 |
| SIFT + tokens | 124.09 | 1,301.2 | 1.10 | 45.29 | — | 17.14 | 30.12 | 66/66 |
| SIFT exact + excerpt | 82.74 | 867.6 | 1.65 | 45.29 | — | 17.14 | 30.12 | 0/66 |
| SQLite FTS5 | 235.41 | 2,468.5 | 0.58 | 60.44 | — | 22.87 | 40.20 | 66/66 |
| Lucene | 102.19 | 1,071.5 | 1.34 | — | — | — | — | 66/66 |
| Tantivy | 133.70 | 1,402.0 | 1.02 | — | 55.48 | — | — | 66/66 |
| PISA + fields | 115.32 | 1,209.2 | 1.19 | 46.91 | — | 17.75 | 31.20 | 66/66 |
| Elasticsearch | 127.68 | 1,338.8 | 1.07 | — | — | — | — | 66/66 |
| Meilisearch | 1,899.16 | 19,914.1 | 0.07 | — | — | — | — | 66/66 |
| Typesense | 287.47 | 3,014.3 | 0.48 | — | — | — | — | 66/66 |
| Vespa | 286.39 | 3,003.1 | 0.48 | 113.56 | — | 42.97 | 75.53 | 66/66 |
| SIFT balanced | 93.81 | 983.7 | 1.46 | 43.14 | — | 16.33 | 28.70 | 3/66 |
| SIFT impact | 67.90 | 712.0 | 2.02 | 28.91 | — | 10.94 | 19.23 | 4/66 |
| SIFT discovery | 56.95 | 597.2 | 2.40 | 10.46 | — | 3.96 | 6.96 | 4/66 |

Index subtotals count different structures. SIFT includes packed and FTS trees, SQLite its FTS trees, Vespa its ready index and PISA a static index without positions. Bits use these subtotals divided by normalized input counts. SIFT also indexes title and URL information. Sparse policies may omit input terms. The proxy subtracts identifiable field files and still includes metadata and IDs. Opaque files stay unsplit.

PISA used 21.31 MiB for postings, 9.37 MiB for the lexicon, 16.23 MiB for WAND data and 68.41 MiB for fields.

## Web retrieval

![Warm retrieval](suite12-search.svg)

Top ten external IDs, including client overhead. SQLite runs in process. SIFT, Tantivy, Lucene and PISA use pipes. The four services use loopback HTTP. Lucene and Tantivy read stored IDs. SIFT uses its packed BM25 reader with no second-stage features. The three warm rates are separate passes, followed by their median. Latencies pool the three passes. Hit queries are nonempty responses in the first warm pass.

| Engine | Passes in queries/s | Median/s | p50 ms | p95 ms | p99 ms | Hit queries | IDs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.10 | 2,038 / 2,038 / 2,021 | 2,037.9 | 0.463 | 0.948 | 1.324 | 240/240 | 2258 |
| SIFT 0.11 | 5,392 / 5,458 / 5,442 | 5,442.1 | 0.148 | 0.568 | 0.858 | 240/240 | 2258 |
| SIFT 0.12 | 5,442 / 5,484 / 5,512 | 5,483.7 | 0.150 | 0.548 | 0.850 | 240/240 | 2258 |
| SIFT + tokens | 5,363 / 5,501 / 5,448 | 5,448.2 | 0.151 | 0.538 | 0.831 | 240/240 | 2258 |
| SIFT exact + excerpt | 5,514 / 5,576 / 5,566 | 5,566.1 | 0.147 | 0.539 | 0.837 | 240/240 | 2258 |
| SQLite FTS5 | 147 / 147 / 147 | 147.3 | 2.489 | 31.418 | 55.599 | 240/240 | 2258 |
| Lucene | 201 / 280 / 360 | 280.0 | 2.811 | 7.613 | 11.100 | 240/240 | 2258 |
| Tantivy | 6,224 / 6,268 / 6,251 | 6,251.4 | 0.141 | 0.341 | 0.515 | 240/240 | 2258 |
| PISA + fields | 16,405 / 16,678 / 16,867 | 16,678.0 | 0.037 | 0.191 | 0.371 | 240/240 | 2258 |
| Elasticsearch | 195 / 261 / 286 | 260.7 | 3.494 | 7.958 | 10.802 | 240/240 | 2258 |
| Meilisearch | 255 / 255 / 252 | 254.8 | 3.915 | 4.363 | 4.555 | 240/240 | 2263 |
| Typesense | 401 / 403 / 391 | 401.2 | 1.441 | 8.965 | 15.826 | 240/240 | 2258 |
| Vespa | 98 / 123 / 134 | 123.1 | 7.185 | 17.479 | 23.544 | 240/240 | 2258 |
| SIFT balanced | 5,524 / 5,574 / 5,598 | 5,573.6 | 0.147 | 0.533 | 0.795 | 240/240 | 2258 |
| SIFT impact | 6,773 / 6,841 / 6,854 | 6,840.9 | 0.121 | 0.392 | 0.566 | 240/240 | 2242 |
| SIFT discovery | 10,550 / 10,702 / 10,751 | 10,702.5 | 0.074 | 0.228 | 0.318 | 236/240 | 2186 |

### Local readers after 10,080 warm-up searches

![Long warm-up](suite12-steady.svg)

The rotation keeps 11 pipe readers open. Each reader occupies every timing slot once. Each round uses the same shuffled 1,200 probes for all 11 readers. Rates show the median and range across 11 rounds. Percentiles pool 13,200 calls per reader. The fixture and hit counts match the short run. Compare within this table. Its machine, memory pressure and warm-up can differ from the sequential run.

| Reader | Median/s | Range/s | p50 ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.10 | 2,139.3 | 2,112–2,167 | 0.443 | 0.940 | 1.280 |
| SIFT 0.11 | 5,433.9 | 5,409–5,450 | 0.150 | 0.561 | 0.834 |
| SIFT 0.12 | 5,520.2 | 5,471–5,533 | 0.148 | 0.548 | 0.825 |
| SIFT + tokens | 5,521.4 | 5,507–5,548 | 0.148 | 0.547 | 0.828 |
| SIFT exact + excerpt | 5,491.0 | 5,474–5,506 | 0.149 | 0.552 | 0.827 |
| Lucene | 473.6 | 472–475 | 2.211 | 2.523 | 2.754 |
| Tantivy | 6,462.6 | 6,419–6,517 | 0.138 | 0.337 | 0.500 |
| PISA + fields | 16,758.4 | 16,532–16,902 | 0.037 | 0.190 | 0.372 |
| SIFT balanced | 5,575.6 | 5,532–5,589 | 0.148 | 0.540 | 0.798 |
| SIFT impact | 6,772.2 | 6,718–6,809 | 0.122 | 0.398 | 0.572 |
| SIFT discovery | 10,547.2 | 10,459–10,597 | 0.075 | 0.234 | 0.323 |

### First pass and display lookup

The first pass follows a restart and count check with OS caches intact. PISA warms mappings on open. The display pass requests IDs then fetches the first stored document if any. It excludes snippet selection and HTML generation.

| Engine | Open s | First/s | First p95 ms | With fields/s | Fields p95 ms | Fields p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.10 | 0.003 | 1,409.0 | 1.272 | 1,897.2 | 0.983 | 1.352 |
| SIFT 0.11 | 0.003 | 1,614.8 | 1.157 | 4,655.7 | 0.614 | 0.915 |
| SIFT 0.12 | 0.003 | 1,596.8 | 1.185 | 4,654.7 | 0.586 | 0.930 |
| SIFT + tokens | 0.003 | 1,695.5 | 1.116 | 2,922.3 | 0.626 | 0.995 |
| SIFT exact + excerpt | 0.003 | 1,732.1 | 1.109 | 3,183.3 | 0.587 | 0.973 |
| SQLite FTS5 | 0.005 | 147.2 | 31.430 | 146.9 | 31.473 | 55.400 |
| Lucene | 0.549 | 140.7 | 13.093 | 273.1 | 7.639 | 8.701 |
| Tantivy | 0.002 | 5,329.1 | 0.373 | 5,672.4 | 0.349 | 0.507 |
| PISA + fields | 0.024 | 15,455.1 | 0.199 | 12,315.0 | 0.211 | 0.375 |
| Elasticsearch | 25.232 | 132.2 | 12.540 | 180.2 | 9.071 | 18.002 |
| Meilisearch | 0.222 | 249.2 | 4.428 | 228.6 | 4.979 | 5.329 |
| Typesense | 20.265 | 344.5 | 8.666 | 365.4 | 9.224 | 16.025 |
| Vespa | 77.520 | 48.9 | 43.901 | 70.0 | 24.668 | 33.626 |
| SIFT balanced | 0.003 | 1,691.9 | 1.144 | 3,069.4 | 0.610 | 1.101 |
| SIFT impact | 0.003 | 1,773.4 | 1.098 | 3,545.7 | 0.459 | 0.768 |
| SIFT discovery | 0.003 | 4,084.2 | 0.497 | 4,248.7 | 0.301 | 0.535 |

## Indexing and memory

Build includes each adapter’s commit, flush or packing policy. Initialization is separate. Peak RSS samples the build every 150 ms. Idle RSS follows queries. Both include the client. Native budgets vary and service containers have a 6 GiB ceiling. Host writes are approximate Linux process and container counters divided by input bytes in the last column. They cannot establish SSD wear.

| Engine | Init s | Build s | Docs/s | Peak MiB | Idle MiB | Writes MiB | Writes/input |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.10 | 0.002 | 27.16 | 3,682 | 231.45 | 130.71 | 1,382.86 | 10.10 |
| SIFT 0.11 | 0.001 | 27.04 | 3,699 | 235.67 | 120.15 | 1,242.33 | 9.08 |
| SIFT 0.12 | 0.001 | 27.58 | 3,626 | 236.74 | 120.20 | 1,242.31 | 9.08 |
| SIFT + tokens | 0.001 | 36.38 | 2,749 | 227.71 | 145.12 | 1,195.70 | 8.74 |
| SIFT exact + excerpt | 0.001 | 30.29 | 3,301 | 196.58 | 139.18 | 1,045.95 | 7.64 |
| SQLite FTS5 | 0.000 | 15.52 | 6,445 | 536.56 | 401.38 | 1,694.64 | 12.38 |
| Lucene | 4.171 | 16.99 | 5,887 | 424.16 | 252.28 | 204.89 | 1.50 |
| Tantivy | 0.004 | 4.11 | 24,352 | 195.01 | 125.68 | 133.78 | 0.98 |
| PISA + fields | 0.002 | 16.34 | 6,120 | 204.46 | 75.78 | 552.17 | 4.03 |
| Elasticsearch | 23.018 | 21.53 | 4,644 | 2,576.54 | 2,640.82 | 551.25 | 4.03 |
| Meilisearch | 0.139 | 224.68 | 445 | 1,949.51 | 532.20 | 7,232.02 | 52.83 |
| Typesense | 3.342 | 19.72 | 5,071 | 313.05 | 317.62 | 5,509.55 | 40.25 |
| Vespa | 75.275 | 230.80 | 433 | 3,381.25 | 3,013.96 | 1,533.90 | 11.21 |
| SIFT balanced | 0.001 | 38.54 | 2,594 | 208.71 | 140.84 | 1,130.88 | 8.26 |
| SIFT impact | 0.001 | 30.38 | 3,291 | 167.61 | 121.41 | 968.63 | 7.08 |
| SIFT discovery | 0.001 | 28.98 | 3,451 | 159.42 | 92.77 | 828.00 | 6.05 |

## Searching during an append

A reader runs during an additional 2,048 writes. The final count is checked. Readers can see different snapshots. SIFT can switch to full lexical search, SQLite optimizes and vacuums, Lucene and Tantivy refresh after commit. Durations and query counts vary. These burst measurements cannot establish equal freshness or sustained throughput.

| Engine | Append s | Searches | Queries/s | p50 ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.10 | 0.864 | 308 | 356.3 | 1.226 | 8.381 | 10.691 |
| SIFT 0.11 | 0.842 | 585 | 694.8 | 0.264 | 5.978 | 9.071 |
| SIFT 0.12 | 0.879 | 599 | 681.7 | 0.268 | 5.614 | 8.577 |
| SIFT + tokens | 1.316 | 1,043 | 792.1 | 0.234 | 5.263 | 8.501 |
| SIFT exact + excerpt | 1.063 | 917 | 862.6 | 0.246 | 4.576 | 6.956 |
| SQLite FTS5 | 3.958 | 312 | 78.6 | 4.846 | 56.337 | 103.362 |
| Lucene | 2.421 | 336 | 138.7 | 7.335 | 13.479 | 16.778 |
| Tantivy | 0.166 | 492 | 2,957.8 | 0.159 | 1.692 | 3.131 |
| PISA + fields | — | — | — | — | — | — |
| Elasticsearch | 2.121 | 375 | 176.5 | 4.852 | 11.154 | 17.022 |
| Meilisearch | 16.266 | 2,245 | 138.0 | 7.001 | 12.736 | 15.044 |
| Typesense | 0.356 | 37 | 103.8 | 3.260 | 43.074 | 87.080 |
| Vespa | 11.825 | 500 | 42.3 | 19.726 | 59.473 | 76.648 |
| SIFT balanced | 1.423 | 1,184 | 831.4 | 0.241 | 5.063 | 7.664 |
| SIFT impact | 2.050 | 3,413 | 1,665.3 | 0.173 | 3.187 | 4.711 |
| SIFT discovery | 2.859 | 8,706 | 3,044.7 | 0.103 | 2.497 | 4.093 |

## Ranking

![Adapted relevance tests](suite12-quality.svg)

Both tests score a separate top-100 request. Queries keep up to eight filtered terms. nDCG rewards placing relevant passages near the top, MRR measures the first relevant rank, and recall measures the fraction of known positives retrieved. Ties and native scoring differ. Meilisearch and Typesense use unions of per-term searches. These scores apply only to this adaptation.

### BEIR SciFact

5,183 passages and 300 queries. Official BEIR test qrels projected onto available document IDs. Clipped text and shortened questions make this an adapted evaluation.

| Engine | nDCG@10 | MRR@10 | Recall@100 |
| --- | ---: | ---: | ---: |
| SIFT 0.10 | 0.6093 | 0.5793 | 0.8409 |
| SIFT 0.11 | 0.6093 | 0.5793 | 0.8409 |
| SIFT 0.12 | 0.6093 | 0.5793 | 0.8409 |
| SIFT + tokens | 0.6093 | 0.5793 | 0.8409 |
| SIFT exact + excerpt | 0.6093 | 0.5793 | 0.8409 |
| SQLite FTS5 | 0.6091 | 0.5790 | 0.8409 |
| Lucene | 0.6071 | 0.5773 | 0.8476 |
| Tantivy | 0.6071 | 0.5773 | 0.8476 |
| PISA + fields | 0.6053 | 0.5724 | 0.8369 |
| Elasticsearch | 0.6071 | 0.5773 | 0.8476 |
| Meilisearch | 0.1354 | 0.1254 | 0.5067 |
| Typesense | 0.1731 | 0.1441 | 0.5006 |
| Vespa | 0.6101 | 0.5823 | 0.8476 |
| SIFT balanced | 0.5399 | 0.5124 | 0.8120 |
| SIFT impact | 0.5741 | 0.5476 | 0.8442 |
| SIFT discovery | 0.2818 | 0.2550 | 0.5386 |

### XQuAD Arabic

240 passages and 240 queries. One question per paragraph with a retained normalized answer, ordered by SHA-256 of question ID. Its annotated parent paragraph is the sole positive. Other passages are distractors. Other relevant paragraphs can go uncredited.

| Engine | nDCG@10 | MRR@10 | Recall@100 |
| --- | ---: | ---: | ---: |
| SIFT 0.10 | 0.8270 | 0.7940 | 0.9458 |
| SIFT 0.11 | 0.8270 | 0.7940 | 0.9458 |
| SIFT 0.12 | 0.8270 | 0.7940 | 0.9458 |
| SIFT + tokens | 0.8270 | 0.7940 | 0.9458 |
| SIFT exact + excerpt | 0.8270 | 0.7940 | 0.9458 |
| SQLite FTS5 | 0.8251 | 0.7915 | 0.9458 |
| Lucene | 0.8236 | 0.7895 | 0.9458 |
| Tantivy | 0.8236 | 0.7895 | 0.9458 |
| PISA + fields | 0.8279 | 0.7941 | 0.9458 |
| Elasticsearch | 0.8236 | 0.7895 | 0.9458 |
| Meilisearch | 0.5026 | 0.4121 | 0.9792 |
| Typesense | 0.3254 | 0.2627 | 0.9333 |
| Vespa | 0.8236 | 0.7894 | 0.9458 |
| SIFT balanced | 0.8270 | 0.7940 | 0.9458 |
| SIFT impact | 0.8306 | 0.7974 | 0.9458 |
| SIFT discovery | 0.4678 | 0.4328 | 0.5792 |

## Versions and sources

| Engine | Version or revision |
| --- | ---: |
| SIFT 0.10 | 0.10.0 |
| SIFT 0.11 | 0.11.0 |
| SIFT 0.12 | 0.12.0 |
| SIFT + tokens | 0.12.0 |
| SIFT exact + excerpt | 0.12.0 |
| SQLite FTS5 | 3.45.1 |
| Lucene | 9.12.3 |
| Tantivy | 0.24.2 |
| PISA + fields | 180d5a8fecd2 |
| Elasticsearch | 8.17.6 |
| Meilisearch | 1.15.2 |
| Typesense | 30.2 |
| Vespa | 8.733.3 |
| SIFT balanced | 0.12.0 |
| SIFT impact | 0.12.0 |
| SIFT discovery | 0.12.0 |

- [Common Crawl November 2026, CC-MAIN-2026-47](https://data.commoncrawl.org/crawl-data/CC-MAIN-2026-47/wet.paths.gz) · https://commoncrawl.org/terms-of-use (source publishers retain rights)
- [BEIR SciFact, Wadden et al. (2020), Thakur et al. (2021)](https://public.ukp.informatik.tu-darmstadt.de/thakur/BEIR/datasets/scifact.zip) · Claims CC BY 4.0, abstracts ODC-By 1.0. https://github.com/allenai/scifact/blob/master/LICENSE.md
- [XQuAD Arabic, Artetxe et al. (2020), derived from SQuAD v1.1](https://raw.githubusercontent.com/google-deepmind/xquad/7d30520c717524000f0d9d2f9c10a069acd9d285/xquad.ar.json) · CC BY-SA 4.0 https://creativecommons.org/licenses/by-sa/4.0/

### Runner details

- Web ran on Intel(R) Xeon(R) 6975P-C.
- SciFact ran on AMD EPYC 9V45 96-Core Processor.
- Arabic ran on Intel(R) Xeon(R) 6975P-C.
- The long warm-up ran on Intel(R) Xeon(R) 6975P-C.
