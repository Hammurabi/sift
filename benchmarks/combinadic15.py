"""Exact 64-byte combinatorial codes for selected hashed lexical coordinates.

English and Arabic XQuAD by Artetxe, Ruder and Yogatama, CC BY-SA 4.0,
https://github.com/google-deepmind/xquad . Python 3.10+ standard library.
"""
import argparse
from bisect import bisect_right
from collections import Counter
import math
from pathlib import Path
import json
import random
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from dimensions15 import dataset, features, fingerprint, metrics, HASHES, top


class Coordinates:
    """Rank the selected set in colex order and append two-bit weights."""
    def __init__(self, bits):
        self.n = 1 << bits
        total = 0
        self.starts = []
        while True:
            k = len(self.starts)
            mass = math.comb(self.n, k) << (2*k)
            if total+mass > 1 << 512:
                break
            self.starts.append(total)
            total += mass
        self.limit = len(self.starts)-1
        self.total = total

    def encode(self, row):
        if len(row) > self.limit:
            raise ValueError("too many coordinates")
        rank = weights = 0
        for i, (axis, weight) in enumerate(sorted(row.items())):
            if not (0 <= axis < self.n and 1 <= weight <= 4):
                raise ValueError("invalid point")
            rank += math.comb(axis, i+1)
            weights |= (weight-1) << (2*i)
        k = len(row)
        return (self.starts[k]+(rank << (2*k))+weights).to_bytes(64, "little")

    def decode(self, raw):
        value = int.from_bytes(raw, "little")
        if len(raw) != 64 or value >= self.total:
            raise ValueError("invalid code")
        k = bisect_right(self.starts, value)-1
        payload = value-self.starts[k]
        rank = payload >> (2*k)
        upper, row = self.n, {}
        for j in range(k, 0, -1):
            lo, hi = j-1, upper
            while hi-lo > 1:
                mid = (lo+hi)//2
                if math.comb(mid, j) <= rank:
                    lo = mid
                else:
                    hi = mid
            row[lo] = 1 + ((payload >> (2*j-2)) & 3)
            rank -= math.comb(lo, j)
            upper = lo
        if rank:
            raise ValueError("rank outside shell")
        return row

    def check(self):
        rng = random.Random(1515)
        for k in range(self.limit+1):
            for axes in (range(k), range(self.n-k, self.n), rng.sample(range(self.n), k)):
                row = {t: rng.randrange(1, 5) for t in axes}
                if self.decode(self.encode(row)) != row:
                    raise RuntimeError("coordinate drift")
        for raw in (bytes(63), bytes(65), self.total.to_bytes(64, "little")):
            try:
                self.decode(raw)
            except ValueError:
                continue
            raise RuntimeError("invalid frame accepted")


def evaluate(rows, queries, labels, cap=None, code=None):
    n = len(rows)
    df = Counter(t for r in rows for t in r)
    def importance(t):
        return math.log((n+1)/(df[t]+0.5))

    def select(r):
        keys = sorted(r, key=lambda a: (-(1+math.log(r[a]))*importance(a), a))[:cap]
        return {key: min(4, r[key]) for key in keys}

    if cap is not None:
        selected = [select(r) for r in rows]
        if code:
            stream = b"".join(code.encode(row) for row in selected)
            rows = [code.decode(stream[i:i+64]) for i in range(0, len(stream), 64)]
            if rows != selected or len(stream) != 64*n:
                raise RuntimeError("posting mismatch")
        else:
            rows = selected
    # From here the document words, exact DFs and original counts are no
    # longer used. Recompute the query statistics from the decoded rows.
    df = Counter(t for r in rows for t in r)
    postings = {t: [] for t in df}
    avg = sum(sum(r.values()) for r in rows)/n
    for d, r in enumerate(rows):
        norm = 1.2*(0.25+0.75*sum(r.values())/avg)
        for t, f in r.items():
            postings[t].append((d, importance(t)*2.2*f/(f+norm)))
    lists = []
    for q in queries:
        scores = [0.]*n
        for t in sorted(q):
            for i, value in postings.get(t, ()):
                scores[i] += value
        lists.append([i for i in top(scores) if scores[i] > 0])
    return dict(**metrics(lists, labels), postings=sum(df.values()))


def project(row, n):
    counts = Counter()
    for term, freq in row.items():
        counts[fingerprint(term) % n] += freq
    return counts


def experiment(lang, local):
    rows, questions = dataset(lang, local)
    words = [features(r["context"], False) for r in rows]
    queries = [features(q, False) for q, _ in questions]
    labels = [i for _, i in questions]
    result = dict(lang=lang, sha256=HASHES[lang], documents=len(words), queries=len(labels),
                  uncompressed=evaluate(words, queries, labels), variants=[])
    for bits in (12, 14, 16, 18, 20):
        code = Coordinates(bits)
        code.check()
        projected = [project(r, code.n) for r in words]
        q = [project(r, code.n) for r in queries]
        result["variants"].append(dict(bits=bits, coordinates=code.limit, bytes=64*len(words),
                                       control=evaluate(words, queries, labels, code.limit),
                                       packed=evaluate(projected, q, labels, code.limit, code)))
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("corpus", nargs="?", type=Path)
    args = parser.parse_args()
    print(json.dumps([experiment(lang, args.corpus) for lang in ("en", "ar")], indent=2))
