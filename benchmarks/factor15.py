"""Lossless nonnegative rank-one rectangles on small term-frequency matrices.

Python 3.10+ and the standard library only. Run
python3 -I benchmarks/factor15.py [directory-containing-pinned-XQuAD-files]
XQuAD by Artetxe, Ruder and Yogatama, CC BY-SA 4.0, https://github.com/google-deepmind/xquad
"""
from collections import Counter
import hashlib
import json
from pathlib import Path
import random
import re
import sys
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tensor13 import dataset, HASHES

SEED = 15015
MAX_RANK = 128
PROBES = 256


def require(condition, message):
    if not condition:
        raise ValueError(message)


def put(out, n):
    while n >= 128:
        out.append((n & 127) | 128)
        n >>= 7
    out.append(n)


def gaps(out, values):
    put(out, len(values))
    base = 0
    for v in values:
        put(out, v - base)
        base = v + 1


def row(data):
    out = bytearray()
    put(out, len(data))
    base = 0
    for doc, tf in data.items():  # insertion order is ascending document ID
        put(out, 2 * (doc - base) + int(tf > 1))
        if tf > 1:
            put(out, tf - 2)
        base = doc + 1
    return out


def encode(n, residual, factors):
    out = bytearray(b'FRK1')
    for count in (n, len(residual), len(factors)):
        put(out, count)
    for terms, docs in factors:
        gaps(out, terms)
        gaps(out, docs)
    for data in residual:
        out.extend(row(data))
    return bytes(out)


def decode(raw):
    require(raw.startswith(b'FRK1'), 'bad header')
    data = iter(raw[4:])

    def get():
        x = 0
        for shift in range(0, 35, 7):
            b = next(data, None)
            require(b is not None, 'short integer')
            x |= (b & 127) << shift
            if b < 128:
                return x
        raise ValueError('oversized integer')

    def read_ids(limit):
        result = []
        base = 0
        for _ in range(get()):
            i = base + get()
            require(i < limit, 'bad factor index')
            result.append(i)
            base = i + 1
        require(result, 'empty factor')
        return result

    n, m, rank = get(), get(), get()
    require(0 < n <= 65536 and 0 < m <= 1000000 and rank <= MAX_RANK, 'bad shape')
    factors = [(read_ids(m), read_ids(n)) for _ in range(rank)]
    rows = []
    for _ in range(m):
        base, entries = 0, {}
        for _ in range(get()):
            word = get()
            doc = base + (word >> 1)
            require(doc < n, 'bad residual ordinal')
            entries[doc] = get() + 2 if word & 1 else 1
            base = doc + 1
        rows.append(entries)
    require(next(data, None) is None, 'trailing data')
    return n, rows, factors


def ones(bits):
    while bits:
        low = bits & -bits
        yield low.bit_length() - 1
        bits ^= low


def subtract(data, mask):
    out = {}
    for d, tf in data.items():
        value = tf - ((mask >> d) & 1)
        if value:
            out[d] = value
    return out


def mine(matrix, unit_only):
    # Candidate anchors are complete term supports and intersections of
    # frequent supports. Close each anchor over all containing term rows.
    # Proposals use only documents, never questions or relevance labels.
    residual = [dict(r) for r in matrix]
    factors = []
    def support(r):
        return sum(1 << d for d in r if not unit_only or r[d] == 1)
    supports = [support(r) for r in residual]
    frequent = sorted(range(len(matrix)), key=lambda t: (-len(matrix[t]), t))[:128]
    masks = set(supports)
    for i, t in enumerate(frequent):
        masks.update(supports[t] & supports[u] for u in frequent[:i])
    # Larger rectangles have priority. Recheck availability after each
    # subtraction so overlaps never subtract a frequency below zero.
    by_doc = {}
    for t, r in enumerate(matrix):
        for d in r:
            by_doc.setdefault(d, []).append(t)
    candidates = []
    for mask in sorted(masks):
        size = mask.bit_count()
        if size < 3:
            continue
        anchor = min(ones(mask), key=lambda d: len(by_doc[d]))
        terms = [t for t in by_doc[anchor] if supports[t] & mask == mask]
        if len(terms) >= 2:
            candidates.append(((size - 1) * (len(terms) - 1), mask, terms))
    lengths = [len(row(r)) for r in residual]
    for _, mask, terms in sorted(candidates, reverse=True):
        if len(factors) == MAX_RANK:
            break
        changes = {}
        for t in terms:
            if supports[t] & mask != mask:
                continue
            r = subtract(residual[t], mask)
            cost = len(row(r))
            if lengths[t] > cost:
                changes[t] = r, cost
        if len(changes) < 2:
            continue
        selected = sorted(changes)
        docs = list(ones(mask))
        price = bytearray()
        gaps(price, selected)
        gaps(price, docs)
        if sum(lengths[t] - changes[t][1] for t in selected) <= len(price):
            continue
        factors.append((selected, docs))
        for t in selected:
            residual[t], lengths[t] = changes[t]
            supports[t] = support(residual[t])
    return residual, factors


