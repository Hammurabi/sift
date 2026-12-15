"""64-byte sparse support codes over 2,048 to 262,144 axes on pinned XQuAD.
English and Arabic XQuAD by Artetxe, Ruder and Yogatama, CC BY-SA 4.0,
https://github.com/google-deepmind/xquad . Python 3.10+ standard library.
"""
import argparse
from bisect import bisect_right
from collections import Counter, defaultdict
from concurrent.futures import ProcessPoolExecutor
from functools import lru_cache
import hashlib
import json
import math
from pathlib import Path
import random
import re
import struct
import sys
import unicodedata

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tensor13 import dataset, HASHES
from dimensions15 import fingerprint, features, metrics, top

WIDTHS = (11, 12, 13, 14, 16, 18)
HEADER = struct.Struct("<4sBBI")
MAGIC = b"SV16"
POLICIES = ("words", "hybrid", "radix", "normalized", "mixed")
ADAPTIVE = frozenset(("radix", "normalized", "mixed"))


def require(ok, message):
    if not ok:
        raise ValueError(message)


class Shell:
    """One integer encodes the cardinality and colex rank of a support."""
    def __init__(self, bits, budget):
        self.n = 1 << bits
        total = 0
        self.starts = []
        while total + math.comb(self.n, len(self.starts)) <= (1 << budget):
            self.starts.append(total)
            total += math.comb(self.n, len(self.starts)-1)
        self.total = total
        self.capacity = len(self.starts)-1

    def encode(self, axes):
        keys = sorted(axes)
        require(len(keys) <= self.capacity and len(set(keys)) == len(keys)
                and all(0 <= t < self.n for t in keys), "bad support")
        return self.starts[len(keys)] + sum(math.comb(t, j) for j,t in enumerate(keys, 1))

    def decode(self, value):
        require(0 <= value < self.total, "invalid support code")
        k = bisect_right(self.starts, value)-1
        rank = value-self.starts[k]
        upper, result = self.n, []
        for j in range(k, 0, -1):
            lo, hi = j-1, upper
            while hi-lo > 1:
                mid = (lo+hi)//2
                if math.comb(mid, j) <= rank:
                    lo = mid
                else:
                    hi = mid
            result.append(lo)
            rank -= math.comb(lo, j)
            upper = lo
        require(rank == 0, "rank remainder")
        return tuple(reversed(result))


@lru_cache(maxsize=32)
def shell(bits, budget):
    return Shell(bits, budget)


# A lightweight token fold for the normalization ablation only.
FOLD = str.maketrans("أإآٱىکی", "اااايكي")


def words_of(text, normalized):
    if normalized:
        text = "".join(c for c in unicodedata.normalize("NFKC", text)
                       if c != "ـ" and unicodedata.category(c) != "Mn").translate(FOLD)
    for term in re.findall(r"[^\W_]+", unicodedata.normalize("NFC", text.casefold())):
        if normalized:
            for prefix in ("وال", "فال", "كال", "بال", "لل", "ال"):
                if term.startswith(prefix) and len(term) >= len(prefix)+3:
                    term = term[len(prefix):]
                    break
            if term.isascii() and term.isalpha() and term.endswith("s") and len(term) >= 5:
                term = term[:-1]
        yield "w:"+term


def extract(text, policy):
    if policy == "hybrid":
        return features(text, True)
    if policy == "mixed":
        normalized = " ".join(w[2:] for w in words_of(text, True))
        return features(normalized, True)
    return Counter(words_of(text, policy == "normalized"))


def idf(n, df):
    return math.log((n+1)/(df+0.5))


def tables(raw, bits):
    mask = (1 << bits)-1
    rows = []
    for r in raw:
        out = Counter()
        for key, count in r.items():
            out[fingerprint(key) & mask] += count
        rows.append(out)
    df = Counter(t for r in rows for t in r)
    return rows, {t:idf(len(rows), v) for t,v in df.items()}


def choose(counts, importance, k):
    gains = {t: (1+math.log(f))*importance[t] for t,f in counts.items()}
    keys = sorted(gains, key=lambda a: (-gains[a], a))[:k]
    return tuple(sorted(keys)), math.fsum(gains[t] for t in keys)


