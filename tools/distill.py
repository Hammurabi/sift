"""Learn compact term priorities from a full SIFT teacher on a training split."""
import argparse
from collections import Counter, defaultdict
from contextlib import closing
import hashlib
import json
from math import exp, isfinite, log1p, log2
import os
from pathlib import Path
import re
import sqlite3
import subprocess


def normalize(query):
    """Conjunctions and disjunctions both become a flat bag of terms."""
    terms = tuple(sorted(set(re.findall(r"[^\W_]+", query.lower())) - {"and", "or", "not"}))
    if len(terms) > 16 or any(len(term.encode()) > 80 for term in terms):
        raise ValueError("expected up to 16 terms, each at most 80 bytes")
    return terms


def queries(path):
    samples = Counter()
    with path.open("rb") as stream:
        for i in range(100_001):
            raw = stream.readline(2049)
            if not raw:
                return samples
            if len(raw) > 2048 or i >= 100_000:
                raise ValueError("query file exceeds 100000 lines or 2048 bytes per line")
            terms = normalize(raw.decode("utf8"))
            if terms:
                samples[terms] += 1
    return samples


def priority(teacher, reduced):
    """NDCG loss after removing a term. The full teacher supplies all gains."""
    if not teacher:
        return 0.0
    # SIFT's lexical scores are descending. Use a query-scaled soft target,
    # with a rank prior to provide deterministic supervision for ties.
    best = teacher[0][1]
    scale = max(abs(best)*0.5, 1e-12)
    gains = {key: exp((score-best)/scale)/(rank+1) for rank, (key, score) in enumerate(teacher)}

    def dcg(rows):
        return sum(gains.get(key, 0)/log2(rank+2) for rank, (key, _) in enumerate(rows))

    return min(1.0, max(0.0, 1.0-dcg(reduced)/dcg(teacher)))


def train(samples, search, cap):
    """Repeated queries add demand, teacher disagreement adds impact."""
    values = defaultdict(float)
    supported = 0
    for terms, count in sorted(samples.items()):
        teacher = search(terms)
        if not teacher:
            continue
        supported += count
        for i, term in enumerate(terms):
            ablated = terms[:i] + terms[i+1:]
            reduced = search(ablated) if ablated else []
            loss = priority(teacher, reduced)
            if loss:
                values[term] += count * loss
    if not values:
        raise ValueError("no term changed the teacher top ten on this split")
    scale = log1p(max(1.0, max(values.values())))
    weights = {
        word: max(1, round(255 * log1p(value)/scale))
        for word, value in sorted(values.items(), key=lambda kv: (-kv[1], kv[0]))[:cap]
    }
    return weights, supported


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--sift", type=Path, required=True, help="path to the SIFT executable")
    p.add_argument("--dir", type=Path, required=True, help="full teacher store without sparse rows")
    p.add_argument("--train-queries", type=Path, required=True, help="one UTF-8 query per line")
    p.add_argument("--holdout", type=Path, help="reject training queries also present in this file")
    p.add_argument("--out", type=Path, required=True, help="new JSON file, never overwritten")
    p.add_argument("--max-terms", type=int, default=4096)
    args = p.parse_args()
    if not 1 <= args.max_terms <= 4096:
        p.error("--max-terms must be between 1 and 4096")
    if args.out.exists():
        p.error("output already exists")
    samples = queries(args.train_queries)
    if not samples or sum(samples.values()) > 16_384:
        p.error("provide 1 to 16384 nonempty training queries")
    if args.holdout:
        heldout = queries(args.holdout)
        if not heldout:
            p.error("empty holdout")
        if not heldout.keys().isdisjoint(samples):
            p.error("train and holdout queries overlap after normalization")
        del heldout
    binary = args.sift.resolve(strict=True)
    root = args.dir.resolve(strict=True)
    env = {k:v for k,v in os.environ.items() if not k.startswith("SIFT_")}
    calls = 0

    def search(terms):
        nonlocal calls
        calls += 1
        raw = subprocess.check_output(
            [binary, "--dir", root, "search", " OR ".join(terms), "--lexical", "--limit", "10"],
            env=env, timeout=90)
        hits = [(int(h["id"]), float(h["score"])) for h in json.loads(raw)["results"]]
        if not all(isfinite(score) for _, score in hits):
            raise ValueError("non-finite teacher score")
        return hits

    # Refuse a lossy teacher and discard training if another writer commits
    # during the experiment. data_version is comparable on this connection.
    uri = (root/"sift.sqlite3").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        version = db.execute("PRAGMA data_version").fetchone()
        if db.execute("SELECT 1 FROM docs WHERE discovery=1 LIMIT 1").fetchone():
            p.error("the teacher index contains sparse postings")
        weights, supported = train(samples, search, args.max_terms)
        if db.execute("PRAGMA data_version").fetchone() != version:
            raise RuntimeError("the teacher index changed while training")
    # Leave room for punctuation, JSON escaping and the format version.
    def encode():
        return (json.dumps(dict(version=1, terms=weights), sort_keys=True, ensure_ascii=False,
                           separators=(",", ":")) + "\n").encode()
    model = encode()
    while len(model) > 256*1024:
        weights = dict(list(weights.items())[:len(weights)*9//10])
        model = encode()
    with args.out.open("xb") as out:
        out.write(model)
    print(json.dumps(dict(training_queries=sum(samples.values()), supported_queries=supported,
                          teacher_calls=calls, terms=len(weights), bytes=len(model),
                          holdout_checked=bool(args.holdout), sha256=hashlib.sha256(model).hexdigest())))


if __name__ == "__main__":
    main()
