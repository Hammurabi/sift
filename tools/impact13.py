#!/usr/bin/env python3
"""Train SIFT_IMPACT_UTILITY from a local JSONL corpus and plain query lines.

python3 -I tools/impact13.py --documents train.jsonl --train-queries train.txt \
    --holdout test.txt --mean-bytes 300 --out utility.json

Use disjoint documents, query families and sites for evaluation. The holdout
argument guards against overlapping normalized queries only. Use mean_bytes
= clamp(target_page_bytes * 3 // 8, 48, 4096) for the initial automatic writer
budget. The estimated byte calibration assumes no separate term prior. The
teacher is a local flat OR body BM25 scorer, with one candidate per normalized
Impact spelling. No phrases, field boosts, recency or dense scoring enter it.
"""
import argparse
import heapq
import json
import math
import re
from collections import Counter, defaultdict
from dataclasses import dataclass
from pathlib import Path


WORDS = re.compile(r"[^\s。？！、，]+")


def terms(text):
    end = offset = 0
    for hit in WORDS.finditer(text):
        offset += len(text[end:hit.start()].encode())
        raw = hit.group()
        start, stop = 0, len(raw)
        while start < stop and not raw[start].isalnum():
            start += 1
        while stop > start and not raw[stop-1].isalnum():
            stop -= 1
        size = len(raw.encode())
        if start < stop:
            yield offset, raw[start:stop], size
        offset += size
        end = hit.end()


def queries(path):
    with path.open(encoding="utf-8-sig") as file:
        for i, line in enumerate(file, 1):
            if not line.strip():
                continue
            row = tuple(sorted({t.lower() for _, t, size in terms(line)
                                if size <= 128 and t not in ("AND", "OR", "NOT")}))
            if not 1 <= len(row) <= 16:
                raise ValueError(f"{path}:{i}: expected 1 to 16 plain query terms")
            yield row


@dataclass
class Entry:
    at: int
    gain: int
    cost: int
    shape: int
    count: int = 0
    lead: int = 0
    bucket: int = 0