def build(raw, bits, policy):
    """Only paragraph features enter fitting. All per-axis fit data are discarded."""
    require(policy in POLICIES and bits in WIDTHS and raw, "unsupported code")
    budget = 509 if policy in ADAPTIVE else 512
    levels = [b for b in WIDTHS if b <= bits] if budget == 509 else [bits]
    candidates = [[] for _ in raw]
    for width in levels:
        rows, imp = tables(raw, width)
        codec = shell(width, budget)
        for out, row in zip(candidates, rows, strict=True):
            keys, gain = choose(row, imp, codec.capacity)
            out.append((gain, width, keys))
    expected = []
    body = bytearray(HEADER.pack(MAGIC, bits, POLICIES.index(policy), len(raw)))
    for options in candidates:
        _, width, keys = max(options)
        value = shell(width, budget).encode(keys)
        if budget == 509:
            value |= WIDTHS.index(width) << 509
        body.extend(value.to_bytes(64, "little"))
        expected.append((width, keys))
    data = bytes(body)+hashlib.sha256(body).digest()
    index = Index(data)
    require(expected == index.rows, "sparse support drift")
    return data


class Index:
    """An independent reader. The sole persisted input is the framed code stream."""
    def __init__(self, data):
        require(len(data) >= HEADER.size+32 and hashlib.sha256(data[:-32]).digest() == data[-32:],
                "checksum mismatch")
        magic, bits, kind, n = HEADER.unpack_from(data)
        require(magic == MAGIC and bits in WIDTHS and kind < len(POLICIES)
                and n and len(data) == HEADER.size+64*n+32, "invalid header")
        self.policy = POLICIES[kind]
        self.rows = []
        counts = defaultdict(dict)
        for doc in range(n):
            pos = HEADER.size+64*doc
            v = int.from_bytes(data[pos:pos+64], "little")
            width, budget = bits, 512
            if self.policy in ADAPTIVE:
                level = v >> 509
                require(level < len(WIDTHS) and WIDTHS[level] <= bits, "invalid precision tag")
                width, budget, v = WIDTHS[level], 509, v & ((1 << 509)-1)
            keys = shell(width, budget).decode(v)
            self.rows.append((width, keys))
            for t in keys:
                counts[width].setdefault(t, []).append(doc)
        self.postings = counts
        self.pop = Counter(b for b,_ in self.rows)
        self.importance = {}
        # Estimate the collision-adjusted DF in each resolution. Pool a
        # prefix with its finer descendants for more stable rare cohorts.
        for b in counts:
            mask = (1 << b)-1
            df = Counter()
            size = 0
            for width, keys in self.rows:
                if width >= b:
                    size += 1
                    df.update({key & mask for key in keys})
            self.importance[b] = {key:idf(size, df[key]) for key in counts[b]}

    def project_query(self, query):
        keys = extract(query, self.policy)
        hashed = [fingerprint(k) for k in keys]
        return {b: sorted({t & ((1 << b)-1) for t in hashed}) for b in self.postings}

    def search(self, query, verify=False):
        projected = self.project_query(query)
        scores = [0.]*len(self.rows)
        visits = 0
        for b, keys in projected.items():
            for t in keys:
                ids = self.postings[b].get(t, ())
                visits += len(ids)
                for doc in ids:
                    scores[doc] += self.importance[b][t]
        if verify:
            for doc, (b, axes) in enumerate(self.rows):
                brute = 0.
                for t in projected.get(b, ()):
                    if t in axes:
                        brute += self.importance[b][t]
                require(brute == scores[doc], "posting and direct score mismatch")
        hits = [d for d in top(scores) if scores[d] > 0]
        return hits, (sum(map(len, projected.values())), visits,
                      sum(v > 0 for v in scores))


def control(rows, questions, bits):
    if bits:
        rows, imp = tables(rows, bits)
        def keys_of(q):
            return sorted({fingerprint(k) % (1 << bits) for k in features(q, True)})
    else:
        df = Counter(k for row in rows for k in row)
        imp = {k:idf(len(rows), n) for k,n in df.items()}
        def keys_of(q):
            return sorted(features(q, True))
    postings = defaultdict(list)
    for i, row in enumerate(rows):
        for key in row:
            postings[key].append(i)
    results = []
    for q in questions:
        scores = [0.]*len(rows)
        for key in keys_of(q):
            for d in postings.get(key, ()):
                scores[d] += imp[key]
        results.append([d for d in top(scores) if scores[d] > 0])
    return results, sum(map(len, postings.values()))


def split_metrics(lists, labels, holdout):
    result = metrics(lists, labels)
    for label, keep in (("dev", False), ("heldout", True)):
        rows = [(hit, gold) for hit,gold,h in zip(lists, labels, holdout, strict=True) if h == keep]
        result[label] = dict(queries=len(rows), **metrics(*zip(*rows)))
    return result


