"""Compare ordered BM25 IDs from 0.11, current full, exact and token readers.

Run python3 -I benchmarks/suite/parity12.py with both native readers built.
The generator deliberately matches parity11.py, including its seed and order.
"""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import random
import sys
from tempfile import TemporaryDirectory
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))
from sift import Engine, ROOT


N = 20480


def fixture(source):
    rng = random.Random(1107)
    words = [f"alpha{i}" for i in range(2048)]
    terms = [*words, "الطاقة", "بحث", "طاقة", "café", "angstrom"]
    samples = {}
    with source.open("w", encoding="utf8", newline="\n") as stream:
        for i in range(1, N+1):
            tokens = [f"only{i}", *[words[int(rng.random()**3*len(words))]
                                    for _ in range(rng.randint(12, 110))]]
            tokens += [rng.choice(terms[-5:])] * (1+i%7)
            fields = (f"https://bench.example/{i}", "record", " ".join(tokens))
            print(i, *fields, sep="\t", file=stream)
            if i % 128 == 0:
                samples[i] = fields
    queries = []
    for i in range(2048):
        query = [rng.choice(terms[:16] if i%3 == 0 else terms)]
        query += [rng.choice(terms) for _ in range(i%6)]
        if i%5 == 0:
            query.append(rng.choice(terms[-5:]))
        if i%7 == 0:
            query.append(f"only{rng.randint(1, N)}")
        queries.append((list(dict.fromkeys(query)), 100 if i%8 == 0 else 10))
    return queries, samples


def check_display(engine, samples, policy):
    shortened = 0
    for i, (url, title, body) in samples.items():
        actual_url, actual_title, retained = engine.get(i)
        if (actual_url, actual_title) != (url, title) or not retained:
            raise ValueError(f"{policy} missing display fields for {i}")
        if retained != body:
            if policy != "exact" or retained not in body:
                raise ValueError(f"{policy} changed display text for {i}")
            shortened += 1
    if policy == "exact" and (not shortened or engine.storage()["sparse_documents"]):
        raise ValueError("expected shortened displays with complete lexical postings")
    return shortened


def replay(tmp):
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    version = tomllib.loads((ROOT/"Cargo.toml").read_text(encoding="utf8"))["package"]["version"]
    source = tmp/"skew.tsv"
    queries, samples = fixture(source)
    outputs, report = {}, {}
    for policy in ("sift11", "sift", "exact", "tokens"):
        home = tmp/policy
        home.mkdir()
        with closing(Engine(home, cpu, policy)) as engine:
            engine.build(source)
            if engine.version != ("0.11.0" if policy == "sift11" else version) or engine.count() != N:
                raise ValueError(f"unexpected {policy} version or document count")
            hits = []
            for words, k in queries:
                ids = engine.query(words, k)
                if not ids or len(ids) > k or len(set(ids)) != len(ids) or not all(1 <= i <= N for i in ids):
                    raise ValueError(f"invalid {policy} IDs for {words}")
                hits.append(ids)
            shortened = check_display(engine, samples, policy)
        outputs[policy] = hits
        reference = "sift11" if policy in ("sift11", "sift") else "sift"
        baseline = outputs[reference]
        differences = [i for i, ids in enumerate(hits) if ids != baseline[i]]
        report[policy] = dict(sha256=hashlib.sha256(json.dumps(hits).encode()).hexdigest(),
                              reference=reference, differences=len(differences),
                              returned=sum(map(len, hits)), shortened=shortened)
        if differences:
            i = differences[0]
            print("FIRST DIFF", policy, queries[i], hits[i], baseline[i])
        print("PARITY12", policy, json.dumps(report[policy]), flush=True)
    print("DIFFERENTIAL12", json.dumps(dict(documents=N, queries=len(queries),
                                         displays=len(samples), readers=report)), flush=True)
    if any(row["differences"] for row in report.values()):
        raise ValueError("ordered top-k parity failed")


if __name__ == "__main__":
    with TemporaryDirectory() as root:
        replay(Path(root))
