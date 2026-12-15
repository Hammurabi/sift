"""Is dimension the bottleneck? Fixed 64-byte document codes on English and Arabic XQuAD.

Only local document statistics enter fitting. This is a hashed lexical vector
experiment. No pretrained encoder, label training, or remote model inference.
XQuAD by Artetxe, Ruder and Yogatama, CC BY-SA 4.0, https://github.com/google-deepmind/xquad
"""
import argparse
from collections import Counter
from concurrent.futures import ProcessPoolExecutor
from functools import lru_cache
import hashlib
import json
import math
from pathlib import Path
import re
import sys
import unicodedata

ROOT = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(ROOT / "tools"), str(ROOT / "benchmarks")]
from tensor13 import dataset, HASHES
import semantic15 as codec


def features(text, grams):
    words = re.findall(r"[^\W_]+", unicodedata.normalize("NFC", text.casefold()))
    counts = Counter("w:"+t for t in words)
    if grams:
        for t in words:
            padded = "^"+t+"$"
            counts.update("g:"+padded[i:i+3] for i in range(len(t)))
    return counts


@lru_cache(maxsize=200000)
def fingerprint(term):
    return int.from_bytes(hashlib.blake2b(term.encode(), digest_size=8).digest(), "little")


def project(row, dim, df, n):
    x = [0.]*dim
    for word, frequency in row.items():
        h = fingerprint(word)
        weight = (1+math.log(frequency)) * (1+math.log((n+1)/(df[word]+1)))
        if word.startswith("g:"):
            weight *= 0.35
        x[h % dim] += weight if h >> 63 else -weight
    if not any(x):
        raise ValueError("zero query after projection")
    return codec.unit(x)


def top(scores):
    return sorted(range(len(scores)), key=lambda d: -scores[d])[:10]


def metrics(lists, labels):
    ranks = [hits.index(label)+1 if label in hits else 0
             for hits, label in zip(lists, labels, strict=True)]
    return dict(ndcg10=math.fsum(1/math.log2(1+r) for r in ranks if r)/len(ranks),
                first=ranks.count(1), found=len(ranks)-ranks.count(0),
                top10_sha256=hashlib.sha256(json.dumps(lists, separators=(",", ":")).encode()).hexdigest())


def packed(source, queries, labels, exact, ranking):
    blob, info = codec.build(source, k=4, fixed_width=None if ranking else 64,
                             budget=ranking or None, ranking=bool(ranking))
    reader = codec.Index(blob)
    # Cache the decoded digits for this offline calculation. The shipping
    # searcher decodes on demand. Check both reader modes for a spaced sample.
    prepared = [codec.decode(codes[0], reader.centers, reader.rotated)
                for _, _, codes in reader.docs]
    lists = []
    checked = 0
    for i, query in enumerate(queries):
        q = codec.unit(query)
        rotated = codec.rotate(q)
        centers = [codec.inner(q, c) for c in reader.centers]
        scores = []
        for j, mode, entries, inv, _ in prepared:
            x = q if mode == 4 else rotated
            cos = min(1., (centers[j]+math.fsum(x[a]*r for a, r in entries))*inv)
            scores.append((1+max(-1., cos))/2)
        ids = top(scores)
        if i % 53 == 0:
            for exhaustive in (False, True):
                result = reader.search({"vectors": [query]}, 10, exhaustive=exhaustive)
                if [r["id"] for r in result["results"]] != ids:
                    raise RuntimeError("offline and live ranking disagree")
            checked += 1
        lists.append(ids)
    shared = sum(len(set(a).intersection(b)) for a,b in zip(exact, lists, strict=True))
    return dict(**info, **metrics(lists, labels), shared=shared, reference_hits=len(lists)*10,
                queries_checked_against_reader=checked)


def run(args):
    lang, dim, grams, local = args
    rows, questions = dataset(lang, local)
    counts = [features(r["context"], grams) for r in rows]
    df = Counter(t for row in counts for t in row)
    docs = [project(r, dim, df, len(rows)) for r in counts]
    queries = [project(features(q, grams), dim, df, len(rows)) for q, _ in questions]
    labels = [i for _, i in questions]
    exact = [top([codec.inner(q, x) for x in docs]) for q in queries]
    source = [dict(id=i, vectors=[x]) for i,x in enumerate(docs)]
    fixed = packed(source, queries, labels, exact, 0)
    ranking = packed(source, queries, labels, exact, fixed["file_bytes"])
    return dict(lang=lang, dimension=dim, trigrams=grams, sha256=HASHES[lang],
                queries=len(labels), documents=len(rows), floating=metrics(exact, labels),
                fixed=fixed, ranking=ranking)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("corpus", nargs="?", type=Path)
    parser.add_argument("--workers", type=int, choices=range(1,9), default=1)
    args = parser.parse_args()
    plans = [(lang, d, g, args.corpus) for lang in ("en", "ar")
             for d, g in [(128, False), (512, False), (1024, False), (512, True), (1024, True), (2048, True)]]
    with ProcessPoolExecutor(args.workers) as pool:
        report = list(pool.map(run, plans))
    print(json.dumps(report, allow_nan=False, indent=2))


if __name__ == "__main__":
    main()
