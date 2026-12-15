# Progressive vector scoring and residual codes

A 64-byte document code keeps the signs of 512 projected coordinates. A
large positive coordinate and a small positive coordinate receive the
same bit. With the new 48-byte option, SIFT spends the first 32 bytes on
signs and the remaining 16 on a learned approximation of the missing
magnitudes and correlations.

The [original sign formats](projections11.md) remain the default.
Progressive scoring works automatically on those codes. The residual
format needs a fitted projection and a fresh vector index. It works with
both SQLite lookup bands and the optional packed vector index.

## Fit and check a model

Use three disjoint sets of vectors from the same encoder. Each input is a
floating-point NumPy matrix, one row per item, with 256 or 512 columns.
Train on pages representative of the target collection. Reserve independent
documents and queries for evaluation. Do not train on the test queries.

```sh
export OPENBLAS_NUM_THREADS=1
python3 -I tools/projections.py fit train.npy encoder-rpq.json \
  --model encoder-v1 --bits 256 --residual --clusters 32 --iterations 6
python3 -I tools/projections.py evaluate encoder-rpq.json docs.npy queries.npy --k 10
```

The fitting tool requires NumPy and at least 257 training rows. More
diverse rows give the residual codebooks more examples. By default, training
samples at most 32,768 documents. A name of `manual` matches embeddings
provided directly without a configured encoder. The output path must be
new. Use the same file bytes and model name on every writer and reader.

```sh
export SIFT_EMBED_MODEL=encoder-v1
export SIFT_VECTOR_PROJECTION="$PWD/encoder-rpq.json"
sift --dir ./residual import pages-with-embeddings.jsonl
sift --dir ./residual pack
sift --dir ./residual check
sift --dir ./residual search "" --vector "$(cat query-vector.json)"
```

Here each document carries a JSON `embedding` array. The query array
uses the same input width as training. For automatic embeddings, set the
[embedding endpoint](models.md) and the original input dimension. Leave
`SIFT_VECTOR_BITS` unset or use `256`. Residual scoring requires the
asymmetric metric. Adaptive widths and Hamming distance apply only to
ordinary sign codes.

SIFT binds the BLAKE3 hash of the projection artifact to the vector store.
Keep a backup of this file. Changing the fit or embedding model requires
re-encoding documents. Storage estimates must include the shared artifact,
vector table, lookup structures and row IDs in addition to the payloads.

## What occupies 48 bytes

| Bytes, zero based | Contents | Purpose |
| --- | --- | --- |
| 0–31 | 256 signs, most significant bit first | Lookup and first similarity estimate |
| 32 | Shared semantic cluster ID | Select one correction per cluster |
| 33–46 | Fourteen product codes | Select a residual vector for each coordinate range |
| 47 | Logarithmic reconstruction norm | Correct the final cosine estimate |

Training first fits the existing PCA and iterative quantization transform
and normalizes its 256-dimensional output. For each projected coordinate,
the first approximation uses its sign and the mean absolute value learned
from training examples. K-means on normalized vectors learns between 1
and 256 semantic clusters. Documents assigned to the same center share
the mean residual of that cluster.

The remaining error is split into fourteen contiguous ranges. The boundary
rule approximately equalizes the sum of per-coordinate RMS errors of the
initial sign estimate. A higher-error region gets narrower ranges and
therefore more code bits per coordinate. Each range learns 256 possible
correction vectors after subtraction of the cluster offset.

Let $s$ denote the saved signs, $a$ the shared coordinate magnitudes,
$c_j$ the cluster correction, and $r_b$ the codebook entry selected in
range $b$, extended by zero elsewhere. The approximation is

$$
\hat z = a \odot s + c_j + \sum_{b=1}^{14} r_b.
$$

For each document the writer saves the closest center, the closest
residual word in each range, and the rounded value of
$128 + 64\log_2\lVert \hat z\rVert_2$ clipped to one byte.
The reader computes query dot products against the shared offsets and
codebooks once. A document score takes 32 sign table lookups, one
cluster lookup, fourteen residual lookups and one inverse norm lookup.
The final value is clamped to the cosine range. The shared lookup tables
increase setup work, particularly for small candidate sets.

## Which candidates can be skipped

Once a top-k threshold exists, SIFT checks a conventional sign code after
128 coordinates, then 256 and finally 512 where available. All widths use
the same stored bytes. Given a normalized projected query $q$, retained
width $d$, and a prefix of $m$ signs, the best possible asymmetric score is

$$
U_m =
\frac{\sum_{i\leq m} q_i s_i + \sum_{m<i\leq d}|q_i|}
{\sqrt d\,\lVert q_{1:d}\rVert_2}.
$$

The bound assumes every unread bit agrees. For Hamming distance, the best
case adds no new disagreements. For residual codes, SIFT adds the actual
cluster contribution and an upper bound from each residual table, using
the saved inverse norm. A strict cutoff and floating-point slack protect
ties. This step preserves full-code ordering within the candidate pool.
Approximate bucket probing can still miss documents before scoring.

## Held-out synthetic check

Run `OPENBLAS_NUM_THREADS=1 python3 -I tools/projections.py residual-test`
to reproduce the diagnostic. NumPy 2.2.6, seed 1200. [Recorded run](https://github.com/Hammurabi/sift/actions/runs/49475326856/job/152305408329). A shared 96-dimensional
signal plus independent noise produces 512-dimensional inputs. The test
fits on 4,096 vectors and queries 1,024 separate documents with 96 new
queries. Six iterations, 32 clusters. Development comparisons used a
different seed. The metric is the fraction of the original float cosine
top ten recovered by exhaustive asymmetric scoring.

| Code | Bytes/document | Neighbor overlap |
| --- | ---: | ---: |
| Signed Hadamard | 16 | 29.17% |
| Learned PCA + ITQ | 16 | 44.06% |
| Signed Hadamard | 32 | 46.35% |
| Learned PCA + ITQ | 32 | 44.06% |
| Learned signs + residual | 48 | 64.79% |
| Signed Hadamard | 64 | 66.67% |

On this fixture the 16-byte correction gained 20.73 percentage points
over the same learned signs. The 64-byte sign transform recovered 1.88
points more than the residual codes. The fitted JSON took 4,553,483 bytes.
At a saving of 16 payload bytes per document, it would take roughly 284,593
documents just to offset this file, before database and lookup overhead.
Training libraries and hardware can change floating-point fits.

This diagnostic isolates quantization. It excludes approximate routing,
model inference, HTTP costs and human relevance judgments. Compare on your
own corpus before replacing a deployed sign model.
