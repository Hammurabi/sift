"""Fit SIFT's bounded confidence correction from aligned full/compact stores.

One JSON object per line. Supply q, vector and optionally grades (URL -> 0..3).
Split entire query families before fitting. Keep both stores frozen. A full
lexical reference supplies ranking supervision where no grade is available.
No models are contacted. Run with --self-test for an offline numerical check.
"""
import argparse
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import unicodedata

DIM = 14


def read(path):
    examples = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        key = " ".join(unicodedata.normalize("NFKC", row["q"]).casefold().split())
        if not key or key in examples:
            raise ValueError("empty or duplicate normalized query")
        v = row["vector"]
        if not (isinstance(v, list) and len(v) in (128, 256, 512) and any(v)
                and all(type(x) in (float, int) and math.isfinite(x) for x in v)):
            raise ValueError("expected a finite nonzero query vector")
        grades = row.get("grades", {})
        if not isinstance(grades, dict) or any(type(g) is not int or not 0 <= g <= 3
                                              for g in grades.values()):
            raise ValueError("grades must map URLs to integers from 0 through 3")
        examples[key] = row
    if not examples:
        raise ValueError("empty input")
    return examples


def search(args, row, teacher=False, model=None):
    env = {k:v for k,v in os.environ.items() if k not in
           ("SIFT_RERANK_URL", "SIFT_EMBED_URL", "SIFT_FUSION_MODEL", "SIFT_CONFIDENCE_MODEL")}
    env.update(SIFT_FUSION="confidence", SIFT_CONFIDENCE_FEATURES="1")
    if model:
        env["SIFT_CONFIDENCE_MODEL"] = str(model)
    options = ["--lexical"] if teacher else ["--vector", json.dumps(row["vector"])]
    cmd = [args.binary, "--dir", args.teacher if teacher else args.store, "search",
           "--limit", "100", *options, "--", row["q"]]
    result = subprocess.run(cmd, env=env, capture_output=True, timeout=120)
    if result.returncode:
        raise RuntimeError(f"SIFT search failed: {result.stderr[:360]!r}")
    reply = json.loads(result.stdout)
    if reply.get("warnings"):
        raise ValueError("unexpected retrieval fallback")
    if not teacher and reply["semantic"]:
        if reply.get("confidence", {}).get("fitted") != bool(model):
            raise ValueError("SIFT did not apply requested confidence configuration")
    return reply["results"]


def discount(rank):
    return 1.0 / math.log2(rank + 2.0)


def training_pairs(reference, results, grades):
    target = {r["url"]:discount(i) for i,r in enumerate(reference)}
    for i, hit in enumerate(results):
        features = hit.get("confidence_features")
        if features is None:
            continue
        if len(features) != DIM or not all(0 <= f <= 1 for f in features):
            raise ValueError("unexpected SIFT feature layout")
        url = hit["url"]
        if url in grades:
            wanted = (2 ** grades[url] - 1) / 7
        elif reference:
            wanted = target.get(url, 0.0)
        else:
            continue
        yield features, 0.25 * (wanted - discount(i))


def fit(pairs, penalty):
    # Accumulate normal equations and solve the regularized system with
    # pivoting. RAM is independent of the number of example candidates.
    mat = [[float(i == j)*penalty for j in range(DIM+1)] for i in range(DIM)]
    count = 0
    for x, y in pairs:
        count += 1
        for line, w in zip(mat, x):
            for j, v in enumerate([*x, y]):
                line[j] += w*v
    if not count:
        raise ValueError("no supervised confidence candidates")
    for j in range(DIM):
        pick = max(range(j, DIM), key=lambda i: abs(mat[i][j]))
        mat[j], mat[pick] = mat[pick], mat[j]
        scale = mat[j][j]
        mat[j] = [v/scale for v in mat[j]]
        for i in range(DIM):
            if i != j:
                mult = mat[i][j]
                mat[i] = [a-mult*b for a,b in zip(mat[i], mat[j])]
    weights = [max(-1.0, min(1.0, row[-1])) for row in mat]
    return {"format":"sift-confidence-v1", "coefficients":weights}, count


def metrics(reference, results, grades):
    urls = [x["url"] for x in results[:10]]
    gold = {x["url"] for x in reference[:10]}
    out = {}
    if gold:
        out["teacher_overlap10"] = len(gold.intersection(urls)) / len(gold)
    def dcg(scores):
        return sum((2**g - 1)*discount(i) for i,g in enumerate(scores))
    ideal = dcg(sorted(grades.values(), reverse=True)[:10])
    if ideal:
        out["graded_ndcg10"] = dcg(grades.get(url, 0) for url in urls) / ideal
    return out


def run(args):
    train = read(args.training)
    holdout = read(args.holdout)
    if train.keys() & holdout.keys():
        raise ValueError("training and evaluation queries overlap")
    if args.output.exists() or args.teacher.resolve() == args.store.resolve():
        raise ValueError("use distinct stores and a new output file")
    def pairs():
        for row in train.values():
            yield from training_pairs(search(args, row, teacher=True), search(args, row),
                                      row.get("grades", {}))
    model, count = fit(pairs(), args.penalty)
    data = json.dumps(model, allow_nan=False, sort_keys=True) + "\n"
    aggregate = {"baseline": {}, "fitted": {}}
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp)/"candidate.json"
        path.write_text(data, encoding="utf-8")
        for row in holdout.values():
            ref = search(args, row, teacher=True)
            for name, result in aggregate.items():
                hits = search(args, row, model=path if name == "fitted" else None)
                for metric,v in metrics(ref, hits, row.get("grades", {})).items():
                    result.setdefault(metric, []).append(v)
    if not aggregate["baseline"]:
        raise ValueError("no evaluable holdout queries")
    with args.output.open("x", encoding="utf-8") as file:
        file.write(data)
    scores = {name:{k:dict(queries=len(v),mean=statistics.mean(v)) for k,v in stats.items()}
              for name,stats in aggregate.items()}
    return dict(training=len(train), supervised_hits=count, holdout=len(holdout),
                model_bytes=args.output.stat().st_size, scores=scores)


def self_test():
    v = [1.0]+[0.0]*(DIM-1)
    model, count = fit([(v,0.2)], 1)
    assert count == 1 and model["coefficients"] == [0.1]+[0.0]*(DIM-1)
    ref = [{"url":"a"}]
    assert metrics(ref, ref, {"a":3}) == {"teacher_overlap10":1, "graded_ndcg10":1}
    rows = [{"url":u, "confidence_features":v} for u in ("b","a")]
    pairs = list(training_pairs(ref, rows, {}))
    assert pairs[0][1] < 0 < pairs[1][1]
    return {"ok":True}


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--self-test", action="store_true")
    p.add_argument("binary", type=Path, nargs="?")
    p.add_argument("--dir", dest="store", type=Path)
    p.add_argument("--teacher", type=Path)
    p.add_argument("--training", type=Path)
    p.add_argument("--holdout", type=Path)
    p.add_argument("--output", type=Path)
    p.add_argument("--penalty", type=float, default=1.0)
    args = p.parse_args()
    if args.self_test:
        print(json.dumps(self_test()))
    else:
        if not all((args.binary, args.store, args.teacher, args.training, args.holdout, args.output)):
            p.error("provide BINARY --dir --teacher --training --holdout --output")
        if not math.isfinite(args.penalty) or args.penalty < 1e-8:
            p.error("penalty must be finite and at least 1e-8")
        args.binary = args.binary.resolve(strict=True)
        print(json.dumps(run(args), allow_nan=False))
