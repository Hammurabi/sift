#!/usr/bin/env python3
"""Build a budgeted semantic companion index and search its packed codes.

Each JSONL document has an id, one to 32 vectors and optional terms. Queries
have vectors and optional terms. The budget counts the entire serialized file.
See docs/semantic15.md for examples and the scoring and compression details.
"""
import argparse
from collections import Counter
import hashlib
import heapq
import json
import math
from pathlib import Path
import random
import struct
import tempfile
import unicodedata
import zlib

MAGIC = b"SIFT-S15"
HEADER = struct.Struct("<8sHHIII")
CODE = struct.Struct("<BBeB")  # prototype, format, half precision step, radius
WIDTHS = (8, 16, 32, 64, 128)
MAX_INDEX = 512 << 20
MAX_METADATA = 64 << 20
MAX_DIM = 4096
MAX_VECTORS = 32


def require(test, message):
    if not test:
        raise ValueError(message)


def inner(a, b):
    return math.fsum(x*y for x, y in zip(a, b))


def unit(v):
    norm = math.hypot(*v)
    require(0 < norm < math.inf, "expected nonzero finite vector")
    return [x/norm for x in v]


def validate(row, dim=None):
    require(isinstance(row, dict), "expected a JSON object")
    vectors = row.get("vectors")
    require(isinstance(vectors, list) and 1 <= len(vectors) <= MAX_VECTORS,
            "supply one to 32 vectors per row")
    output = []
    for v in vectors:
        require(isinstance(v, list) and 1 <= len(v) <= MAX_DIM and
                all(type(x) in (float, int) for x in v), "invalid embedding")
        dim = dim or len(v)
        require(len(v) == dim, "embedding dimension mismatch")
        output.append(unit(v))
    terms = row.get("terms", [])
    require(isinstance(terms, list) and len(terms) <= 8192 and
            all(isinstance(s, str) and s.strip() and len(s) <= 256 for s in terms),
            "expected a list of nonempty terms")
    return output, sorted({unicodedata.normalize("NFC", s.casefold().strip()) for s in terms})


def validate_id(key):
    require((type(key) is int and -(1 << 63) <= key < 1 << 63) or
            (isinstance(key, str) and 0 < len(key) <= 8192), "invalid or absent document id")


def documents(rows):
    meta, vecs, seen = [], [], set()
    for row in rows:
        part, terms = validate(row, len(vecs[0]) if vecs else None)
        key = row.get("id")
        validate_id(key)
        require(key not in seen, "duplicate document id")
        seen.add(key)
        meta.append([key, len(part), terms])
        vecs.extend(part)
    require(vecs, "empty corpus")
    return meta, vecs


def rotate(x):
    """Fixed signed, zero-padded orthonormal Walsh-Hadamard transform."""
    n = 1 << (len(x)-1).bit_length()
    y = [(-a if (i * 0x9E3779B1).bit_count() & 1 else a)
         for i, a in enumerate(x)] + [0.0] * (n-len(x))
    stride = 1
    while stride < n:
        for i in range(0, n, 2 * stride):
            for j in range(i, i + stride):
                a, b = y[j], y[j + stride]
                y[j], y[j + stride] = a+b, a-b
        stride *= 2
    scale = 1/math.sqrt(n)
    return [a*scale for a in y]


def nearest(x, centers):
    return max(range(len(centers)), key=lambda j: inner(x, centers[j]))


