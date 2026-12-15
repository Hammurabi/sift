#!/usr/bin/env python3
"""Fit SIFT nested binary projections and measure held-out cosine neighbor overlap."""

import argparse
import json
from pathlib import Path

import numpy as np


WIDTHS = (128, 256, 512)
FORMAT = "sift-pca-itq-v1"


def unit(x):
    norms = np.linalg.norm(x, axis=1, keepdims=True)
    if not np.isfinite(norms).all() or (norms == 0).any():
        raise ValueError("embeddings must be finite and nonzero")
    return x / norms


def matrix(path, limit, seed):
    data = np.load(path, mmap_mode="r", allow_pickle=False)
    if data.ndim != 2 or not len(data) or data.shape[1] not in WIDTHS or data.dtype.kind != "f":
        raise ValueError("expected an N by 128, 256 or 512 floating-point .npy matrix")
    if len(data) > limit:
        take = np.random.default_rng(seed).choice(len(data), limit, replace=False)
        data = data[np.sort(take)]
    # SIFT receives f32 input and accumulates in f64.
    return unit(data.astype(np.float32).astype(np.float64))


def fit(x, bits, iterations, model):
    """Rotate disjoint PCA subspaces so each nested prefix retains its variance."""
    if min(x.shape[0] - 1, x.shape[1]) < bits:
        raise ValueError("need at least bits input dimensions and bits + 1 training rows")
    if not model or model.strip() != model or len(model.encode()) > 512:
        raise ValueError("invalid embedding model identifier")
    mean = x.mean(axis=0)
    centered = x - mean
    variance, basis = np.linalg.eigh(centered.T @ centered)
    if variance[-1] <= 1e-12:
        raise ValueError("training vectors are constant")
    pieces = []
    start = 0
    for stop in WIDTHS:
        if stop > bits:
            break
        block = basis[:, ::-1][:, start:stop]
        # Resolve eigenvector sign ambiguity before iteration.
        block = block * np.sign(block[np.abs(block).argmax(axis=0), np.arange(stop-start)])
        latent = centered @ block
        rotation = np.eye(stop - start)
        for _ in range(iterations):
            binary = np.where(latent @ rotation >= 0, 1., -1.)
            left, _, right = np.linalg.svd(latent.T @ binary, full_matrices=False)
            rotation = left @ right
        pieces.append((block @ rotation).T)
        start = stop
    return {"format": FORMAT, "model": model, "mean": mean.tolist(),
            "rows": np.vstack(pieces).tolist()}


def hadamard(x):
    """Match vector.rs rotate(), including SplitMix64 seeds and butterfly order."""
    y = x.copy()
    seed = 0xf13a78c2c49c01d5
    mask = (1 << 64) - 1
    for _ in range(2):
        for col in range(y.shape[1]):
            seed = (seed + 0x9e3779b97f4a7c15) & mask
            z = ((seed ^ (seed >> 30)) * 0xbf58476d1ce4e5b9) & mask
            z = ((z ^ (z >> 27)) * 0x94d049bb133111eb) & mask
            if (z ^ (z >> 31)) & 1:
                y[:, col] *= -1
        half = 1
        while half < y.shape[1]:
            pairs = y.reshape(len(y), -1, 2 * half)
            left = pairs[:, :, :half].copy()
            right = pairs[:, :, half:]
            pairs[:, :, :half] = left + right
            right[:] = left - right
            half *= 2
    return unit(y)


def project(x, artifact):
    rows = np.asarray(artifact["rows"], dtype=np.float64)
    mean = np.asarray(artifact["mean"], dtype=np.float64)
    if (artifact["format"] != FORMAT or rows.ndim != 2 or len(rows) not in WIDTHS
            or rows.shape[1] != x.shape[1] or len(rows) > x.shape[1]
            or mean.shape != (x.shape[1],) or not np.isfinite(mean).all()
            or not np.allclose(np.linalg.norm(rows, axis=1), 1., atol=1e-5)):
        raise ValueError("incompatible projection")
    return unit((x - mean) @ rows.T)