def document(row, base):
    text = row.get("text", row.get("body", ""))
    title = {t.lower() for _, t, _ in terms(row.get("title", ""))}
    length = len(text.encode())
    if length > 2 * 1024 * 1024:
        raise ValueError("use normalized training pages up to 2 MiB")
    entries = {}
    estimated = lead = tokens = 0
    for at, term, size in terms(text):
        tokens += 1
        if size > 128:
            estimated += size
            continue
        key = term.lower()
        if key not in entries:
            number = any(c.isnumeric() for c in term)
            mixed = number and any(c.isalpha() for c in term)
            shape = (3 if mixed else 2) if number else int(len(term) >= 7)
            gain = min(len(term), 10)+1
            if len(term) <= 32 and number:
                gain += 54 if mixed else 12
            charge = 3 + 2*sum(not c.isalnum() for c in term) + len(term.encode())//16
            entries[key] = Entry(at, gain, charge, shape)
        item = entries[key]
        estimated += item.cost - int(item.count > 0)
        item.count += 1
        if estimated <= base//3:
            item.lead += 1
            lead = estimated
    for key, item in entries.items():
        loc = 0 if item.at < 128 else (1 if item.at < length//2 else 2)
        freq = min(3, item.count.bit_length()-1)
        item.bucket = item.shape + 4*(freq + 4*(loc + 3*int(key in title)))
    return entries, estimated, lead, tokens


def learn(docs, train):
    """Measure top-ten discount lost by removing one posting at fixed IDF."""
    index = defaultdict(list)
    counts, loss = [0]*96, [0.0]*96
    mean = sum(row[3] for row in docs)/len(docs)
    if not mean:
        raise ValueError("training corpus has no terms")
    for d, (entries, _, _, length) in enumerate(docs):
        penalty = 1.2*(0.25 + 0.75*length/mean)
        for t, item in entries.items():
            counts[item.bucket] += 1
            index[t].append((d, 2.2*item.count/(item.count+penalty)))

    def discount(i):
        return 1/math.log2(i+2) if i < 10 else 0.0

    for query in train:
        parts = defaultdict(dict)
        for t in query:
            df = len(index.get(t, ()))
            idf = math.log((len(docs)-df+0.5)/(df+0.5))
            for d, value in index.get(t, ()):
                parts[d][t] = value*(idf if idf > 0 else 1e-6)
        order = heapq.nsmallest(11, ((-math.fsum(v.values()), d) for d, v in parts.items()))
        for rank, (_, d) in enumerate(order[:10]):
            for term in parts[d]:
                left = [v for t, v in parts[d].items() if t != term]
                after = (-math.fsum(left), d)
                new = sum(item < after for item in order if item[1] != d) if left else 10
                loss[docs[d][0][term].bucket] += discount(rank) - discount(new)
    if not sum(loss):
        raise ValueError("queries produced no measurable rank changes")
    prior = sum(loss)/sum(counts)
    # Shrink sparse buckets toward the global rate, then damp extreme ratios.
    return [min(256, max(16, round(64*math.sqrt((value/prior+64)/(n+64)))))
            for value, n in zip(loss, counts)]


def curve(doc, base, gains, extras):
    """Mirror the automatic selector's offer heap and accumulate flexible bytes."""
    words, estimated, spent, tokens = doc
    if estimated <= base:
        return estimated
    entries = list(words.values())
    heap = []

    def push(i, take):
        item = entries[i]
        j = min(take, 16)+1
        charge = item.cost - int(take > 0)
        gain = item.gain * (tokens//item.count).bit_length()
        gain = max(1, (gain*gains[item.bucket]+32)//64)
        value = gain * min(item.count, 32).bit_length() * 65536
        score = value // ((5*j+6)*(5*j+1)*charge)
        heapq.heappush(heap, (-score, i, charge, take))

    for i, item in enumerate(entries):
        if item.lead < item.count:
            push(i, item.lead)
    fixed = spent
    while heap and 2*base-spent >= 2:
        score, i, charge, take = heapq.heappop(heap)
        if charge > 2*base-spent:
            continue
        if spent < base//2:
            fixed += charge
        else:
            extras[-score] += charge
        spent += charge
        if take+1 < min(entries[i].count, entries[i].lead+16):
            push(i, take+1)
    return fixed


def calibrate(docs, base, gains):
    extras = Counter()
    budget = len(docs)*base
    spent = sum(curve(doc, base, gains, extras) for doc in docs)
    for score, cost in sorted(extras.items(), reverse=True):
        if spent+cost > budget:
            return score+1, spent
        spent += cost
    return 0, spent


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("documents", "train-queries", "holdout", "out"):
        parser.add_argument("--"+name, type=Path, required=True)
    parser.add_argument("--mean-bytes", type=int, default=300)
    args = parser.parse_args()
    base = args.mean_bytes
    if not 48 <= base <= 4096:
        parser.error("--mean-bytes must be in [48,4096]")
    train, check = list(queries(args.train_queries)), set(queries(args.holdout))
    if not train or not check or check.intersection(train):
        parser.error("provide nonempty disjoint train and holdout query sets")
    with args.documents.open(encoding="utf-8-sig") as rows:
        docs = [document(json.loads(row), base) for row in rows if row.strip()]
    if not docs:
        parser.error("empty training corpus")
    gains = learn(docs, train)
    price, spent = calibrate(docs, base, gains)
    data = dict(version=1, gains=gains, mean_bytes=base, price=price)
    with args.out.open("x", encoding="utf-8") as file:
        print(json.dumps(data, separators=(",", ":")), file=file)
    print(json.dumps(dict(documents=len(docs), queries=len(train), price=price,
                          estimated_mean=spent/len(docs), model_bytes=args.out.stat().st_size)))


if __name__ == "__main__":
    main()