def reconstruct(residual, factors):
    result = [Counter(r) for r in residual]
    for terms, docs in factors:
        for t in terms:
            result[t].update(docs)
    return result


def contraction(n, rows, factors):
    # Compile a term-to-component directory in memory. Queries contract
    # sparse term weights with rectangles without expanding their cells.
    links = {}
    for i, (terms, _) in enumerate(factors):
        for term in terms:
            links.setdefault(term, []).append(i)

    def evaluate(query):
        scores = [0] * n
        sums = Counter()
        work = 0
        for term, weight in query.items():
            for d, count in rows[term].items():
                scores[d] += count * weight
                work += 1
            for i in links.get(term, ()):
                sums[i] += weight
                work += 1
        for i, total in sums.items():
            if total:
                for d in factors[i][1]:
                    scores[d] += total
                    work += 1
        return scores, work
    return evaluate


def experiment(lang, rows, questions, unit_only):
    def words(text):
        return re.findall(r'\w+', text.casefold())
    docs = [Counter(words(p['context'])) for p in rows]
    vocab = sorted(set().union(*(d.keys() for d in docs)))
    codes = {word: i for i, word in enumerate(vocab)}
    matrix = [{} for _ in vocab]
    for d, counts in enumerate(docs):
        for word, count in counts.items():
            matrix[codes[word]][d] = count
    residual, factors = mine(matrix, unit_only)
    raw = encode(len(docs), matrix, [])
    packed = encode(len(docs), residual, factors)
    direct = zlib.compress(raw, 9)
    trial = zlib.compress(packed, 9)
    n0, m0, f0 = decode(zlib.decompress(direct))
    n1, m1, f1 = decode(zlib.decompress(trial))
    require(n0 == n1 == len(docs) and not f0 and m0 == matrix, 'control mismatch')
    require(reconstruct(m1, f1) == matrix, 'frequency mismatch')
    require(encode(n1, m1, f1) == packed, 'wire round trip')
    for bad in (packed[:-1], packed + b'x'):
        try:
            decode(bad)
        except ValueError:
            continue
        raise AssertionError('malformed stream accepted')
    baseline = contraction(n0, m0, f0)
    candidate = contraction(n1, m1, f1)
    rng = random.Random(SEED)
    queries = [Counter(codes[w] for w in words(q) if w in codes) for q, _ in questions]
    probes = [{i: rng.choice([-7, -2, 1, 5]) for i in rng.sample(range(len(codes)), 32)}
              for _ in range(PROBES)]
    direct_work = trial_work = 0
    for i, q in enumerate(queries + probes):
        a, da = baseline(q)
        b, db = candidate(q)
        require(a == b, 'contraction mismatch')
        if i < len(queries):
            direct_work += da
            trial_work += db
    return dict(lang=lang, dataset_sha256=HASHES[lang], documents=n1, terms=len(matrix),
                nonzero=sum(map(len,matrix)), rank_terms=len(f1),
                factored_units=sum(len(ts)*len(ds) for ts,ds in f1),
                residual_nonzero=sum(map(len,m1)), plain_bytes=len(raw), trial_bytes=len(packed),
                zlib_control_bytes=len(direct), zlib_trial_bytes=len(trial),
                zlib_saved_bytes=len(direct)-len(trial), choose_factor=len(trial)<len(direct),
                query_vectors_verified=len(queries), signed_vectors_verified=len(probes),
                control_accumulations=direct_work, trial_accumulations=trial_work,
                matrix_sha256=hashlib.sha256(raw).hexdigest())


if __name__ == '__main__':
    local = Path(sys.argv[1]) if len(sys.argv)>1 else None
    corpus = {lang:dataset(lang, local) for lang in ('en','ar')}
    print(json.dumps(dict(seed=SEED, zlib=zlib.ZLIB_RUNTIME_VERSION, max_rank=MAX_RANK,
                          results=[experiment(lang, *data, False) for lang,data in corpus.items()],
                          unit_only=[experiment(lang, *data, True) for lang,data in corpus.items()]),
                     indent=2))