def evaluate(docs, queries, artifact, k):
    if len(docs) < k or docs.shape[1] != queries.shape[1]:
        raise ValueError("check document count, k and embedding dimensions")
    # Bound peak memory. Ties always favor earlier document IDs.
    def top(d, q):
        for i in range(0, len(q), 32):
            scores = q[i:i+32] @ d.T
            yield from np.argsort(-scores, axis=1, kind="stable")[:, :k]

    truth = [set(ids) for ids in top(docs, queries)]

    def overlap(d, q):
        hits = sum(len(exact.intersection(ids)) for exact, ids in zip(truth, top(d, q)))
        return round(hits / (len(queries) * k), 6)

    results = []
    for method in ("hadamard2", "pca-itq"):
        d, q = (hadamard(docs), hadamard(queries)) if method == "hadamard2" else (
            project(docs, artifact), project(queries, artifact))
        for bits in WIDTHS:
            if bits > d.shape[1]:
                break
            signs = np.where(d[:, :bits] >= 0, 1., -1.)
            probe = unit(q[:, :bits])
            results.append(dict(method=method, bits=bits, payload_bytes=bits // 8,
                                asymmetric_overlap=overlap(signs, probe),
                                hamming_overlap=overlap(signs, np.where(probe >= 0, 1., -1.))))
    return dict(documents=len(docs), queries=len(queries), dimensions=docs.shape[1], k=k,
                target="float cosine top-k neighbors, exhaustive search", results=results)


def self_test():
    rng = np.random.default_rng(11)
    basis = rng.normal(size=(32, 256))
    # Synthetic data has a shared 32-dimensional subspace plus independent noise.
    def sample(n):
        x = rng.normal(size=(n, 32)) @ basis + rng.normal(size=(n, 256))
        return unit(x.astype(np.float32).astype(np.float64))

    train, docs, queries = sample(2048), sample(1024), sample(96)
    artifact = json.loads(json.dumps(fit(train, 256, 6, "manual"), allow_nan=False))
    rows = np.asarray(artifact["rows"])
    assert np.allclose(rows @ rows.T, np.eye(len(rows)), atol=1e-10)
    assert np.allclose(project(train, artifact).mean(axis=0), 0, atol=.02)
    assert np.packbits([False, True, True, True, True, True, True, False])[0] == 0x7e
    short = fit(train, 128, 6, "manual")
    assert np.allclose(short["rows"], rows[:128])
    for dim in WIDTHS:
        impulse = np.zeros((1, dim))
        impulse[0, 5] = 1
        x = hadamard(impulse)
        assert dim // 4 < np.count_nonzero(x >= 0) < dim * 3 // 4
        assert np.mean(np.abs(x)) * np.sqrt(dim) > .6
    try:
        fit(train, 512, 1, "manual")
    except ValueError:
        pass
    else:
        raise AssertionError("accepted oversized projection")
    metrics = evaluate(docs, queries, artifact, 10)
    assert len(metrics["results"]) == 4
    assert all(0 <= r["asymmetric_overlap"] <= 1 and 0 <= r["hamming_overlap"] <= 1
               for r in metrics["results"])
    return dict(synthetic=True, seed=11, training_rows=len(train), iterations=6,
                numpy=np.__version__, **metrics)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(required=True, dest="operation")
    train = sub.add_parser("fit")
    train.add_argument("training", type=Path)
    train.add_argument("output", type=Path)
    train.add_argument("--model", default="manual")
    train.add_argument("--bits", type=int, choices=WIDTHS, default=128)
    train.add_argument("--iterations", type=int, default=10)
    train.add_argument("--max-samples", type=int, default=32768)
    test = sub.add_parser("evaluate")
    test.add_argument("projection", type=Path)
    test.add_argument("documents", type=Path)
    test.add_argument("queries", type=Path)
    test.add_argument("--max-documents", type=int, default=32768)
    test.add_argument("--max-queries", type=int, default=512)
    test.add_argument("--k", type=int, default=10)
    sub.add_parser("self-test")
    args = parser.parse_args()
    if args.operation == "fit":
        if not (1 <= args.iterations <= 100 and args.max_samples > args.bits):
            parser.error("expected 1..100 iterations and more samples than bits")
        x = matrix(args.training, args.max_samples, 11)
        data = fit(x, args.bits, args.iterations, args.model)
        # Never overwrite a projection that could be bound to a live store.
        with args.output.open("x", encoding="utf-8") as f:
            json.dump(data, f, allow_nan=False, separators=(",", ":"))
        result = dict(path=str(args.output), training_rows=len(x), bits=args.bits)
    elif args.operation == "evaluate":
        if min(args.max_documents, args.max_queries, args.k) < 1:
            parser.error("limits and k must be positive")
        artifact = json.loads(args.projection.read_text(encoding="utf-8"))
        result = evaluate(matrix(args.documents, args.max_documents, 12),
                          matrix(args.queries, args.max_queries, 13), artifact, args.k)
    else:
        result = self_test()
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