def fit(vecs, k):
    """Deterministic farthest-point seeding and four spherical Lloyd passes."""
    sample = vecs[::max(1, (len(vecs)+2047)//2048)]
    centers = [sample[0]]
    closest = [-1.0]*len(sample)
    for _ in range(1, min(k, len(sample))):
        closest = [max(d, inner(x, centers[-1])) for d, x in zip(closest, sample)]
        i = min(range(len(sample)), key=closest.__getitem__)
        if closest[i] >= 1-1e-12:
            break
        centers.append(sample[i])
    for _ in range(4):
        groups = [[] for _ in centers]
        for x in sample:
            groups[nearest(x, centers)].append(x)
        for j, g in enumerate(groups):
            if g:
                mean = [math.fsum(col) for col in zip(*g)]
                if math.hypot(*mean) > 1e-12:
                    centers[j] = unit(mean)
    return centers


def scheme(dim, width, mode):
    # Modes 0..3 use consecutive rotated coefficients. Mode 4 uses sparse
    # native coordinates with explicit indices and five-bit signed values.
    available = (width-CODE.size)*8
    if mode == 4:
        ix = (dim-1).bit_length()
        return 5, ix, min(dim, available//(ix+5))
    bits = 1 << mode
    return bits, 0, min(1 << (dim-1).bit_length(), available//bits)


def decode(code, centers, rotated, trial=False):
    """Return prototype ID, domain, scaled sparse digits and normalization."""
    j, tag, step, radius = CODE.unpack_from(code)
    mode = tag >> 3
    require(j < len(centers) and mode <= 4 and 0 <= step <= 4 and radius <= 254,
            "invalid residual descriptor")
    bits, ix, n = scheme(len(centers[0]), len(code), mode)
    packed = int.from_bytes(code[CODE.size:], "little")
    entries = []
    for i in range(n):
        digit = packed & ((1 << bits)-1)
        packed >>= bits
        axis = packed & ((1 << ix)-1) if ix else i
        packed >>= ix
        if mode == 4:
            require(axis < len(centers[0]) and (not entries or axis > entries[-1][0]),
                    "invalid sparse coordinate")
        entries.append((axis, step*(2*digit - (1 << bits)+1)))
    require(packed == 0, "nonzero residual padding")
    c = centers[j] if mode == 4 else rotated[j]
    cr = math.fsum(c[i]*r for i, r in entries)
    n2 = 1 + 2*cr + math.fsum(r*r for _, r in entries)
    if trial and n2 < 0.125:
        return None
    require(n2 >= 0.125, "degenerate reconstruction")
    inv = 1/math.sqrt(n2)
    distance = math.sqrt(max(0, 2 - 2*(1+cr)*inv))
    return j, mode, entries, inv, distance


def encode_options(v, centers, rotated, fixed_width=None, ranking=False):
    """One optimum among tested representations at every byte width."""
    j = nearest(v, centers)
    base = inner(v, centers[j])
    residual = [x-y for x, y in zip(v, centers[j])]
    rv = rotate(v)
    rr = [x-y for x, y in zip(rv, rotated[j])]
    sparse = sorted(range(len(v)), key=lambda i: -abs(residual[i]))
    choices = []
    for slot, width in enumerate(WIDTHS):
        if fixed_width and width != fixed_width:
            continue
        # A zero step always represents the prototype itself.
        best = base, CODE.pack(j, slot, 0, 0) + bytes(width-CODE.size)
        best_loss = 1-base + (len(v)*(1-base)**2 if ranking else 0)
        if choices and choices[-1][0] >= 1-1e-12:
            break
        for mode in range(5):
            bits, ix, count = scheme(len(v), width, mode)
            axes = sorted(sparse[:count]) if mode == 4 else range(count)
            target = residual if mode == 4 else rr
            data = [target[i] for i in axes]
            peak = max(map(abs, data))
            if peak < 1e-8:
                continue
            # Fit one step for symmetric odd-integer reconstruction levels.
            top = (1 << bits)-1
            step = peak/top
            for _ in range(3):
                digits = [max(-top, min(top, 2*math.floor(x/(2*step))+1)) for x in data]
                step = inner(data, digits)/inner(digits, digits)
                if step < 1e-8:
                    break
            if step < 1e-8:
                continue
            packed = sum((((d+top)//2) | ((a << bits) if ix else 0)) << (i*(bits+ix))
                         for i, (a, d) in enumerate(zip(axes, digits)))
            payload = packed.to_bytes(width-CODE.size, "little")
            tag = (mode << 3) | slot
            steps = [step]
            if ranking and 0 < base < 1:
                # Match the angle to the prototype by scaling the tangent
                # component. Solving sin(theta)*(1+t*p)=cos(theta)*t*r
                # requires a positive denominator and a representable step.
                c = centers[j] if mode == 4 else rotated[j]
                p = math.fsum(c[a]*d for a, d in zip(axes, digits))
                r = math.sqrt(max(0., inner(digits, digits)-p*p))
                sine = math.sqrt(1-base*base)
                denom = base*r - sine*p
                if denom > 0 and 1e-8 < sine/denom <= 4:
                    steps.append(sine/denom)
            for scale in steps:
                code = CODE.pack(j, tag, scale, 0) + payload
                # Only compare reconstructions derived from the serialized values.
                parts = decode(code, centers, rotated, trial=True)
                if parts is None:
                    continue
                _, _, entries, inv, distance = parts
                x = v if mode == 4 else rv
                quality = min(1., (base + math.fsum(x[i]*r for i, r in entries))*inv)
                radial_error = 1-distance*distance/2-base
                loss = 1-quality + (len(v)*radial_error**2 if ranking else 0)
                if loss < best_loss:
                    best_loss = loss
                    best = quality, CODE.pack(j, tag, scale, min(254, math.ceil(127*distance))) + payload
        if ranking or not choices or best[0] > choices[-1][0] + 1e-12:
            choices.append(best)
    return choices


def allocate(options, capacity, weights):
    """Greedy quality-per-byte upgrades. Reconsider smaller steps as space runs out."""
    remaining = capacity - WIDTHS[0]*len(options)
    require(remaining >= 0, "budget cannot fit minimum codes")
    selected = [0]*len(options)
    heap = []

    def queue(i):
        current = selected[i]
        value, code = options[i][current]
        gains = [(weights[i]*(value-new_value)/cost, i, j, cost)
                 for j, (new_value, new_code) in enumerate(options[i])
                 if j > current and (cost := len(new_code)-len(code)) <= remaining]
        if gains:
            heapq.heappush(heap, min(gains))

    for i in range(len(options)):
        queue(i)
    while heap and remaining >= WIDTHS[0]:
        _, i, j, cost = heapq.heappop(heap)
        if cost <= remaining:
            selected[i] = j
            remaining -= cost
        queue(i)
    assignment = [row[i] for i, row in zip(selected, options)]
    def utility(choices):
        return math.fsum(w*c[0] for w, c in zip(weights, choices))

    # For integral budgets a greedy fit can lose to a uniform ceiling.
    for width in WIDTHS:
        if width*len(options) > capacity:
            break
        uniform = [max(c for c in row if len(c[1]) <= width) for row in options]
        if utility(uniform) > utility(assignment):
            assignment = uniform
    return assignment


def rank_allocate(meta, vecs, options, centers, rotated, capacity):
    """Approximate leave-one-document-out ranking loss at each byte width.

    One deterministic sample of at most 64 document vectors supplies
    probes. Thresholds use the nearest distinct documents, excluding all
    sibling vectors. The second pass computes each width's directional
    score error relative to the margin. No query or label data enters fit.
    """
    owner = [i for i, (_, n, _) in enumerate(meta) for _ in range(n)]
    probes = []
    rng = random.Random(731)
    if len(meta) > 2:
        for i in sorted(rng.sample(range(len(vecs)), min(64, len(vecs)))):
            q = vecs[i]
            scores = [-1.] * len(meta)
            for doc, v in zip(owner, vecs):
                scores[doc] = max(scores[doc], inner(v, q))
            scores.pop(owner[i])
            k = min(10, len(scores)-1)
            leaders = heapq.nlargest(k+1, scores)
            cutoff = (leaders[k-1]+leaders[k])/2
            # A local half-gap regularizes ties and near-zero margins.
            gap = max(1e-6, (leaders[k-1]-leaders[k])/2)
            probes.append((owner[i], q, rotate(q), cutoff, gap,
                           [inner(q, c) for c in centers]))
    curves = []
    for doc, v, row in zip(owner, vecs, options):
        margins = []
        for source, q, rq, cutoff, gap, bases in probes:
            if source != doc:
                score = inner(v, q)
                margins.append((q, rq, score, gap+abs(score-cutoff), bases))
        curve = []
        for cosine, code in row:
            j, mode, entries, inv, _ = decode(code, centers, rotated)
            # Own-vector angular distortion is a guard for directions
            # absent from the sample. Cap each probe's penalty at one.
            risk = 1-cosine
            for q, rq, score, margin, bases in margins:
                x = q if mode == 4 else rq
                estimate = (bases[j]+math.fsum(x[a]*r for a,r in entries))*inv
                risk += min(1., abs(score-estimate)/margin)**2
            if not curve or -risk > curve[-1][0]+1e-12:
                curve.append((-risk, code))
        curves.append(curve)
    fitted = allocate(curves, capacity, [1.]*len(curves))
    return [next(item for item in row if item[1] == chosen[1]) for row, chosen in zip(options, fitted)]


def build(rows, k=8, budget=None, fixed_width=None, relative=False, ranking=False):
    meta, vecs = documents(rows)
    dim = len(vecs[0])
    require(1 <= k <= 256, "prototypes must be 1..256")
    f = struct.Struct(f"<{dim}e")
    book = b"".join(f.pack(*v) for v in fit(vecs, k))
    centers = [unit(c) for c in f.iter_unpack(book)]
    rotated = [rotate(c) for c in centers]
    raw = json.dumps(meta, ensure_ascii=False, separators=(",", ":")).encode()
    require(len(raw) <= MAX_METADATA, "metadata exceeds 64 MiB")
    packed = zlib.compress(raw, 6)
    header = HEADER.pack(MAGIC, dim, len(centers), len(meta), len(vecs), len(packed))
    head = header + book + packed
    fixed = len(head)+32
    if budget is None:
        budget = fixed + (fixed_width or 32)*len(vecs)
    require(fixed + WIDTHS[0]*len(vecs) <= budget <= MAX_INDEX,
            f"budget must be at least {fixed+8*len(vecs)} bytes and at most {MAX_INDEX}")
    if fixed_width:
        require(fixed_width in WIDTHS and fixed+fixed_width*len(vecs)<=budget, "bad fixed width or budget")
    require(sum((fixed_width is not None, relative, ranking)) <= 1, "conflicting allocation options")
    options = [encode_options(v, centers, rotated, fixed_width, ranking) for v in vecs]
    # Relative error gives a small deviation in a tight cluster a chance
    # to compete with a large but already distinctive outlier. Bound the
    # weighting for exact or near-duplicate vectors.
    weights = [1/max(1e-6, 1-inner(v, centers[row[0][1][0]])) if relative else 1.0
               for v, row in zip(vecs, options)]
    if ranking:
        assignment = rank_allocate(meta, vecs, options, centers, rotated, budget-fixed)
    else:
        assignment = [row[0] for row in options] if fixed_width else allocate(options, budget-fixed, weights)
    blob = head + b"".join(code for _, code in assignment)
    result = blob + hashlib.sha256(blob).digest()
    require(len(result) <= budget, "allocation overflow")
    report = dict(file_bytes=len(result), budget_bytes=budget, documents=len(meta), vectors=len(vecs),
                  prototype_bytes=len(book), lexical_and_id_bytes=len(packed), fixed_bytes=fixed,
                  code_histogram=dict(sorted(Counter(len(code) for _, code in assignment).items())),
                  mean_cosine=math.fsum(s for s, _ in assignment)/len(vecs))
    return result, report


class Index:
    def __init__(self, blob):
        require(HEADER.size+32 <= len(blob) <= MAX_INDEX and
                hashlib.sha256(blob[:-32]).digest() == blob[-32:], "index checksum mismatch")
        magic, dim, k, docs, count, size = HEADER.unpack_from(blob)
        require(magic == MAGIC and 0 < dim <= MAX_DIM and 1 <= k <= 256 and
                0 < docs <= count <= docs*MAX_VECTORS, "bad semantic header")
        pos = HEADER.size+k*dim*2
        require(pos+size+8*count <= len(blob)-32, "truncated semantic data")
        f = struct.Struct(f"<{dim}e")
        self.centers = [unit(c) for c in f.iter_unpack(blob[HEADER.size:pos])]
        self.rotated = [rotate(c) for c in self.centers]
        self.dim = dim
        decoder = zlib.decompressobj()
        raw = decoder.decompress(blob[pos:pos+size], MAX_METADATA + 1)
        require(len(raw) <= MAX_METADATA and decoder.eof and not decoder.unused_data,
                "invalid metadata frame")
        metadata = json.loads(raw)
        require(isinstance(metadata, list) and len(metadata) == docs, "document count mismatch")
        pos += size
        self.docs, self.df = [], Counter()
        seen = set()
        for row in metadata:
            require(isinstance(row, list) and len(row) == 3, "bad document metadata")
            key, n, terms = row
            validate_id(key)
            require(key not in seen and type(n) is int and 1 <= n <= MAX_VECTORS, "bad document")
            require(isinstance(terms, list) and len(terms) <= 8192 and
                    all(isinstance(s, str) and s for s in terms) and terms == sorted(set(terms)),
                    "bad lexical terms")
            seen.add(key)
            self.df.update(terms)
            codes = []
            for _ in range(n):
                require(pos+CODE.size <= len(blob)-32, "truncated code")
                slot = blob[pos+1] & 7
                require(slot < len(WIDTHS) and pos+WIDTHS[slot] <= len(blob)-32, "bad code size")
                code = blob[pos:pos+WIDTHS[slot]]
                *_, distance = decode(code, self.centers, self.rotated)
                require(distance <= code[4]/127 + 1e-7, "invalid cosine bound")
                codes.append(code)
                pos += len(code)
            self.docs.append((key, set(terms), codes))
        require(pos == len(blob)-32 and sum(len(r[2]) for r in self.docs) == count,
                "unexpected trailing data")

    def search(self, query, limit=10, lexical_weight=0, exhaustive=False):
        vectors, terms = validate(query, self.dim)
        require(limit >= 1 and 0 <= lexical_weight <= 1, "invalid search parameters")
        require(terms or not lexical_weight, "hybrid search needs query terms")
        rotated = [rotate(q) for q in vectors]
        base = [[inner(q, c) for q in vectors] for c in self.centers]
        weights = {s: math.log1p(len(self.docs)/(self.df[s]+1)) for s in terms}
        total = math.fsum(weights.values()) or 1.0
        count = len(vectors)
        candidates = []
        for i, (_, words, codes) in enumerate(self.docs):
            lexical = math.fsum(w for s, w in weights.items() if s in words)/total
            bounds = [max(min(1., base[c[0]][q] + c[4]/127 + 1e-7)
                          for c in codes) for q in range(count)]
            upper = (1-lexical_weight)*(1+math.fsum(bounds)/count)/2 + lexical_weight*lexical
            candidates.append((-upper, i, lexical))
        winners = []
        decoded = 0
        for minus_upper, i, lexical in sorted(candidates):
            if not exhaustive and len(winners) == limit and -minus_upper+1e-12 < winners[0][0]:
                break
            key, _, codes = self.docs[i]
            scores = [-1.]*count
            for code in codes:
                j, mode, entries, inv, _ = decode(code, self.centers, self.rotated)
                decoded += 1
                for q, x in enumerate(vectors if mode == 4 else rotated):
                    score = (base[j][q] + math.fsum(x[a]*r for a, r in entries))*inv
                    scores[q] = max(scores[q], min(1., score))
            cosine = math.fsum(scores)/count
            value = (1-lexical_weight)*(1+cosine)/2 + lexical_weight*lexical
            rank = value, -i, cosine, lexical
            if len(winners) < limit:
                heapq.heappush(winners, rank)
            elif rank > winners[0]:
                heapq.heapreplace(winners, rank)
        return dict(decoded_codes=decoded, results=[
            dict(id=self.docs[-i][0], score=score, cosine=cosine, lexical=lexical)
            for score, i, cosine, lexical in sorted(winners, reverse=True)])


def read_rows(path):
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            if line.strip():
                yield json.loads(line)


def open_index(path):
    require(path.stat().st_size <= MAX_INDEX, "semantic index too large")
    return Index(path.read_bytes())


def evaluate(index, rows, queries, k):
    """Compare pure semantic ranking to an independent exhaustive float baseline."""
    meta, vecs = documents(rows)
    require([(r[0],r[1]) for r in meta] == [(key,len(codes)) for key,_,codes in index.docs]
            and len(vecs[0]) == index.dim, "reference corpus mismatch")
    require(1 <= k <= len(meta), "invalid reference depth")
    parts = []
    pos = 0
    for _, n, _ in meta:
        parts.append(vecs[pos:pos+n])
        pos += n
    n = same = common = decoded = 0
    for query in queries:
        vectors, _ = validate(query, index.dim)
        scores = [math.fsum(max(inner(q, v) for v in vs) for q in vectors) for vs in parts]
        gold = [meta[i][0] for i in sorted(range(len(parts)), key=lambda i: -scores[i])[:k]]
        test = index.search(query, k)
        exhaustive = index.search(query, k, exhaustive=True)
        require(test["results"] == exhaustive["results"], "invalid pruning")
        found = [hit["id"] for hit in test["results"]]
        decoded += test["decoded_codes"]
        common += len(set(gold).intersection(found))
        same += gold[0] == found[0]
        n += 1
    require(n, "empty query set")
    return dict(queries=n, k=k, first_match=same, shared=common, reference_hits=n*k,
                neighbor_recall=common/(n*k), decoded_codes=decoded, exhaustive_codes=n*len(vecs))


def self_test():
    rng = random.Random(15501)

    def noise():
        return unit([rng.uniform(-1, 1) for _ in range(128)])

    def perturb(c, amount):
        return unit([x + amount*y for x,y in zip(c, noise())])

    book = [noise() for _ in range(6)]
    rows = []
    for i in range(180):
        # Variable residual magnitudes and sparsity, plus multi-theme pages.
        magnitude = (0.02, 0.18, 0.4, 1.0, 1.7)[i % 5]
        part = [perturb(book[i % 6], magnitude)]
        if i % 4 == 0:
            part.append(perturb(book[(i+2) % 6], magnitude))
        row = dict(id=i, vectors=part, terms=["water", "energy" if i % 5 else "ماء"])
        rows.append(row)
    queries = [dict(vectors=[perturb(v, 0.2) for v in rows[i]["vectors"]]) for i in range(36)]
    result = {}
    with tempfile.TemporaryDirectory() as root:
        path = Path(root) / "mini.s15"
        for label, width in (("fixed",32), ("adaptive",None), ("relative",None), ("ranking",None)):
            blob, report = build(rows, k=6, fixed_width=width, relative=(label == "relative"),
                                 ranking=(label == "ranking"))
            path.write_bytes(blob)
            index = open_index(path)
            report.update(evaluate(index, rows, queries, 10))
            result[label] = report
            assert report["file_bytes"] == path.stat().st_size <= report["budget_bytes"]
            assert report["decoded_codes"] <= report["exhaustive_codes"]
        assert len({r["budget_bytes"] for r in result.values()}) == 1
        assert result["adaptive"]["mean_cosine"] >= result["fixed"]["mean_cosine"] - 1e-10
        assert len(result["adaptive"]["code_histogram"]) >= 2
        test = dict(vectors=queries[1]["vectors"], terms=["ماء"])
        fast = index.search(test, 12, 0.7)
        assert all(hit["id"] % 5 == 0 for hit in fast["results"])
        assert fast["results"] == index.search(test, 12, 0.7, True)["results"]
        for broken in (blob[:-1], blob[:25]+bytes([blob[25]^1])+blob[26:],
                       blob[:-33]+hashlib.sha256(blob[:-33]).digest()):
            try:
                Index(broken)
            except ValueError:
                continue
            raise AssertionError("corruption accepted")
    points = [dict(id=i, vectors=[v]) for i,v in enumerate(([1,0],[0,1],[-1,0]))]
    for width in WIDTHS:
        blob, report = build(points, k=1, fixed_width=width)
        tested = Index(blob)
        assert report["code_histogram"] == {width:3}
        for row in points:
            assert tested.search(row, 2)["results"] == tested.search(row, 2, exhaustive=True)["results"]
    odd = [dict(id=i, vectors=[[math.sin(i+3*j) for j in range(77)]]) for i in range(7)]
    sample, _ = build(odd, k=2, relative=True)
    tested = Index(sample)
    for row in odd:
        assert tested.search(row, 3)["results"] == tested.search(row, 3, exhaustive=True)["results"]
    for bad in ([points[0]]*2, [dict(id=1, vectors=[[0,0]])],
                [dict(id=1, vectors=[[math.nan]])], [*points,dict(id=3,vectors=[[1]])]):
        try:
            build(bad)
        except ValueError:
            continue
        raise AssertionError("invalid input accepted")
    try:
        build(points, k=1, budget=report["fixed_bytes"]+23)
    except ValueError:
        pass
    else:
        raise AssertionError("impossible budget accepted")
    return result


def holdout_test():
    """A second synthetic corpus. Query vectors never come from stored rows."""
    seed = 912705
    rng = random.Random(seed)

    def noise():
        return unit([rng.uniform(-1, 1) for _ in range(96)])

    topics = [noise() for _ in range(8)]

    def sample():
        a, b = rng.sample(topics, 2)
        mixing = rng.uniform(0., 0.5)
        strength = rng.uniform(0.1, 0.8)
        return unit([(1-mixing)*x + mixing*y + strength*z
                     for x,y,z in zip(a, b, noise())])

    rows = [dict(id=i, vectors=[sample() for _ in range(1+(i%4 == 0))]) for i in range(144)]
    experiments = {}
    for name in ("fixed", "adaptive", "relative", "ranking"):
        blob, report = build(rows, k=8, fixed_width=32 if name == "fixed" else None,
                             relative=name == "relative", ranking=name == "ranking")
        experiments[name] = Index(blob), report
    # Draw once, only after every allocation has been serialized and reloaded.
    queries = [dict(vectors=[sample() for _ in range(1+(i%4 == 0))]) for i in range(40)]
    output = {"seed": seed}
    for name, (index, report) in experiments.items():
        report.update(evaluate(index, rows, queries, 10))
        output[name] = report
        require(report["budget_bytes"] == output["fixed"]["budget_bytes"], "unequal budgets")
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    tests = parser.add_mutually_exclusive_group()
    tests.add_argument("--self-test", action="store_true")
    tests.add_argument("--holdout-test", action="store_true", help="independent synthetic mixture benchmark")
    sub = parser.add_subparsers(dest="action")
    create = sub.add_parser("build")
    create.add_argument("documents", type=Path)
    create.add_argument("index", type=Path)
    create.add_argument("--budget-bytes", type=int)
    create.add_argument("--prototypes", type=int, default=8)
    policy = create.add_mutually_exclusive_group()
    policy.add_argument("--fixed-width", type=int, choices=WIDTHS)
    policy.add_argument("--relative", action="store_true", help="weight by inverse prototype distortion")
    policy.add_argument("--ranking", action="store_true", help="preserve angular and local ranking margins")
    query = sub.add_parser("search")
    query.add_argument("index", type=Path)
    query.add_argument("query", help="one JSON object")
    query.add_argument("--limit", type=int, default=10)
    query.add_argument("--lexical-weight", type=float, default=0.0)
    query.add_argument("--exhaustive", action="store_true")
    audit = sub.add_parser("evaluate")
    audit.add_argument("index", type=Path)
    audit.add_argument("documents", type=Path)
    audit.add_argument("queries", type=Path)
    audit.add_argument("--limit", type=int, default=10)
    check = sub.add_parser("check")
    check.add_argument("index", type=Path)
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if args.holdout_test:
        return holdout_test()
    if args.action == "build":
        blob, report = build(read_rows(args.documents), args.prototypes,
                             args.budget_bytes, args.fixed_width, args.relative, args.ranking)
        Index(blob)
        with args.index.open("xb") as file:
            file.write(blob)
        return report
    if not args.action:
        parser.error("choose build, check, search, evaluate or --self-test")
    index = open_index(args.index)
    if args.action == "search":
        return index.search(json.loads(args.query), args.limit, args.lexical_weight, args.exhaustive)
    if args.action == "evaluate":
        return evaluate(index, read_rows(args.documents), read_rows(args.queries), args.limit)
    return dict(integrity="ok", dimensions=index.dim, documents=len(index.docs),
                prototypes=len(index.centers), file_bytes=args.index.stat().st_size)


if __name__ == "__main__":
    try:
        print(json.dumps(main(), ensure_ascii=True, allow_nan=False, separators=(",", ":")))
    except (OSError, ValueError, OverflowError, zlib.error, struct.error) as error:
        raise SystemExit(str(error))
