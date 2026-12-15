"""Fit query-intent weights from graded examples by replaying the SIFT ranker."""
import argparse
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import unicodedata

sys.path.insert(0, str(Path(__file__).resolve().parent))
from evaluate import read_rows, score

GRID = [i/20 for i in range(1,20)]


def normalize(text):
    return " ".join(unicodedata.normalize("NFKC", text).casefold().split())


def rows(path):
    data = read_rows(path)
    if len({normalize(q) for q in data}) != len(data):
        raise ValueError("duplicate normalized query")
    for sample in data.values():
        vec = sample.get("vector")
        if (not isinstance(vec,list) or len(vec) not in (128,256,512) or
                not all(type(n) in (int,float) and math.isfinite(n) for n in vec) or not any(vec)):
            raise ValueError("expected a finite nonzero query embedding")
        score(sample["grades"], [], 10)
    return data


def search(binary, store, sample, model=None, equal=False):
    env = {k:v for k,v in os.environ.items() if k not in
           ("SIFT_FUSION_MODEL","SIFT_RERANK_URL","SIFT_EMBED_URL")}
    env["SIFT_FUSION"] = "equal" if equal else "adaptive"
    if model is not None:
        env["SIFT_FUSION_MODEL"] = str(model)
    result = subprocess.run([binary, "--dir", store, "search", sample["q"], "--vector",
                             json.dumps(sample["vector"]), "--limit","10"],
                            env=env, capture_output=True, timeout=120)
    if result.returncode:
        raise RuntimeError(f"query failed: {result.stderr[:360]!r}")
    reply = json.loads(result.stdout)
    if reply["warnings"] or (not equal and reply["semantic"] and "fusion" not in reply):
        raise ValueError("ranker did not apply the requested settings")
    grade = score(sample["grades"], [x["url"] for x in reply["results"]], 10)
    return reply.get("fusion"), grade["ndcg"]


def write(path, weights):
    with path.open("x", encoding="utf8") as stream:
        json.dump({"format":"sift-fusion-v1","weights":weights},stream,indent=2,sort_keys=True)
        stream.write("\n")


def fit(binary, store, labels, directory, penalty):
    groups = {}
    for sample in labels.values():
        blend, _ = search(binary, store, sample)
        if blend:
            group = groups.setdefault(blend["intent"], [blend["lexical_weight"], []])
            group[1].append(sample)
    if not groups:
        raise ValueError("no query with a positive semantic candidate")
    weights = {}
    counts = {}
    for intent, (prior, examples) in sorted(groups.items()):
        counts[intent] = len(examples)
        def objective(weight):
            model = directory/f"{intent}-{weight}.json"
            write(model,{intent:weight})
            values = []
            for sample in examples:
                actual, grade = search(binary, store, sample, model)
                if not actual or actual["lexical_weight"] != weight:
                    raise ValueError("model was not applied or the index changed")
                values.append(grade)
            return (sum(values)-penalty*(weight-prior)**2, -abs(weight-prior))
        weights[intent] = max(GRID,key=objective)
    return weights, counts


def run(args):
    labels = rows(args.training)
    holdout = rows(args.holdout)
    if set(map(normalize,labels)) & set(map(normalize,holdout)):
        raise ValueError("training and evaluation queries overlap")
    if args.output.exists():
        raise ValueError("choose a new model path")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        weights, counts = fit(args.binary, args.store, labels, root, args.penalty)
        model = root/"fitted.json"
        write(model,weights)
        metrics = {}
        for name, options in [("equal",dict(equal=True)),("adaptive",{}),("fitted",dict(model=model))]:
            metrics[name] = statistics.mean(search(args.binary,args.store,x,**options)[1]
                                             for x in holdout.values())
        write(args.output,weights)
    return dict(training=len(labels), groups=counts, holdout=len(holdout), weights=weights, ndcg10=metrics)


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary",type=Path)
    parser.add_argument("--dir",dest="store",type=Path,required=True)
    parser.add_argument("--training",type=Path,required=True)
    parser.add_argument("--holdout",type=Path,required=True)
    parser.add_argument("--output",type=Path,required=True)
    parser.add_argument("--penalty",type=float,default=1.0)
    args=parser.parse_args()
    if not math.isfinite(args.penalty) or args.penalty<0:
        parser.error("penalty must be finite and nonnegative")
    args.binary=args.binary.resolve(strict=True)
    print(json.dumps(run(args), allow_nan=False))
