# Binary vector storage in SIFT 0.11

Keep the default two-pass signed Hadamard transform for an existing 256- or 512-component index. A fresh index can also use **16-byte codes** from a native 128-component encoder, a prefix of a wider Hadamard transform, or a projection trained on vectors from your collection. The original floats are discarded after indexing. Keep a separate training sample if you plan to retrain.

## Choose a representation

| Setting | Behavior |
| --- | --- |
| `SIFT_EMBED_DIM` | Request 128, 256 or 512 floats from the [model service](models.md). The service also accepts `--dim 128`. Use an encoder trained for the requested width. |
| `SIFT_VECTOR_BITS` | Omit for full width. A fixed 128, 256 or 512 cannot exceed the input or learned output width. Set `adaptive` to choose a prefix by document quality. |
| `SIFT_VECTOR_PROJECTION` | Path to a trusted local JSON matrix fitted with [projections.py](../tools/projections.py). Without a matrix the signed Hadamard transform remains active. |
| `SIFT_EMBED_MIN_QUALITY` | Skip automatic encoder calls below this quality, from 0 to 1 inclusive. The default allows every page. Explicit JSONL vectors are always eligible. |
| `SIFT_VECTOR_METRIC` | `asymmetric` by default. Use `hamming` to compare the two sign codes by XOR and population count. |
| `SIFT_VECTOR_MODE` | `hybrid` by default. Use `rerank` to score only lexical candidates when there are search terms. An explicit vector without terms still retrieves neighbors. |

Adaptive storage uses 16 bytes below quality 0.55, 32 bytes from 0.55 to below 0.80 and 64 bytes from 0.80, capped by the available projection width. These thresholds are heuristics. A 256-component model cannot create a 64-byte code. Measure actual size with the same pages in separate directories. The table, row IDs and six SQLite band indexes add space beyond these payloads. Candidate reranking avoids global probes on text queries but retains the indexes for direct vector search.

An existing store is bound to its model, input dimension, transform, prefix policy and exact projection file bytes. SIFT rejects incompatible vector reads and writes. Back up the projection file alongside the database and keep settings consistent on all readers and writers. SIFT reads the projection once per process. Use a fresh index when changing encoders, code widths or projection files. Metric and retrieval mode can change without rebuilding. Raising the quality floor affects new ingests and recaptures, leaving untouched documents as they were.

## Fit and evaluate a projection

Install NumPy in the offline training environment. Export three disjoint two-dimensional floating-point `.npy` matrices with one embedding per row and the same encoder settings. Use representative training pages, a held-out document set and held-out queries. Run the diagnostic before deciding which width to deploy.

```sh
python3 tools/projections.py fit train.npy encoder-v1.json --model encoder-v1 --bits 256
python3 tools/projections.py evaluate encoder-v1.json docs.npy queries.npy --k 10

export SIFT_EMBED_MODEL=encoder-v1
export SIFT_VECTOR_PROJECTION="$PWD/encoder-v1.json"
export SIFT_VECTOR_BITS=128
sift --dir ./projected import pages-with-embeddings.jsonl
sift --dir ./projected check
```

For automatic embeddings, also set the endpoint and **input** dimension as described in [models.md](models.md). For unnamed manual vectors the training tool defaults to `manual`. Fit requires more rows than output bits. The tool samples at most 32,768 training rows, 32,768 held-out documents and 512 queries by default. Use `--max-samples`, `--max-documents` and `--max-queries` to adjust these limits. Training uses floating-point matrices and may use substantially more memory than retrieval. The fit command refuses to overwrite an existing projection.

The training tool L2-normalizes vectors, subtracts the training mean and finds principal directions. It learns an orthogonal rotation by alternating sign assignment and a singular value decomposition of the cross-covariance with those signs. It optimizes the first 128 directions together, then directions 129–256 and 257–512 separately when available. This keeps the variance captured by each nested prefix. At runtime SIFT computes only the requested document rows and packs signs most significant bit first. Learned projection costs a dense matrix-vector multiplication per embedding. The untrained transform costs two signed butterfly passes.

For a prefix of length *b*, the default score is the dot product of the projected query prefix and document signs divided by the query prefix norm and √*b*. One query table per byte serves all prefix lengths. A per-width normalization corrects the scale for shorter codes. Hamming scoring uses 1 − 2 × differing bits / *b*. Above 4,096 vectors, ordinary neighbor search uses bounded approximate probes. Filtered queries use an exhaustive scan through 16,384 vectors. A 128-bit code supplies five complete 24-bit bands. Longer codes supply six.

## What the small experiment showed

Run `python3 tools/projections.py self-test` to reproduce the following experiment. NumPy 2.5.5, seed 11, six iterations. The synthetic 256-component inputs have a shared 32-dimensional signal plus independent noise. The test uses 2,048 training examples, 1,024 separate documents and 96 independent queries. Each cell reports the fraction of exact float-cosine top-ten neighbors recovered by exhaustive binary scoring. Document IDs break ties. Floating-point libraries can change fitted signs.

| Code | Payload | Asymmetric overlap | Hamming overlap |
| --- | ---: | ---: | ---: |
| Signed Hadamard | 16 B | 49.79% | 39.06% |
| Learned PCA + ITQ | 16 B | **61.15%** | **45.94%** |
| Signed Hadamard | 32 B | **69.79%** | **55.83%** |
| Learned PCA + ITQ | 32 B | 60.31% | 28.65% |

At 16 bytes the learned transform helped on these synthetic vectors. At 32 bytes the untrained transform recovered more neighbors. The test isolates quantization. It omits approximate probes, lexical candidate selection, model inference, physical index size and human relevance judgments. Before deploying, compare the full paths on graded queries with the [evaluation tool](models.md#measure-relevance).
