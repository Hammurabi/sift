# Local embedding and reranking

The optional [Python service](../tools/models.py) accepts SIFT's embedding and rerank requests on loopback. A single worker owns the models and combines adjacent requests into small batches. You can run either model alone. The search engine and the token codec work without the service.

## Try it

Run `python3 tools/models.py --self-test` with Python 3.10+ for a local HTTP contract test. It uses a fake backend and only the standard library. Real inference requires PyTorch, Transformers 5 and safetensors, installed separately in your Python environment with the correct CPU or CUDA build. A CPU smoke test used PyTorch 2.11 and Transformers 5.24 with tiny, randomly initialized BERT models. That test checks shapes and loading, and says nothing about relevance or GPU performance.

Supply **trusted local checkpoints** in separate directories, each containing model config, tokenizer files and safetensors weights. Use simple versioned directory names. No model is bundled or downloaded. Models that require remote Python code are unsupported.

```sh
python3 tools/models.py --dir ./models --embed-model encoder-v1 --rerank-model ranker-v1 \
  --dim 256 --device cpu
```

For a CUDA installation try `--device cuda --fp16 --cuda-fraction 0.8`. Check ranking quality at lower precision. Omit `--fp16` to run in float32. In a second shell, pass matching names and dimensions to SIFT. The embedding configuration must also be present for the process creating the document vectors.

```sh
curl --fail http://127.0.0.1:8765/health
export SIFT_EMBED_URL=http://127.0.0.1:8765/v1/embeddings
export SIFT_EMBED_MODEL=encoder-v1
export SIFT_EMBED_DIM=256
export SIFT_RERANK_URL=http://127.0.0.1:8765/v1/rerank
export SIFT_RERANK_MODEL=ranker-v1
sift --dir ./sift-data serve
```

Omit the relevant environment variables when running only one model. Existing document vectors must match the exact encoder, tokenizer, pooling, input length and dimensions. Use a new model name and a fresh store for a change in embedding space. See [ranking](ranking.md) for the retrieval path.

- The encoder must support masked mean pooling and L2 normalization. Choose a native 128-, 256- or 512-component model or one explicitly trained to support the chosen prefix width. The service takes the first `--dim` components before normalization. A generic truncated encoder can lose substantial accuracy. To encode a wider model in 16 bytes while retaining its full input, see [binary projections](projections11.md). The endpoint accepts one input string per request, as sent by SIFT.
- The cross-encoder must accept query/document pairs. Scores use a sigmoid for a single logit and the probability of class 1 for two logits. Both `/rerank` and `/v1/rerank` return all candidate indices. Longer inputs are truncated by the model tokenizer. Check that these conventions match the models you supply.

## Resource limits

| Option | Default | Range and effect |
| --- | --- | --- |
| `--threads` | 2 | 1–64 PyTorch CPU threads |
| `--batch-size` | 8 | 1–64 text rows per call, including chunks from one large rerank request |
| `--max-length` | 256 | 8–2,048 tokens including special tokens, subject to the model limit |
| `--gather-ms` | 2 | 0–50 ms to gather same-model jobs |
| `--pending` | 8 | 1–32 queued requests and at most two additional HTTP handlers |
| `--cuda-fraction` | 0.8 | Fraction in (0, 1] available to PyTorch's CUDA allocator |

Reduce batch size and sequence length first if inference runs out of memory. Both selected models stay resident. Plan CPU RAM and GPU memory separately from SIFT's `--ram-mb`. Use an OS process limit for a hard RAM cap. Requests are limited to 3 MiB and may wait 25 seconds for inference. Saturation can return HTTP 429 or close excess connections. A timeout cancels a queued job. An already running model call finishes. Inspect search warnings for fallbacks. The health endpoint reports worker status and queue depth.

Use this only on a trusted host. The listener binds to `127.0.0.1`, requires its literal Host and port, rejects Origin headers and has no authentication. Local processes can submit text and consume inference resources. Keep the engine and service in the same network namespace.

## Measure relevance

The [evaluation tool](../tools/evaluate.py) compares a live API or a saved ranking to graded URL judgments. The included [five queries](graph.qrels.jsonl) are a smoke test for the four pages in [graph.jsonl](graph.jsonl).

```sh
sift --dir ./eval import docs/graph.jsonl
sift --dir ./eval serve
# In a second shell
python3 tools/evaluate.py docs/graph.qrels.jsonl --k 3 --lexical --save lexical.jsonl
python3 tools/evaluate.py docs/graph.qrels.jsonl --k 3 --save candidate.jsonl
python3 tools/evaluate.py docs/graph.qrels.jsonl --k 3 --run candidate.jsonl --per-query
```

Use a fresh path for each saved run. Saved files contain queries and URLs. Each label row has `q` and a `grades` object mapping exact result URLs to integers from 0 (irrelevant) to 3 (highly relevant). Each offline run row has `q` and an ordered `urls` list. Keep the query sets identical. Evaluate at or below the original retrieval depth.

The report averages nDCG, reciprocal rank, precision and recall at the selected cutoff across queries. nDCG uses exponential gain and log-base-two discounts. All positive grades count toward recall. Precision divides by the full cutoff even for short result lists. Duplicate hits after the first and unjudged URLs earn zero gain. Check unjudged counts, model usage and warnings before attributing differences to ranking. Live latency includes local HTTP overhead and bypasses the query cache. A single pass over the sample is too small for latency or ranking claims.

For a useful comparison, freeze the collection, judge pooled results from all candidate systems without disclosing their order, and hold out representative queries covering languages, navigational searches, rare terms and ambiguous intent. Compare the same cutoff on each run and inspect query-level regressions.
