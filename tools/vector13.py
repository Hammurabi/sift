#!/usr/bin/env python3
"""Compare packed vector formats using separate train, corpus and query matrices.

Run once per native encoder, keeping the document and query rows aligned. Each
.npy file must hold float embeddings from the same encoder within a run. Optional
labels are a JSON array with one list of relevant zero-based row IDs per query.
This offline experiment does not write active SIFT model or routing files.
"""
import argparse
import json
import math
import os
from pathlib import Path
import struct

# Avoid large BLAS thread pools for many small subspace distance products.
os.environ.setdefault("OPENBLAS_NUM_THREADS", "1")
import numpy as np


def unit(x):
    norm = np.linalg.norm(x, axis=1, keepdims=True)
    if not np.all(np.isfinite(norm)) or np.any(norm <= 0):
        raise ValueError("expected finite vectors with positive norms")
    return x / norm


def load(path, train=False, seed=13):
    x = np.load(path, mmap_mode="r", allow_pickle=False)
    if x.ndim != 2 or not len(x) or not 128 <= x.shape[1] <= 4096 or x.dtype.kind != "f":
        raise ValueError(f"{path} requires an N by 128..4096 float matrix")
    if train and len(x) > 4096:
        rows = np.random.default_rng(seed).choice(len(x), 4096, replace=False)
        x = x[np.sort(rows)]
    return unit(np.asarray(x, dtype=np.float32))


def hadamard(x):
    """Orthogonal Walsh-Hadamard transform on the last dimension."""
    n = x.shape[1]
    span = 1
    while span < n:
        groups = x.reshape(len(x), -1, 2 * span)
        a = groups[:, :, :span].copy()
        b = groups[:, :, span:]
        groups[:, :, :span] = a + b
        b[:] = a - b
        span *= 2
    x *= np.float32(1 / math.sqrt(n))
    return x


def rotations(dim, width, seed):
    # A wider code samples additional independent rotations of the same
    # native vector. It does not create additional native encoder dimensions.
    n = 1 << (dim - 1).bit_length()
    rng = np.random.default_rng(seed)
    for start in range(0, width, n):
        sign = rng.choice(np.array([-1, 1], dtype=np.float32), size=n)
        ix = rng.permutation(n)[:min(n, width-start)]
        yield start, n, sign, ix


def project(x, width, seed):
    out = np.empty((len(x), width), dtype=np.float32)
    for start, n, sign, ix in rotations(x.shape[1], width, seed):
        buf = np.zeros((len(x), n), dtype=np.float32)
        buf[:, :x.shape[1]] = x
        out[:, start:start+len(ix)] = hadamard(buf * sign)[:, ix]
    return out


def restore(x, dim, seed):
    # The adjoint maps every candidate back to the same native query space,
    # including documents stored with different precisions within a run.
    out = np.zeros((len(x), dim), dtype=np.float32)
    for start, n, sign, ix in rotations(dim, x.shape[1], seed):
        buf = np.zeros((len(x), n), dtype=np.float32)
        buf[:, ix] = x[:, start:start+len(ix)]
        out += (hadamard(buf) * sign)[:, :dim]
    return out


