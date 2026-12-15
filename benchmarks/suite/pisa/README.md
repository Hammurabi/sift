# PISA baseline

The suite builds [PISA at commit 180d5a8f](https://github.com/pisa-engine/pisa/tree/180d5a8fecd2f69b93229c467440385577e9eb98) and links [the bridge](bridge.cpp) against the native C++ library. The [PISA guide](https://pisa-engine.github.io/pisa/book/guide/querying.html) describes the query pipeline. No external search service is involved.

## Build and verify

Run from the SIFT repository root on an Ubuntu 24.04 x86-64-v3 host. The setup script installs build dependencies with `sudo apt-get` and fetches the pinned repository and its submodules.

```bash
bash benchmarks/suite/pisa.sh
python3 -I benchmarks/suite/smoke.py pisa
```

The setup script builds `target/suite/pisa/sift_pisa` and checks top-100 results, disjunctions, unknown terms, Arabic tokens and reopening the index. Installation and compilation belong outside the timed benchmark. The executable can be moved to an equivalent Ubuntu runner with the shared libraries listed by `ldd`. Use `PISA_JOBS` to adjust the build parallelism. The bridge itself uses one TBB thread.

## What a measurement includes

- **Build.** The bridge verifies contiguous IDs and sends only the normalized body to PISA's whitespace tokenizer. It processes batches of 16,384 documents using PISA's forward builder, then runs native inversion, WAND metadata generation and SIMD-BP128 posting compression. Temporary forward and uncompressed indexes count toward build work. After the build, the adapter keeps the compressed postings, block and document statistics and term lexicon. No ID table is needed because the external ID is always the PISA ordinal plus one.
- **Queries.** A persistent process accepts each token list over pipes. It resolves terms using the PISA lexicon and applies Block-Max WAND with BM25, 128-entry blocks, `k1 = 0.9` and `b = 0.4`. Duplicate tokens contribute once. Results retain PISA's ordering for ties. The adapter returns at most the requested number of matching IDs. There is no application result cache. Reopening the mappings performs PISA's built-in warmup, so first-pass latency is not a measurement with every file page absent from RAM.
- **Footprint.** The adapter reports logical bytes in the three persistent files. The suite separately accounts for SQLite storage of the title, URL and body. PISA is a static, nonpositional baseline in this test. It has no mixed-write workload or phrase-search support here. Compare complete storage totals separately from lexical-index bytes.
