# Search engine measurements

[Method and reproduction](../benchmarks/suite/protocol.md) · [Source metadata, hashes and raw results](measurements-suite.json) · [Earlier SIFT comparisons](../README.md#earlier-comparison-of-08-and-09)

One serial client on one logical CPU. Each dataset runs on its own machine. The web test uses 100,000 English Common Crawl passages and 240 known-hit queries. The science and Arabic tests use separate, adapted relevance judgments. The tables group results by architecture and coverage. A dash marks a missing or inapplicable measurement.

**Web exception.** Typesense passed the health check but failed the post-restart count on the first VM. The adapter now waits for all documents before issuing searches. The web row marked † comes from a separate run with the same hashes. Compare it with the SIFT and Elasticsearch controls on that runner. Both relevance tests completed on their original machines.

## Web storage

The uncompressed TSV contains 143,529,808 bytes, including 139,352,018 body bytes, 22,169,252 body tokens and 12,611,806 distinct term–document pairs. Each passage has a synthetic URL, constant title and at most 1,536 normalized UTF-8 body bytes. Original HTML, arbitrary URLs and crawler state would change the budget.

![Storage and indexing](suite-storage.svg)

Logical file lengths include the display copy. Input/store above 1 means the store is smaller than its TSV. The field check counts exact matches on a deterministic sample after reopening. Discovery can return shorter passages. PISA includes a separate compressed display database. Typesense rebuilds a search index in RAM.

| Engine | MiB | B/doc | Input/store | Index MiB | Proxy MiB | Bits/token | Bits/pair | Exact fields |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 144.03 | 1,510.3 | 0.95 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SIFT 0.10 | 144.20 | 1,512.0 | 0.95 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SIFT + tokens | 126.72 | 1,328.7 | 1.08 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SQLite FTS5 | 235.41 | 2,468.5 | 0.58 | 60.44 | — | 22.87 | 40.20 | 66/66 |
| Lucene | 102.19 | 1,071.5 | 1.34 | — | — | — | — | 66/66 |
| Tantivy | 133.70 | 1,402.0 | 1.02 | — | 55.48 | — | — | 66/66 |
| PISA + fields | 115.32 | 1,209.2 | 1.19 | 46.91 | — | 17.75 | 31.20 | 66/66 |
| Elasticsearch | 127.68 | 1,338.8 | 1.07 | — | — | — | — | 66/66 |
| Meilisearch | 1,899.16 | 19,914.1 | 0.07 | — | — | — | — | 66/66 |
| Typesense † | 290.93 | 3,050.6 | 0.47 | — | — | — | — | 66/66 |
| Vespa | 286.72 | 3,006.5 | 0.48 | 113.56 | — | 42.97 | 75.53 | 66/66 |
| SIFT discovery | 58.40 | 612.4 | 2.34 | 9.79 | — | 3.70 | 6.51 | 1/66 |

Index subtotals count different structures. SIFT includes packed and FTS trees, SQLite its FTS trees, Vespa its ready index and PISA a static index without positions. Bits use these subtotals divided by normalized input counts. SIFT also indexes title and URL information. Discovery omits many input terms. The proxy subtracts identifiable field files and still includes metadata and IDs. Opaque files stay unsplit.

PISA used 21.31 MiB for postings, 9.37 MiB for the lexicon, 16.23 MiB for WAND data and 68.41 MiB for fields.

## Web retrieval

![Warm retrieval](suite-search.svg)

Top ten external IDs, including client overhead. SQLite runs in process. SIFT, Tantivy, Lucene and PISA use pipes. The four services use loopback HTTP. Lucene and Tantivy read stored IDs. SIFT uses its packed BM25 reader with no second-stage features. The three warm rates are separate passes, followed by their median. Latencies pool the three passes. Hit queries are nonempty responses in the first warm pass.

| Engine | Passes in queries/s | Median/s | p50 ms | p95 ms | p99 ms | Hit queries | IDs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 2,164 / 2,181 / 2,192 | 2,180.7 | 0.435 | 0.917 | 1.254 | 240/240 | 2258 |
| SIFT 0.10 | 2,213 / 2,191 / 2,203 | 2,203.2 | 0.428 | 0.893 | 1.272 | 240/240 | 2258 |
| SIFT + tokens | 2,383 / 2,401 / 2,404 | 2,401.3 | 0.385 | 0.854 | 1.201 | 240/240 | 2258 |
| SQLite FTS5 | 149 / 149 / 149 | 148.8 | 2.440 | 31.360 | 54.885 | 240/240 | 2258 |
| Lucene | 208 / 276 / 363 | 276.5 | 2.743 | 7.421 | 9.168 | 240/240 | 2258 |
| Tantivy | 6,489 / 6,598 / 6,582 | 6,581.8 | 0.133 | 0.326 | 0.498 | 240/240 | 2258 |
| PISA + fields | 16,495 / 16,693 / 16,747 | 16,692.5 | 0.037 | 0.189 | 0.390 | 240/240 | 2258 |
| Elasticsearch | 200 / 256 / 280 | 256.4 | 3.725 | 7.152 | 9.071 | 240/240 | 2258 |
| Meilisearch | 246 / 245 / 249 | 245.9 | 4.035 | 4.468 | 4.690 | 240/240 | 2263 |
| Typesense † | 389 / 395 / 388 | 389.1 | 1.469 | 8.999 | 15.739 | 240/240 | 2258 |
| Vespa | 91 / 106 / 129 | 106.2 | 8.087 | 19.687 | 28.282 | 240/240 | 2258 |
| SIFT discovery | 6,354 / 6,433 / 6,435 | 6,432.7 | 0.143 | 0.320 | 0.387 | 236/240 | 2179 |

### Local readers after 10,080 warm-up searches

An independent replay keeps all eight local readers open. Each reader occupies every timing slot once. Each round uses the same shuffled 1,200 probes for all eight readers. Rates show the median and range across eight rounds. Percentiles pool 9,600 calls per reader. The fixture and hit counts match the short run. Compare within this table. Its machine, memory pressure and warm-up can differ from the sequential run.

| Reader | Median/s | Range/s | p50 ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 1,684.0 | 1,672–1,696 | 0.561 | 1.190 | 1.603 |
| SIFT 0.10 | 1,662.0 | 1,649–1,671 | 0.570 | 1.210 | 1.573 |
| SIFT + tokens | 1,922.1 | 1,881–1,932 | 0.485 | 1.062 | 1.481 |
| SQLite FTS5 | 93.4 | 93–94 | 3.843 | 51.045 | 85.784 |
| Lucene | 473.7 | 470–476 | 2.208 | 2.519 | 2.797 |
| Tantivy | 4,790.1 | 4,767–4,867 | 0.175 | 0.511 | 0.765 |
| PISA + fields | 12,056.4 | 11,940–12,120 | 0.056 | 0.244 | 0.473 |
| SIFT discovery | 4,398.9 | 4,368–4,425 | 0.209 | 0.430 | 0.507 |

### First pass and display lookup

The first pass follows a restart and count check with OS caches intact. PISA warms mappings on open. The display pass requests IDs then fetches the first stored document if any. It excludes snippet selection and HTML generation.

| Engine | Open s | First/s | First p95 ms | With fields/s | Fields p95 ms | Fields p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 0.002 | 1,482.9 | 1.233 | 2,029.4 | 0.951 | 1.294 |
| SIFT 0.10 | 0.003 | 1,480.2 | 1.249 | 2,033.1 | 0.928 | 1.329 |
| SIFT + tokens | 0.003 | 1,565.2 | 1.166 | 1,715.6 | 0.961 | 1.392 |
| SQLite FTS5 | 0.004 | 148.6 | 31.378 | 148.8 | 31.344 | 54.777 |
| Lucene | 0.522 | 146.7 | 13.497 | 281.8 | 6.573 | 8.561 |
| Tantivy | 0.001 | 5,558.6 | 0.357 | 5,975.4 | 0.344 | 0.493 |
| PISA + fields | 0.022 | 15,390.0 | 0.194 | 12,359.6 | 0.206 | 0.408 |
| Elasticsearch | 24.997 | 134.5 | 12.560 | 184.4 | 9.296 | 12.973 |
| Meilisearch | 0.222 | 245.8 | 4.520 | 222.6 | 5.069 | 5.280 |
| Typesense † | 19.899 | 384.0 | 8.733 | 347.3 | 9.442 | 16.277 |
| Vespa | 78.676 | 45.3 | 49.461 | 73.0 | 23.484 | 29.850 |
| SIFT discovery | 0.003 | 4,077.9 | 0.494 | 3,371.0 | 0.379 | 0.689 |

## Indexing and memory

Build includes each adapter’s commit, flush or packing policy. Initialization is separate. Peak RSS samples the build every 150 ms. Idle RSS follows queries. Both include the client. Native budgets vary and service containers have a 6 GiB ceiling. Host writes are approximate Linux process and container counters divided by input bytes in the last column. They cannot establish SSD wear.

| Engine | Init s | Build s | Docs/s | Peak MiB | Idle MiB | Writes MiB | Writes/input |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 0.002 | 26.55 | 3,767 | 231.04 | 131.07 | 1,382.76 | 10.10 |
| SIFT 0.10 | 0.001 | 26.39 | 3,790 | 231.00 | 130.15 | 1,382.86 | 10.10 |
| SIFT + tokens | 0.001 | 35.42 | 2,823 | 240.08 | 157.42 | 1,352.92 | 9.88 |
| SQLite FTS5 | 0.002 | 15.19 | 6,582 | 536.63 | 401.46 | 1,694.64 | 12.38 |
| Lucene | 1.802 | 15.74 | 6,352 | 437.89 | 257.01 | 204.89 | 1.50 |
| Tantivy | 0.004 | 3.70 | 27,054 | 195.23 | 125.64 | 133.78 | 0.98 |
| PISA + fields | 0.002 | 16.10 | 6,212 | 206.84 | 75.86 | 552.17 | 4.03 |
| Elasticsearch | 25.083 | 19.44 | 5,143 | 2,570.35 | 2,654.64 | 551.35 | 4.03 |
| Meilisearch | 0.157 | 224.01 | 446 | 1,949.41 | 532.34 | 7,099.29 | 51.86 |
| Typesense † | 3.833 | 19.01 | 5,259 | 313.12 | 320.84 | 5,509.63 | 40.25 |
| Vespa | 74.446 | 245.38 | 408 | 3,393.86 | 3,048.50 | 1,636.46 | 11.96 |
| SIFT discovery | 0.001 | 25.02 | 3,997 | 167.28 | 87.79 | 858.82 | 6.27 |

## Searching during an append

A reader runs during an additional 2,048 writes. The final count is checked. Readers can see different snapshots. SIFT can switch to full lexical search, SQLite optimizes and vacuums, Lucene and Tantivy refresh after commit. Durations and query counts vary. These burst measurements cannot establish equal freshness or sustained throughput.

| Engine | Append s | Searches | Queries/s | p50 ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 0.830 | 318 | 383.0 | 1.441 | 7.676 | 10.084 |
| SIFT 0.10 | 0.847 | 321 | 378.7 | 1.304 | 7.463 | 9.349 |
| SIFT + tokens | 1.264 | 556 | 439.6 | 0.802 | 7.098 | 9.421 |
| SQLite FTS5 | 3.855 | 309 | 80.1 | 4.730 | 53.339 | 102.851 |
| Lucene | 2.299 | 326 | 141.6 | 7.003 | 13.606 | 15.930 |
| Tantivy | 0.149 | 441 | 2,957.6 | 0.158 | 1.370 | 2.646 |
| PISA + fields | — | — | — | — | — | — |
| Elasticsearch | 1.988 | 337 | 169.1 | 5.471 | 11.655 | 16.994 |
| Meilisearch | 16.138 | 2,263 | 140.2 | 6.998 | 12.549 | 15.008 |
| Typesense † | 0.333 | 44 | 132.0 | 2.683 | 16.001 | 97.870 |
| Vespa | 11.952 | 454 | 38.0 | 21.957 | 60.830 | 85.752 |
| SIFT discovery | 2.065 | 3,497 | 1,693.7 | 0.206 | 3.096 | 4.815 |

## Post-restart rerun

The three configurations below ran on Intel(R) Xeon(R) 6975P-C in the order shown. The control results appear only in this table, the separate chart group and the raw data. The main tables retain the original SIFT and Elasticsearch results.

| Engine | B/doc | Docs/s | Reopen s | Warm/s | p95 ms | With fields/s | Mixed/s | Idle MiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Typesense | 3,050.6 | 5,259 | 19.899 | 389.1 | 8.999 | 347.3 | 132.0 | 320.8 |
| SIFT 0.10 | 1,512.0 | 3,774 | 0.003 | 2,150.9 | 0.924 | 1,970.0 | 390.4 | 130.6 |
| Elasticsearch | 1,338.8 | 4,774 | 25.584 | 237.1 | 7.417 | 178.0 | 173.2 | 2,657.1 |

## Ranking

![Adapted relevance tests](suite-quality.svg)

Both tests score a separate top-100 request. Queries keep up to eight filtered terms. nDCG rewards placing relevant passages near the top, MRR measures the first relevant rank, and recall measures the fraction of known positives retrieved. Ties and native scoring differ. Meilisearch and Typesense use unions of per-term searches. These scores apply only to this adaptation.

### BEIR SciFact

5,183 passages and 300 queries. Official BEIR test qrels projected onto available document IDs. Clipped text and shortened questions make this an adapted evaluation.

| Engine | nDCG@10 | MRR@10 | Recall@100 |
| --- | ---: | ---: | ---: |
| SIFT 0.9 | 0.6093 | 0.5793 | 0.8409 |
| SIFT 0.10 | 0.6093 | 0.5793 | 0.8409 |
| SIFT + tokens | 0.6093 | 0.5793 | 0.8409 |
| SQLite FTS5 | 0.6091 | 0.5790 | 0.8409 |
| Lucene | 0.6071 | 0.5773 | 0.8476 |
| Tantivy | 0.6071 | 0.5773 | 0.8476 |
| PISA + fields | 0.6053 | 0.5724 | 0.8369 |
| Elasticsearch | 0.6071 | 0.5773 | 0.8476 |
| Meilisearch | 0.1354 | 0.1254 | 0.5067 |
| Typesense | 0.1731 | 0.1441 | 0.5006 |
| Vespa | 0.6101 | 0.5823 | 0.8476 |
| SIFT discovery | 0.2765 | 0.2582 | 0.5257 |

### XQuAD Arabic

240 passages and 240 queries. One question per paragraph with a retained normalized answer, ordered by SHA-256 of question ID. Its annotated parent paragraph is the sole positive. Other passages are distractors. Adapted QA retrieval, not exhaustive relevance judgments.

| Engine | nDCG@10 | MRR@10 | Recall@100 |
| --- | ---: | ---: | ---: |
| SIFT 0.9 | 0.8270 | 0.7940 | 0.9458 |
| SIFT 0.10 | 0.8270 | 0.7940 | 0.9458 |
| SIFT + tokens | 0.8270 | 0.7940 | 0.9458 |
| SQLite FTS5 | 0.8251 | 0.7915 | 0.9458 |
| Lucene | 0.8236 | 0.7895 | 0.9458 |
| Tantivy | 0.8236 | 0.7895 | 0.9458 |
| PISA + fields | 0.8279 | 0.7941 | 0.9458 |
| Elasticsearch | 0.8236 | 0.7895 | 0.9458 |
| Meilisearch | 0.5026 | 0.4121 | 0.9792 |
| Typesense | 0.3254 | 0.2627 | 0.9333 |
| Vespa | 0.8236 | 0.7894 | 0.9458 |
| SIFT discovery | 0.4694 | 0.4352 | 0.5792 |

## Versions and sources

| Engine | Version or revision |
| --- | ---: |
| SIFT 0.9 | 0.9.0 |
| SIFT 0.10 | 0.10.0 |
| SIFT + tokens | 0.10.0 |
| SQLite FTS5 | 3.45.1 |
| Lucene | 9.12.3 |
| Tantivy | 0.24.2 |
| PISA + fields | 180d5a8fecd2 |
| Elasticsearch | 8.17.6 |
| Meilisearch | 1.15.2 |
| Typesense | 30.2 |
| Vespa | 8.733.3 |
| SIFT discovery | 0.10.0 |

- [Common Crawl November 2026, CC-MAIN-2026-47](https://data.commoncrawl.org/crawl-data/CC-MAIN-2026-47/wet.paths.gz) · https://commoncrawl.org/terms-of-use (source publishers retain rights)
- [BEIR SciFact, Wadden et al. (2020), Thakur et al. (2021)](https://public.ukp.informatik.tu-darmstadt.de/thakur/BEIR/datasets/scifact.zip) · Claims CC BY 4.0, abstracts ODC-By 1.0. https://github.com/allenai/scifact/blob/master/LICENSE.md
- [XQuAD Arabic, Artetxe et al. (2020), derived from SQuAD v1.1](https://raw.githubusercontent.com/google-deepmind/xquad/7d30520c717524000f0d9d2f9c10a069acd9d285/xquad.ar.json) · CC BY-SA 4.0 https://creativecommons.org/licenses/by-sa/4.0/

### Runner details

- Web ran on Intel(R) Xeon(R) 6975P-C.
- Scifact ran on Intel(R) Xeon(R) 6975P-C.
- Arabic ran on AMD EPYC 9V45 96-Core Processor.
