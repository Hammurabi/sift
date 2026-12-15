# Semantic compression and multi-vector ranking

[semantic15.py](../tools/semantic15.py) builds a standalone, checksummed search index from precomputed vectors with Python 3.10+ and the standard library. The byte budget counts the entire file. The Rust database and HTTP service remain independent. Compare the packed ranking against your own encoder before choosing a storage policy.

## Try it

Use the same encoder for documents and queries. Each record holds one to 32 nonzero finite vectors of the same dimension, from 1 to 4,096. A document needs a unique string or integer ID. Optional terms are arrays of strings. The tool normalizes terms with case folding and NFC and removes duplicates.

```sh
cat >docs.jsonl <<'JSON'
{"id":"a","vectors":[[1,0,0],[0,1,0]],"terms":["water","ماء"]}
{"id":"b","vectors":[[0,0,1]],"terms":["energy"]}
JSON
echo '{"vectors":[[0,1,0]],"terms":["ماء"]}' >queries.jsonl
python3 -I tools/semantic15.py build docs.jsonl mini.s15 --prototypes 2 --budget-bytes 512 --ranking
python3 -I tools/semantic15.py check mini.s15
python3 -I tools/semantic15.py search mini.s15 '{"vectors":[[0,1,0]],"terms":["ماء"]}' --lexical-weight 0.25 --limit 1
python3 -I tools/semantic15.py evaluate mini.s15 docs.jsonl queries.jsonl --limit 2
python3 -I tools/semantic15.py --self-test
python3 -I tools/semantic15.py --holdout-test
```

The example returns document `a`. Each build requires a new output path. By default the budget covers the shared overhead plus 32 bytes per vector. An explicit `--budget-bytes` must fit the overhead and at least eight bytes per vector. The build returns the file size, code counts and mean reconstruction cosine. Use `--fixed-width 32` for the equal-budget control, `--relative` to normalize gains by prototype error or `--ranking` to prioritize documents near retrieval cutoffs. These switches are mutually exclusive.

## What spends bytes

- Up to 256 shared prototypes use half-precision coordinates. The builder samples up to 2,048 corpus vectors, finds distant initial centers and applies four spherical k-means passes. It quantizes and renormalizes the centers before choosing any code.
- Each vector uses **8, 16, 32, 64 or 128 bytes** including a five-byte descriptor. That descriptor identifies the prototype and representation, stores a half-precision scalar step and records an outward-rounded distance bound. IDs, terms and vector counts share a compressed metadata frame. A SHA-256 digest covers the header, codebook, metadata and codes.
- For each width, candidates include the prototype alone, its correction in a signed Walsh-Hadamard basis at 1, 2, 4 or 8 bits per coefficient, and a sparse correction to large native coordinates with explicit indices. Zero padding extends each vector to a power of two for the transform. Scoring uses the same padded space.
- The allocator greedily ranks upgrades by recovered cosine per extra byte, reconsidering smaller upgrades when necessary. It also checks uniform width ceilings against the same objective. The relative policy divides improvements by the cosine loss of using the prototype alone, floored at one millionth. This gives small angular differences inside tight groups more weight. None of the policies uses evaluation queries. Greedy allocation has no global optimality guarantee.

## Preserving neighbors during compression

The optional `--ranking` policy addresses a failure of mean cosine as a compression objective. In a tight group, even a small change in angle to the prototype can reorder many neighbors. The policy tests a second residual scale at each precision. Let $a$ be a vector’s cosine with its prototype, $p$ the component of its unscaled correction along that prototype and $r$ the length of the orthogonal component. To keep the original angle, solve

$$
t=\frac{\sqrt{1-a^2}}{ar-p\sqrt{1-a^2}}.
$$

The builder tests this scale when $0<a<1$, the denominator is positive and the step fits the codec. For each width it minimizes the sum of cosine loss and the squared change in prototype cosine multiplied by the dimension. Every trial uses the actual rounded half-precision scale.

Up to 64 seeded corpus vectors serve as temporary search probes. For each probe, the builder excludes its source document and finds the midpoint between the tenth and eleventh highest exact document scores. On smaller collections it uses the deepest available adjacent pair. Each candidate pays for its change in probe score relative to its distance from the cutoff plus a regularizing half-gap. Squaring that ratio and clipping it to one limits the influence of a single probe. Summing these penalties with cosine loss gives an estimate of ranking risk for each code. The byte allocator now prioritizes risk reduction per byte. The estimator treats document vectors independently during allocation, while the actual scorer uses their maximum. With fewer than three documents only the geometric correction and cosine loss apply.