def run(arg):
    lang, bits, local = arg
    source, pairs = dataset(lang, local)
    texts = [p["context"] for p in source]
    hybrid = [features(r, True) for r in texts]
    # Materialize and reopen before query or label processing.
    indexes = {}
    for policy in POLICIES:
        raw = hybrid if policy == "hybrid" else [extract(r, policy) for r in texts]
        blob = build(raw, bits, policy)
        indexes[policy] = (Index(blob), len(blob), hashlib.sha256(blob).hexdigest())
    queries, labels = zip(*pairs)
    # Pinned translations retain 48 consecutive article groups of five paragraphs.
    holdout = [d//5 % 4 == 3 for d in labels]
    exact, count = control(hybrid, queries, bits)
    report = dict(lang=lang, dimension=1 << bits, input_sha256=HASHES[lang],
                  documents=len(source), queries=len(pairs), capacity=shell(bits, 512).capacity,
                  uncompressed_hybrid=dict(**split_metrics(exact, labels, holdout), postings=count))
    if bits == WIDTHS[0]:
        exact_full, full_count = control(hybrid, queries, None)
        report["unhashed_hybrid"] = dict(**split_metrics(exact_full, labels, holdout), postings=full_count)
    for policy, (idx, nbytes, digest) in indexes.items():
        raw = [idx.search(q, verify=i % 61 == 0) for i,q in enumerate(queries)]
        lists, ops = zip(*raw)
        per_query = {}
        for label, col in zip(("axis_probes", "posting_visits", "scored_docs"), zip(*ops), strict=True):
            per_query[label] = dict(mean=math.fsum(col)/len(col),
                                    p95=sorted(col)[math.ceil(.95*len(col))-1])
        report[policy] = dict(**split_metrics(lists, labels, holdout), file_bytes=nbytes,
                              codebook_bytes=0, sha256=digest, codes_bytes=64*len(source),
                              postings=sum(len(keys) for _, keys in idx.rows),
                              levels={str(1 << b):n for b,n in sorted(idx.pop.items())},
                              per_query=per_query, verified_scores=len(queries[::61]))
    return report


def select(results):
    # Maximize the unweighted mean of English and Arabic development nDCG.
    # No held-out scores enter this selection. Resolve ties by smaller
    # dimension first and then by policy name.
    dev = defaultdict(list)
    for row in results:
        for name in POLICIES:
            dev[(row["dimension"], name)].append(row[name]["dev"]["ndcg10"])
    best = min(dev, key=lambda k: (-math.fsum(dev[k])/len(dev[k]), k))
    winners = {r["lang"]:r[best[1]] for r in results if r["dimension"] == best[0]}
    return dict(policy=best[1], max_dimension=best[0],
                mean_dev=math.fsum(dev[best])/len(dev[best]),
                heldout_by_language={k:v["heldout"]["ndcg10"] for k,v in winners.items()},
                all_by_language={k:v["ndcg10"] for k,v in winners.items()})


def self_test():
    rng = random.Random(16011)
    for b in WIDTHS:
        for budget in (509,512):
            c = shell(b, budget)
            for k in range(c.capacity+1):
                for keys in (range(k), range(c.n-k, c.n), sorted(rng.sample(range(c.n), k))):
                    require(c.decode(c.encode(keys)) == tuple(keys), "set round trip")
        for p in POLICIES:
            raw = build([extract("test test test", p), extract("example example", p)], b, p)
            require(Index(raw).search("test", True)[0][0] == 0, "reader drift")
            broken = raw[:HEADER.size]+b"\xff"*64+raw[HEADER.size+64:-32]
            for bad in (raw[:-1], raw+b"x", bytes([raw[0] ^ 1])+raw[1:],
                        broken+hashlib.sha256(broken).digest()):
                try:
                    Index(bad)
                except ValueError:
                    pass
                else:
                    raise RuntimeError("bad file accepted")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("corpus", nargs="?", type=Path)
    cli.add_argument("--workers", type=int, default=1, choices=range(1,13))
    cli.add_argument("--self-test", action="store_true")
    args = cli.parse_args()
    self_test()
    if args.self_test:
        print(json.dumps({"self_test": "passed"}))
    else:
        cases = [(lang, b, args.corpus) for lang in ("en", "ar") for b in WIDTHS]
        with ProcessPoolExecutor(args.workers) as pool:
            result = list(pool.map(run, cases))
        print(json.dumps(dict(selection=select(result), rows=result), indent=2, allow_nan=False))
