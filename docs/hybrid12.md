# Adaptive hybrid ranking and cross-language retrieval

SIFT can use a query embedding to retrieve pages whose wording differs from the search text. A shared multilingual encoder can also retrieve a paragraph in English for an Arabic question, or the reverse. The default installation stays lexical unless you supply vectors or configure an encoder.

## Choosing a ranking policy

```sh
SIFT_FUSION=adaptive sift --dir ./catalog serve
```

Use this with an existing [embedding configuration](models.md), or submit a vector in the [search API](api.md). The query and document embeddings must belong to the same model and projection. Changing the fusion setting requires restarting readers. It needs no index rebuild.

SIFT first gathers the usual BM25 and semantic candidates. A missing channel ranks a page at zero contribution. For a positive one-based rank *r*, the channel score is `(k + 1) / (k + r)`. Multiply the lexical score by `2w` and the semantic score by `2(1 − w)`, add them and apply the normal page and freshness boosts. A smaller *k* places more emphasis on the top few positions. The default `SIFT_FUSION=equal` keeps the 0.11 values of *w* = 0.5 and *k* = 60.

Adaptive mode takes the first matching row. These initial coefficients are heuristics. You can fit the lexical weights on a separate set of graded queries.

| Intent | Example | Lexical weight *w* | Pivot *k* |
| --- | --- | ---: | ---: |
| Structured | `intitle:energy`, explicit Boolean expressions, phrases, exclusions or prefixes | 0.90 | 60 |
| Identifier | `RTX 5090`, `0x800701b1` | 0.95 | 24 |
| Question | `why does ice float`, `لماذا يطفو الجليد` | 0.25 | 12 |
| Mixed scripts | `الطاقة solar` | 0.40 | 20 |
| Long | Four or more remaining plain terms | 0.35 | 20 |
| Short | Other plain text | 0.65 | 32 |

The classifier inspects parsed positive terms. Metadata filters apply to both candidate sets. A structured query without an explicit vector stays lexical. With an explicit vector, only pages meeting the lexical expression can enter the result set. A pure vector query uses the original semantic path. A lexical request, missing encoder or empty semantic result keeps the lexical scorer. An optional external reranker can change the first-stage ordering.

An adaptive search that uses semantic hits includes a `fusion` object with `intent`, `lexical_weight` and `pivot`. For an Arabic question, for example, the reported weight can be 0.25 even if no document satisfies every lexical term. In that case only the semantic contribution and page boosts determine the ranking.

## Fitting local weights

Prepare two JSONL files. Each line contains a nonempty `q`, a `vector` of 128, 256 or 512 floating-point components, and `grades`, a mapping from canonical result URLs to integer relevance grades from zero through three. Include at least one positive grade per query. Keep equivalent queries, paraphrases and related entity families in one split. The trainer checks for normalized duplicate queries across files.

```sh
python3 -I tools/fusion.py ./target/release/sift --dir ./catalog \
  --training train.jsonl --holdout validation.jsonl --output fusion.json
SIFT_FUSION=adaptive SIFT_FUSION_MODEL=./fusion.json sift --dir ./catalog serve
```

Keep the catalog fixed during training. The [trainer](../tools/fusion.py) runs the real CLI with explicit vectors and no encoder or external reranker calls. This avoids approximating candidate filtering and boosts. For each intent, it tests lexical weights from 0.05 through 0.95 in steps of 0.05. It maximizes summed nDCG@10 minus `penalty × (weight − default)²`, preferring the closer weight on ties. The default penalty is 1. Queries without a semantic contribution do not influence fitting. Unseen intents keep their defaults. Only after selecting weights does the trainer evaluate equal, adaptive and fitted policies on the held-out queries.

The model contains intent weights, with no training examples or document vectors. Only load a local file from a trusted source. A reader validates the model once, limits it to 4 KiB and rejects unknown classes or out-of-range weights. For an offline check with conflicting channels, run `python3 -I tests/hybrid12.py ./target/release/sift`.

## Arabic and English benchmark

[The benchmark](../tools/crosslingual.py) downloads the [XQuAD translations](https://github.com/google-deepmind/xquad/tree/7d30520c717524000f0d9d2f9c10a069acd9d285) and a public ONNX export of [multilingual E5 small](https://huggingface.co/intfloat/multilingual-e5-small). Use an isolated Python 3.12 environment on Linux.

```sh
python3 -m pip install numpy==2.2.6 onnxruntime==1.22.1 tokenizers==0.21.4
OPENBLAS_NUM_THREADS=1 python3 -I tools/crosslingual.py ./target/release/sift \
  --output cross.json --residual --repo Xenova/multilingual-e5-small \
  --revision 761b726dd34fb83930e26aab4e9ac3899aa1fa78 --graph onnx/model_quantized.onnx
```

The example pins the [measured encoder revision](release12.md#multilingual-search). Without a pin, the first run resolves a concrete encoder revision, verifies downloaded blobs against its metadata and records SHA-256 hashes. To repeat it, supply the saved `encoder.repo`, `encoder.revision` and `encoder.graph` via `--repo`, `--revision` and `--graph`. No downloaded Python model code runs. The optional residual fit uses a temporary directory. Keep the output JSON for per-query ranks, document counts and model metadata. Raw passages and vectors stay out of the report.

* Each of 240 aligned paragraph pairs contributes one question selected by the smallest SHA-256 hash of its ID. A second deterministic hash orders the pairs. The first 140 pairs supply 280 optional training embeddings. The remaining 100 pairs form two separate 100-document indexes. Both language versions of each held-out paragraph stay out of the fit.
* Both English and Arabic queries search both indexes for 400 evaluations. Each question's translated or original parent paragraph is its only judged positive. An unreturned positive has rank zero in the report. Metrics include recall at 1 and 10, MRR@10 and nDCG@10. The same question appears against both target languages.
* E5 uses query and passage prefixes, a 512-token limit, attention-masked mean pooling and unit normalization. Zero-padding the 384 native dimensions to 512 preserves float dot products and enables SIFT's 64-byte sign transform. It adds no signal. The float cosine reference and pure vector retrieval isolate some quantization loss.
* Plain lexical search requires each term. A separate lexical OR control uses the first 24 normalized terms. The hybrid modes submit the full normalized question and the same explicit vector. Packed and SQL use adaptive fusion for the parity check. Both can score the full small vector population. The optional residual mode uses a 256-bit sign prefix and a 16-byte residual, with 32 fitted clusters.
* Small retrieval sets do not measure large-index candidate recall, throughput or capacity. The test never fits fusion weights on the held-out questions. It does not establish what data the pretrained encoder saw. The optional projection fit excludes both language versions of all test examples. This protocol differs from the [shortened lexical-only benchmark](comparison11.md#ranking) and its results should be reported separately.

XQuAD is by Artetxe et al. (2020), derived from SQuAD v1.1 and licensed under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/).