def pack(values, bits):
    per_byte = 8 // bits
    packed = np.zeros((len(values), values.shape[1] // per_byte), dtype=np.uint8)
    for i in range(per_byte):
        packed |= values[:, i::per_byte] << (bits*i)
    return packed


def unpack(packed, bits):
    per_byte = 8 // bits
    out = np.empty((len(packed), packed.shape[1] * per_byte), dtype=np.uint8)
    for i in range(per_byte):
        out[:, i::per_byte] = (packed >> (bits*i)) & ((1 << bits)-1)
    return out


def scalar_table(train, width, bits, seed):
    magnitudes = np.abs(project(train[:256], width, seed)).ravel()
    levels = 1 << (bits-1)
    # Symmetric empirical bins. Keep the two central levels nonzero.
    values = np.array([a.mean() for a in np.array_split(np.sort(magnitudes), levels)],
                      dtype="<f4")
    values = np.maximum(values, np.float32(1e-8))
    return np.concatenate([-values[::-1], values])


def scalar(x, size, bits, seed, table):
    width = size*8 // bits
    values = np.searchsorted((table[1:]+table[:-1])/2, project(x, width, seed),
                             side="right").astype(np.uint8)
    payload = pack(values, bits)
    decoded = unpack(payload, bits)
    if payload.shape != (len(x), size) or not np.array_equal(decoded, values):
        raise ValueError("invalid scalar code")
    return payload, unit(restore(table[decoded], x.shape[1], seed))


def nearest(x, centers):
    norms = (centers*centers).sum(axis=1)
    out = np.empty(len(x), dtype=np.uint8)
    for i in range(0, len(x), 1024):
        distances = norms[None, :] - 2 * (x[i:i+1024] @ centers.T)
        out[i:i+1024] = distances.argmin(axis=1)
    return out


def fit(x, k, iterations, rng):
    k = min(len(x), k)
    centers = x[rng.choice(len(x), k, replace=False)].copy()
    for _ in range(iterations):
        cid = nearest(x, centers)
        total = np.zeros_like(centers)
        np.add.at(total, cid, x)
        counts = np.bincount(cid, minlength=k)
        keep = counts > 0
        centers[keep] = total[keep] / counts[keep, None]
    return centers


def pq(train, docs, seed, iterations):
    # One 8-bit index for each of 128 disjoint subspaces. No padded axes.
    rng = np.random.default_rng(seed)
    payload = np.empty((len(docs), 128), dtype=np.uint8)
    decoded = np.empty_like(docs)
    params = bytearray()
    for i, block in enumerate(np.array_split(np.arange(train.shape[1]), 128)):
        centers = fit(train[:, block], 256, iterations, rng)
        params.extend(centers.astype("<f4").tobytes())
        payload[:, i] = nearest(docs[:, block], centers)
        decoded[:, block] = centers[payload[:, i]]
    return payload, unit(decoded), len(params)


def residual(train, docs, seed, iterations, segment, local):
    # 127 scalar bytes plus a centroid index. The local variant selects its
    # precision on document reconstruction error alone, never query labels.
    bits_set = (1, 2, 4) if local else (1,)
    tables = {b:scalar_table(train, 1016//b, b, seed) for b in bits_set}
    params = sum(table.nbytes for table in tables.values())
    decoded = np.empty_like(docs)
    payload = np.empty((len(docs), 128), dtype=np.uint8)
    choices = {str(b):0 for b in bits_set}
    rng = np.random.default_rng(seed)
    if not local:
        _, base = scalar(train, 127, 1, seed, tables[1])
        center = fit(train-base, 8, iterations, rng).astype("<f2")
        params += center.nbytes
    for start in range(0, len(docs), segment):
        part = docs[start:start+segment]
        best = None
        for b in bits_set:
            codes, base = scalar(part, 127, b, seed, tables[b])
            if local:
                center = fit(part-base, 8, iterations, rng).astype("<f2")
            book = center.astype(np.float32)
            ix = nearest(part-base, book)
            reconstruction = unit(base + book[ix])
            quality = float(np.sum(part*reconstruction, dtype=np.float64))
            if best is None or quality > best[0]:
                best = (quality, b, codes, ix, reconstruction, center.nbytes)
        _, b, codes, ix, reconstruction, cost = best
        if local:
            params += cost + 1  # one precision tag for this contiguous segment
        choices[str(b)] += 1
        decoded[start:start+len(part)] = reconstruction
        payload[start:start+len(part), :127] = codes
        payload[start:start+len(part), 127] = ix
    return payload, decoded, params, choices


def topk(docs, queries, k):
    batch = max(1, min(64, 1_000_000 // len(docs)))
    output = np.empty((len(queries), k), dtype=np.int64)
    for i in range(0, len(queries), batch):
        scores = queries[i:i+batch] @ docs.T
        output[i:i+batch] = np.argsort(-scores, axis=1, kind="stable")[:, :k]
    return output


def metrics(hits, gold, labels):
    shared = sum(len(set(row) & set(ref)) for row,ref in zip(hits, gold))
    result = {"neighbor_recall_at_k": shared/hits.size}
    if labels is not None:
        discounts = [1/math.log2(i+2) for i in range(hits.shape[1])]
        recalls, gains = [], []
        for found, relevant in zip(hits, labels):
            rel = set(relevant)
            recalls.append(len(set(found) & rel)/len(rel))
            gains.append(sum(w for doc,w in zip(found, discounts) if doc in rel)
                         / sum(discounts[:len(rel)]))
        result.update(judged_recall_at_k=sum(recalls)/len(recalls),
                      binary_ndcg_at_k=sum(gains)/len(gains))
    return result


def benchmark(train, docs, queries, labels, args):
    if len(train) < 256 or train.shape[1] != docs.shape[1] or docs.shape[1] != queries.shape[1]:
        raise ValueError("need 256+ training vectors and matching native widths")
    if len(docs) < args.k:
        raise ValueError("k exceeds document count")
    if labels is not None and not (
        isinstance(labels, list) and len(labels) == len(queries)
        and all(isinstance(row, list) and row and all(type(i) is int and 0 <= i < len(docs)
                for i in row) and len(set(row)) == len(row) for row in labels)
    ):
        raise ValueError("expected one nonempty list of distinct relevant document IDs per query")
    gold = topk(docs, queries, args.k)
    rows = []
    def record(name, payload, decoded, params, **extra):
        # Fixed format descriptor: magic, n, dim, code width, seed, segment
        # size, algorithm ordinal and version. No SQLite or ANN is simulated.
        header = struct.pack("<4s7I", b"SV13", len(docs), docs.shape[1], payload.shape[1],
                             args.seed, args.segment_size, len(rows), 1)
        codec = len(header) + params
        total = payload.nbytes + codec + args.encoder_bytes + args.router_bytes
        hits = topk(decoded, queries, args.k)
        rows.append(dict(format=name, payload_per_doc=payload.shape[1], codec_bytes=codec,
                         total_counted_bytes=total, counted_bytes_per_doc=total/len(docs),
                         mean_reconstruction_cosine=float(np.sum(decoded*docs,
                             dtype=np.float64)/len(docs)), **metrics(hits,gold,labels), **extra))
    for size, bits in [(48,1), (64,1), (128,1), (128,2), (128,4)]:
        width = size*8//bits
        table = scalar_table(train, width, bits, args.seed)
        code, recon = scalar(docs, size, bits, args.seed, table)
        record(f"rotated_{width}x{bits}", code, recon, table.nbytes)
    record("pq_128x8", *pq(train, docs, args.seed, args.iterations))
    for local in (False, True):
        code, recon, cost, choices = residual(train, docs, args.seed, args.iterations,
                                               args.segment_size, local)
        record("local_adaptive_residual" if local else "global_sign_residual",
               code, recon, cost, segments_by_precision=choices)
    return dict(model=args.model, native_width=docs.shape[1], numpy=np.__version__,
                trained_rows=len(train), documents=len(docs), queries=len(queries), k=args.k,
                seed=args.seed, iterations=args.iterations, segment_size=args.segment_size,
                encoder_bytes=args.encoder_bytes, router_bytes=args.router_bytes,
                note="Exhaustive asymmetric cosine. Packed payload and numeric metadata accounting. "
                     "Encoder and router bytes are user-supplied. Excludes serving overhead. "
                     "48 and 64 byte controls are rotated signs, not production SIFT codecs.",
                exact=metrics(gold, gold, labels), rows=rows)


def self_test(args):
    args.seed, args.segment_size, args.k = 13, 64, 5
    args.iterations, args.model = 2, "synthetic-13"
    args.encoder_bytes, args.router_bytes = 12345, 99
    rng = np.random.default_rng(args.seed)
    def sample(n):
        return unit(rng.normal(size=(n, 256)).astype(np.float32))
    train, docs = sample(384), sample(130)
    queries = unit(docs[:12] + 0.1 * sample(12))
    np.testing.assert_allclose(restore(project(docs, 256, 13), 256, 13), docs, atol=1e-6)
    report = benchmark(train, docs, queries, [[i] for i in range(len(queries))], args)
    assert report["exact"]["binary_ndcg_at_k"] == 1
    assert [r["payload_per_doc"] for r in report["rows"]] == [48,64]+[128]*6
    for row in report["rows"]:
        assert 0 <= row["neighbor_recall_at_k"] <= 1
        assert row["total_counted_bytes"] == len(docs)*row["payload_per_doc"]+row["codec_bytes"]+12444
    assert sum(report["rows"][-1]["segments_by_precision"].values()) == 3
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("training", "documents", "queries"):
        parser.add_argument(name, type=Path, nargs="?")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--labels", type=Path)
    parser.add_argument("--model", default="unnamed")
    parser.add_argument("--k", type=int, default=10)
    parser.add_argument("--seed", type=int, default=13)
    parser.add_argument("--iterations", type=int, default=5)
    parser.add_argument("--segment-size", type=int, default=1024)
    parser.add_argument("--encoder-bytes", type=int, default=0)
    parser.add_argument("--router-bytes", type=int, default=0)
    args = parser.parse_args()
    if args.self_test:
        return self_test(args)
    paths = (args.training, args.documents, args.queries)
    if not all(paths) or len({p.resolve(strict=True) for p in paths}) < 3:
        parser.error("use three distinct files for training, documents, and queries")
    if not (1 <= args.iterations <= 100 and 1 <= args.k and 16 <= args.segment_size <= 65536
            and 0 <= args.seed < 2**32 and min(args.encoder_bytes,args.router_bytes) >= 0):
        parser.error("invalid iterations, k, segment size, seed or byte count")
    labels = json.loads(args.labels.read_text(encoding="utf-8")) if args.labels else None
    return benchmark(load(args.training, True, args.seed), load(args.documents),
                     load(args.queries), labels, args)


if __name__ == "__main__":
    print(json.dumps(main(), indent=2, allow_nan=False))