The probe sample, thresholds and fitting data occupy no bytes in the file. The extra build cost includes two passes over the corpus vectors for each probe and scoring up to five widths per vector. The algorithm makes no claim to globally optimal rankings.

## How results are ranked

For each query vector, the semantic score takes the maximum reconstructed cosine among a document's vectors. The document cosine is the mean of those maxima. Search maps it to the unit interval before interpolating with IDF-weighted query term coverage using `--lexical-weight` between 0 and 1. The default weight is zero. Ties follow input order.

Each normalized reconstruction lies within its stored radius of a shared center. For a unit query, its cosine with the reconstruction cannot exceed the query-center dot product plus that radius. The same maximum, mean and interpolation preserve those upper bounds. The scorer processes documents by decreasing upper bound and stops only when the next one is strictly below the current cutoff with a floating-point allowance. It evaluates selected residual digits against either query coordinates or transformed query coordinates. Use `--exhaustive` to score every code.

The bound applies to the **packed ranking**. The `evaluate` command compares it against exhaustive scoring of the original floating vectors and checks packed pruning against exhaustive packed search. Supply the original JSONL in build order. The command checks IDs, vector counts and dimensions. The caller must ensure the vectors themselves are unchanged. Evaluation ignores lexical terms and measures agreement with exact nearest neighbors.

## Equal-size self-test

The deterministic fixture contains 180 synthetic documents with 225 vectors of dimension 128. It uses six centers, heterogeneous residual scales and 36 noisy queries derived from the corpus. Each file used 9,289 bytes on the test host, including 1,536 for prototypes and 497 for compressed IDs and terms. Zlib versions can affect metadata size.

| Allocation | Mean cosine | Same first hit / 36 | Shared top ten / 360 | Codes scored / 8,100 |
| --- | ---: | ---: | ---: | ---: |
| Fixed 32 | 0.9559 | 32 | 339 | 2,853 |
| Adaptive | 0.9757 | 28 | 315 | 3,153 |
| Relative | 0.9559 | 32 | 339 | 2,853 |
| Ranking | 0.9076 | 33 | 343 | 3,499 |

**The highest mean cosine lost 24 neighbors.** The adaptive policy assigned 90 codes of eight bytes, 21 of sixteen, 36 of thirty-two and 78 of sixty-four. The relative policy chose 32 bytes throughout this fixture. Ranking recovered 28 neighbors over the adaptive allocation and four over fixed width. It used the five widths on 22, 79, 82, 35 and seven vectors respectively. Use fixed 32 as a control and validate ranking on separate queries. These synthetic numbers measure reconstruction and neighbor agreement only. They provide no evidence of improved human relevance.

The [real English and Arabic question comparison](dimensions15.md) found lower nDCG@10 with this ranking objective than fixed-width codes on signed lexical projections across all tested dimensions.

## Independent synthetic holdout

The `--holdout-test` command uses seed 912705 with 144 new documents, 180 vectors of dimension 96 and eight latent topics. Each vector mixes two topics with independent noise. After all four indexes are built and reopened, the generator draws 40 fresh queries from the same topic distribution without reusing document vectors. This fixture was reserved until the ranking policy was fixed. Each index used 7,670 bytes on the test host.

| Allocation | Mean cosine | Same first hit / 40 | Shared top ten / 400 | Codes scored / 7,200 |
| --- | ---: | ---: | ---: | ---: |
| Fixed 32 | 0.9510 | 36 | 369 | 4,213 |
| Adaptive | 0.9553 | 32 | 367 | 4,246 |
| Relative | 0.9510 | 36 | 369 | 4,213 |
| Ranking | 0.9380 | 34 | 374 | 5,167 |

On this holdout, ranking added five shared neighbors to the fixed baseline but cost two first-place matches and 954 more code evaluations. Use `evaluate` on independent queries from your own encoder to check which tradeoff is preferable.

## Resource limits

The companion loads and validates the whole index, including every residual bound, when opened. Counts above refer to query-time scoring after that validation. Query planning scans all document descriptors and sorts bounds in memory. Building materializes the vectors and candidate codes. The 512 MiB file limit and 64 MiB uncompressed metadata limit do not bound process memory. Encoder weights, source JSONL, query generation and construction memory are external to the file budget.
