# Search engine measurements

[Method and reproduction](../benchmarks/suite/protocol.md) · [Source metadata, hashes and raw results](measurements-0.11.json) · [Earlier SIFT comparisons](../README.md#earlier-comparison-of-08-and-09)

One serial client on one logical CPU. Each dataset runs on its own machine. The web test uses 100,000 English Common Crawl passages and 240 known-hit queries. The science and Arabic tests use separate, adapted relevance judgments. The tables group results by architecture and coverage. A dash marks a missing or inapplicable measurement.

The 0.11 rows include several writer and reader configurations. Direct uses 4,096-row batches instead of 512. Mapped includes the extra snapshot in total bytes. Cache disabled means only the immutable segment cache. [Configuration details](release11.md)

## Web storage

The uncompressed TSV contains 143,529,808 bytes, including 139,352,018 body bytes, 22,169,252 body tokens and 12,611,806 distinct term–document pairs. Each passage has a synthetic URL, constant title and at most 1,536 normalized UTF-8 body bytes. Original HTML, arbitrary URLs and crawler state would change the budget.

![Storage and indexing](suite11-storage.svg)

Logical file lengths include the display copy. Input/store above 1 means the store is smaller than its TSV. The field check counts exact matches on a deterministic sample after reopening. Both sparse policies can return shorter passages. PISA includes a separate compressed display database. Typesense rebuilds a search index in RAM.

| Engine | MiB | B/doc | Input/store | Index MiB | Proxy MiB | Bits/token | Bits/pair | Exact fields |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 144.03 | 1,510.3 | 0.95 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SIFT 0.10 | 144.20 | 1,512.0 | 0.95 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SIFT 0.11 | 141.66 | 1,485.4 | 0.97 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SIFT + tokens | 124.18 | 1,302.2 | 1.10 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| Direct packing | 142.58 | 1,495.1 | 0.96 | 46.25 | — | 17.50 | 30.77 | 66/66 |
| Cache disabled | 141.66 | 1,485.4 | 0.97 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| Mapped snapshot | 155.18 | 1,627.2 | 0.88 | 45.38 | — | 17.17 | 30.19 | 66/66 |
| SQLite FTS5 | 235.41 | 2,468.5 | 0.58 | 60.44 | — | 22.87 | 40.20 | 66/66 |
| Lucene | 102.19 | 1,071.5 | 1.34 | — | — | — | — | 66/66 |
| Tantivy | 133.70 | 1,402.0 | 1.02 | — | 55.48 | — | — | 66/66 |
| PISA + fields | 115.32 | 1,209.2 | 1.19 | 46.91 | — | 17.75 | 31.20 | 66/66 |
| Elasticsearch | 127.68 | 1,338.8 | 1.07 | — | — | — | — | 66/66 |
| Meilisearch | 1,899.16 | 19,914.1 | 0.07 | — | — | — | — | 66/66 |
| Typesense | 290.90 | 3,050.3 | 0.47 | — | — | — | — | 66/66 |
| Vespa | 287.14 | 3,010.9 | 0.48 | 113.56 | — | 42.97 | 75.53 | 66/66 |
| SIFT balanced | 93.92 | 984.8 | 1.46 | 43.23 | — | 16.36 | 28.76 | 3/66 |
| SIFT discovery | 57.01 | 597.8 | 2.40 | 10.48 | — | 3.97 | 6.97 | 4/66 |

Index subtotals count different structures. SIFT includes packed and FTS trees, SQLite its FTS trees, Vespa its ready index and PISA a static index without positions. Bits use these subtotals divided by normalized input counts. SIFT also indexes title and URL information. Sparse coverage omits many input terms. The proxy subtracts identifiable field files and still includes metadata and IDs. Opaque files stay unsplit.

PISA used 21.31 MiB for postings, 9.37 MiB for the lexicon, 16.23 MiB for WAND data and 68.41 MiB for fields.

## Web retrieval

![Warm retrieval](suite11-search.svg)

Top ten external IDs, including client overhead. SQLite runs in process. SIFT, Tantivy, Lucene and PISA use pipes. The four services use loopback HTTP. Lucene and Tantivy read stored IDs. SIFT uses its packed BM25 reader with no second-stage features. The three warm rates are separate passes, followed by their median. Latencies pool the three passes. Hit queries are nonempty responses in the first warm pass.

| Engine | Passes in queries/s | Median/s | p50 ms | p95 ms | p99 ms | Hit queries | IDs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 2,221 / 2,229 / 2,253 | 2,228.7 | 0.421 | 0.892 | 1.268 | 240/240 | 2258 |
| SIFT 0.10 | 2,283 / 2,295 / 2,269 | 2,283.5 | 0.411 | 0.861 | 1.245 | 240/240 | 2258 |
| SIFT 0.11 | 5,470 / 5,512 / 5,529 | 5,512.1 | 0.148 | 0.555 | 0.837 | 240/240 | 2258 |
| SIFT + tokens | 5,479 / 5,516 / 5,529 | 5,516.5 | 0.148 | 0.563 | 0.834 | 240/240 | 2258 |
| Direct packing | 5,323 / 5,348 / 5,376 | 5,348.0 | 0.155 | 0.562 | 0.845 | 240/240 | 2258 |
| Cache disabled | 2,265 / 2,257 / 2,245 | 2,256.8 | 0.417 | 0.875 | 1.280 | 240/240 | 2258 |
| Mapped snapshot | 5,527 / 5,533 / 5,578 | 5,532.9 | 0.146 | 0.561 | 0.828 | 240/240 | 2258 |
| SQLite FTS5 | 149 / 149 / 149 | 148.7 | 2.420 | 31.304 | 54.781 | 240/240 | 2258 |
| Lucene | 210 / 276 / 360 | 276.4 | 2.642 | 7.483 | 11.184 | 240/240 | 2258 |
| Tantivy | 6,383 / 6,428 / 6,449 | 6,427.7 | 0.139 | 0.337 | 0.507 | 240/240 | 2258 |
| PISA + fields | 17,038 / 17,195 / 17,071 | 17,071.0 | 0.035 | 0.185 | 0.372 | 240/240 | 2258 |
| Elasticsearch | 207 / 257 / 290 | 256.6 | 3.520 | 7.393 | 9.370 | 240/240 | 2258 |
| Meilisearch | 251 / 246 / 247 | 246.7 | 4.019 | 4.449 | 4.642 | 240/240 | 2263 |
| Typesense | 405 / 399 / 396 | 399.4 | 1.437 | 8.729 | 15.728 | 240/240 | 2258 |
| Vespa | 111 / 134 / 141 | 133.8 | 6.527 | 16.008 | 23.960 | 240/240 | 2258 |
| SIFT balanced | 5,559 / 5,598 / 5,551 | 5,558.6 | 0.147 | 0.545 | 0.809 | 240/240 | 2258 |
| SIFT discovery | 10,605 / 10,728 / 10,748 | 10,727.8 | 0.070 | 0.233 | 0.326 | 236/240 | 2185 |

### Local readers after 10,080 warm-up searches

![Long warm-up](suite11-steady.svg)

The rotation keeps all thirteen local readers open. Each reader occupies every timing slot once. Each round uses the same shuffled 1,200 probes for all thirteen readers. Rates show the median and range across thirteen rounds. Percentiles pool 15,600 calls per reader. The fixture and hit counts match the short run. Compare within this table. Its machine, memory pressure and warm-up can differ from the sequential run.

| Reader | Median/s | Range/s | p50 ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 1,444.7 | 1,415–1,474 | 0.664 | 1.325 | 1.728 |
| SIFT 0.10 | 1,428.5 | 1,406–1,461 | 0.669 | 1.351 | 1.754 |
| SIFT 0.11 | 3,709.4 | 3,664–3,743 | 0.230 | 0.771 | 1.135 |
| SIFT + tokens | 3,723.0 | 3,684–3,761 | 0.229 | 0.768 | 1.132 |
| Direct packing | 3,668.3 | 3,604–3,710 | 0.232 | 0.767 | 1.138 |
| Cache disabled | 1,468.3 | 1,446–1,520 | 0.647 | 1.326 | 1.752 |
| Mapped snapshot | 3,744.7 | 3,714–3,805 | 0.226 | 0.766 | 1.131 |
| SQLite FTS5 | 93.4 | 93–94 | 3.957 | 50.591 | 86.657 |
| Lucene | 427.4 | 423–430 | 2.442 | 2.801 | 3.097 |
| Tantivy | 4,617.1 | 4,543–4,723 | 0.188 | 0.512 | 0.786 |
| PISA + fields | 11,253.1 | 11,164–11,329 | 0.058 | 0.269 | 0.516 |
| SIFT balanced | 3,786.6 | 3,740–3,821 | 0.225 | 0.751 | 1.106 |
| SIFT discovery | 6,652.0 | 6,543–6,735 | 0.125 | 0.340 | 0.449 |

### First pass and display lookup

The first pass follows a restart and count check with OS caches intact. PISA warms mappings on open. The display pass requests IDs then fetches the first stored document if any. It excludes snippet selection and HTML generation.

| Engine | Open s | First/s | First p95 ms | With fields/s | Fields p95 ms | Fields p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 0.003 | 1,507.6 | 1.210 | 2,119.0 | 0.911 | 1.309 |
| SIFT 0.10 | 0.003 | 1,519.0 | 1.213 | 2,121.2 | 0.903 | 1.296 |
| SIFT 0.11 | 0.003 | 1,655.0 | 1.158 | 4,720.6 | 0.581 | 0.909 |
| SIFT + tokens | 0.003 | 1,735.4 | 1.097 | 2,975.2 | 0.624 | 1.011 |
| Direct packing | 0.003 | 1,366.7 | 1.406 | 4,580.1 | 0.594 | 0.869 |
| Cache disabled | 0.003 | 1,498.3 | 1.211 | 2,074.4 | 0.909 | 1.324 |
| Mapped snapshot | 0.003 | 1,779.9 | 1.100 | 4,752.9 | 0.584 | 0.917 |
| SQLite FTS5 | 0.004 | 148.5 | 31.246 | 148.5 | 31.322 | 54.915 |
| Lucene | 0.535 | 145.1 | 13.731 | 260.1 | 6.432 | 8.206 |
| Tantivy | 0.003 | 5,481.4 | 0.371 | 5,854.4 | 0.358 | 0.495 |
| PISA + fields | 0.021 | 15,918.6 | 0.191 | 12,715.6 | 0.215 | 0.390 |
| Elasticsearch | 24.305 | 145.4 | 11.136 | 181.2 | 9.849 | 12.999 |
| Meilisearch | 0.229 | 247.9 | 4.451 | 234.6 | 4.807 | 5.016 |
| Typesense | 19.856 | 393.3 | 8.557 | 376.4 | 9.004 | 16.145 |
| Vespa | 71.264 | 59.8 | 36.257 | 86.0 | 19.005 | 24.431 |
| SIFT balanced | 0.003 | 1,734.3 | 1.124 | 3,100.2 | 0.601 | 1.122 |
| SIFT discovery | 0.003 | 4,214.7 | 0.475 | 4,331.0 | 0.279 | 0.561 |

## Indexing and memory

Build includes each adapter’s commit, flush or packing policy. Initialization is separate. Peak RSS samples the build every 150 ms. Idle RSS follows queries. Both include the client. Native budgets vary and service containers have a 6 GiB ceiling. Host writes are approximate Linux process and container counters divided by input bytes in the last column. They cannot establish SSD wear.

| Engine | Init s | Build s | Docs/s | Peak MiB | Idle MiB | Writes MiB | Writes/input |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 0.002 | 26.26 | 3,808 | 230.80 | 131.00 | 1,382.76 | 10.10 |
| SIFT 0.10 | 0.001 | 26.36 | 3,794 | 231.16 | 130.39 | 1,382.86 | 10.10 |
| SIFT 0.11 | 0.001 | 26.41 | 3,786 | 235.96 | 120.21 | 1,242.33 | 9.08 |
| SIFT + tokens | 0.001 | 34.53 | 2,896 | 236.56 | 146.34 | 1,194.29 | 8.73 |
| Direct packing | 0.001 | 29.78 | 3,357 | 253.48 | 115.64 | 592.77 | 4.33 |
| Cache disabled | 0.001 | 26.81 | 3,730 | 238.32 | 133.21 | 1,242.33 | 9.08 |
| Mapped snapshot | 0.001 | 26.52 | 3,771 | 235.88 | 97.99 | 1,255.85 | 9.17 |
| SQLite FTS5 | 0.000 | 15.24 | 6,563 | 536.55 | 401.37 | 1,694.64 | 12.38 |
| Lucene | 4.121 | 15.62 | 6,401 | 428.52 | 255.32 | 204.89 | 1.50 |
| Tantivy | 0.004 | 3.72 | 26,893 | 195.22 | 125.54 | 133.78 | 0.98 |
| PISA + fields | 0.002 | 15.36 | 6,510 | 204.70 | 75.82 | 552.17 | 4.03 |
| Elasticsearch | 21.704 | 20.13 | 4,968 | 2,577.19 | 2,646.24 | 551.22 | 4.03 |
| Meilisearch | 0.122 | 223.23 | 448 | 1,952.36 | 532.58 | 7,243.09 | 52.92 |
| Typesense | 3.338 | 19.22 | 5,204 | 313.53 | 318.33 | 5,509.79 | 40.25 |
| Vespa | 72.055 | 232.68 | 430 | 3,367.45 | 3,062.66 | 1,790.32 | 13.08 |
| SIFT balanced | 0.001 | 37.01 | 2,702 | 207.14 | 140.65 | 1,128.11 | 8.24 |
| SIFT discovery | 0.001 | 27.57 | 3,626 | 165.88 | 91.11 | 828.18 | 6.05 |

## Searching during an append

A reader runs during an additional 2,048 writes. The final count is checked. Readers can see different snapshots. SIFT can switch to full lexical search, SQLite optimizes and vacuums, Lucene and Tantivy refresh after commit. Durations and query counts vary. These burst measurements cannot establish equal freshness or sustained throughput.

| Engine | Append s | Searches | Queries/s | p50 ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SIFT 0.9 | 0.827 | 328 | 396.2 | 1.359 | 7.625 | 9.036 |
| SIFT 0.10 | 0.854 | 332 | 388.6 | 1.557 | 7.322 | 9.210 |
| SIFT 0.11 | 0.871 | 624 | 715.4 | 0.287 | 5.231 | 6.918 |
| SIFT + tokens | 1.256 | 1,026 | 816.3 | 0.237 | 5.087 | 8.130 |
| Direct packing | 1.849 | 3,770 | 2,038.5 | 0.193 | 2.845 | 3.544 |
| Cache disabled | 0.847 | 325 | 383.9 | 1.126 | 8.282 | 9.942 |
| Mapped snapshot | 1.076 | 768 | 713.1 | 0.391 | 5.399 | 8.534 |
| SQLite FTS5 | 3.818 | 310 | 81.2 | 4.445 | 55.858 | 96.732 |
| Lucene | 2.336 | 330 | 141.1 | 7.335 | 12.372 | 16.047 |
| Tantivy | 0.153 | 465 | 3,028.7 | 0.161 | 1.258 | 2.992 |
| PISA + fields | — | — | — | — | — | — |
| Elasticsearch | 1.961 | 344 | 175.4 | 4.991 | 10.760 | 17.839 |
| Meilisearch | 16.107 | 2,274 | 141.1 | 6.998 | 12.643 | 14.805 |
| Typesense | 0.363 | 46 | 126.5 | 2.944 | 28.235 | 72.054 |
| Vespa | 10.884 | 587 | 53.9 | 14.407 | 48.522 | 75.327 |
| SIFT balanced | 1.381 | 1,194 | 864.4 | 0.232 | 4.841 | 7.406 |
| SIFT discovery | 2.674 | 8,173 | 3,056.1 | 0.102 | 2.516 | 4.082 |

## Ranking

![Adapted relevance tests](suite11-quality.svg)

Both tests score a separate top-100 request. Queries keep up to eight filtered terms. nDCG rewards placing relevant passages near the top, MRR measures the first relevant rank, and recall measures the fraction of known positives retrieved. Ties and native scoring differ. Meilisearch and Typesense use unions of per-term searches. These scores apply only to this adaptation.

### BEIR SciFact

5,183 passages and 300 queries. Official BEIR test qrels projected onto available document IDs. Clipped text and shortened questions make this an adapted evaluation.

| Engine | nDCG@10 | MRR@10 | Recall@100 |
| --- | ---: | ---: | ---: |
| SIFT 0.9 | 0.6093 | 0.5793 | 0.8409 |
| SIFT 0.10 | 0.6093 | 0.5793 | 0.8409 |
| SIFT 0.11 | 0.6093 | 0.5793 | 0.8409 |
| SIFT + tokens | 0.6093 | 0.5793 | 0.8409 |
| Direct packing | 0.6093 | 0.5793 | 0.8409 |
| Cache disabled | 0.6093 | 0.5793 | 0.8409 |
| Mapped snapshot | 0.6093 | 0.5793 | 0.8409 |
| SQLite FTS5 | 0.6091 | 0.5790 | 0.8409 |
| Lucene | 0.6071 | 0.5773 | 0.8476 |
| Tantivy | 0.6071 | 0.5773 | 0.8476 |
| PISA + fields | 0.6053 | 0.5724 | 0.8369 |
| Elasticsearch | 0.6071 | 0.5773 | 0.8476 |
| Meilisearch | 0.1354 | 0.1254 | 0.5067 |
| Typesense | 0.1731 | 0.1441 | 0.5006 |
| Vespa | 0.6101 | 0.5823 | 0.8476 |
| SIFT balanced | 0.5399 | 0.5124 | 0.8120 |
| SIFT discovery | 0.2818 | 0.2550 | 0.5386 |

### XQuAD Arabic

240 passages and 240 queries. One question per paragraph with a retained normalized answer, ordered by SHA-256 of question ID. Its annotated parent paragraph is the sole positive. Other passages are distractors. Adapted QA retrieval, not exhaustive relevance judgments.

| Engine | nDCG@10 | MRR@10 | Recall@100 |
| --- | ---: | ---: | ---: |
| SIFT 0.9 | 0.8270 | 0.7940 | 0.9458 |
| SIFT 0.10 | 0.8270 | 0.7940 | 0.9458 |
| SIFT 0.11 | 0.8270 | 0.7940 | 0.9458 |
| SIFT + tokens | 0.8270 | 0.7940 | 0.9458 |
| Direct packing | 0.8270 | 0.7940 | 0.9458 |
| Cache disabled | 0.8270 | 0.7940 | 0.9458 |
| Mapped snapshot | 0.8270 | 0.7940 | 0.9458 |
| SQLite FTS5 | 0.8251 | 0.7915 | 0.9458 |
| Lucene | 0.8236 | 0.7895 | 0.9458 |
| Tantivy | 0.8236 | 0.7895 | 0.9458 |
| PISA + fields | 0.8279 | 0.7941 | 0.9458 |
| Elasticsearch | 0.8236 | 0.7895 | 0.9458 |
| Meilisearch | 0.5026 | 0.4121 | 0.9792 |
| Typesense | 0.3254 | 0.2627 | 0.9333 |
| Vespa | 0.8236 | 0.7894 | 0.9458 |
| SIFT balanced | 0.8270 | 0.7940 | 0.9458 |
| SIFT discovery | 0.4678 | 0.4328 | 0.5792 |

## Versions and sources

| Engine | Version or revision |
| --- | ---: |
| SIFT 0.9 | 0.9.0 |
| SIFT 0.10 | 0.10.0 |
| SIFT 0.11 | 0.11.0 |
| SIFT + tokens | 0.11.0 |
| Direct packing | 0.11.0 |
| Cache disabled | 0.11.0 |
| Mapped snapshot | 0.11.0 |
| SQLite FTS5 | 3.45.1 |
| Lucene | 9.12.3 |
| Tantivy | 0.24.2 |
| PISA + fields | 180d5a8fecd2 |
| Elasticsearch | 8.17.6 |
| Meilisearch | 1.15.2 |
| Typesense | 30.2 |
| Vespa | 8.733.3 |
| SIFT balanced | 0.11.0 |
| SIFT discovery | 0.11.0 |

- [Common Crawl November 2026, CC-MAIN-2026-47](https://data.commoncrawl.org/crawl-data/CC-MAIN-2026-47/wet.paths.gz) · https://commoncrawl.org/terms-of-use (source publishers retain rights)
- [BEIR SciFact, Wadden et al. (2020), Thakur et al. (2021)](https://public.ukp.informatik.tu-darmstadt.de/thakur/BEIR/datasets/scifact.zip) · Claims CC BY 4.0, abstracts ODC-By 1.0. https://github.com/allenai/scifact/blob/master/LICENSE.md
- [XQuAD Arabic, Artetxe et al. (2020), derived from SQuAD v1.1](https://raw.githubusercontent.com/google-deepmind/xquad/7d30520c717524000f0d9d2f9c10a069acd9d285/xquad.ar.json) · CC BY-SA 4.0 https://creativecommons.org/licenses/by-sa/4.0/

### Runner details

- Web ran on Intel(R) Xeon(R) 6975P-C.
- Scifact ran on INTEL(R) XEON(R) PLATINUM 8573C.
- Arabic ran on Intel(R) Xeon(R) Platinum 8370C CPU @ 2.80GHz.
- Long warm-up ran on AMD EPYC 9V74 80-Core Processor.
