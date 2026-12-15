"""Differential search on skewed terms. Requires suite SIFT and SIFT 0.10 binaries."""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import random
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parent))
from sift import Engine, ENV, ROOT


def replay(tmp):
    rng = random.Random(1107)
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    n = 20480
    words = [f"alpha{i}" for i in range(2048)]
    terms = [*words, "الطاقة", "بحث", "طاقة", "café", "angstrom"]
    source = tmp/"skew.tsv"
    with source.open("w", encoding="utf8") as stream:
        for i in range(1,n+1):
            tokens = [f"only{i}", *[words[int(rng.random()**3*len(words))]
                                    for _ in range(rng.randint(12,110))]]
            tokens += [rng.choice(terms[-5:])]*(1+i%7)
            print(i, f"https://bench.example/{i}", "record", " ".join(tokens), sep="\t", file=stream)
    queries = []
    for i in range(2048):
        query = [rng.choice(terms[:16] if i%3==0 else terms)]
        query += [rng.choice(terms) for _ in range(i%6)]
        if i%5==0:
            query.append(rng.choice(terms[-5:]))
        if i%7==0:
            query.append(f"only{rng.randint(1,n)}")
        queries.append((list(dict.fromkeys(query)), 100 if i%8==0 else 10))
    reference = None
    report = {}
    for policy in ["sift10", "sift", "direct", "uncached", "mapped"]:
        home = tmp/policy
        home.mkdir()
        with closing(Engine(home, cpu, policy)) as engine:
            engine.build(source)
            if engine.count()!=n:
                raise ValueError("invalid fixture count")
            hits = [engine.query(*q) for q in queries]
            if reference is None:
                reference = hits
            differences = [i for i,(a,b) in enumerate(zip(hits,reference)) if a!=b]
            report[policy] = dict(sha256=hashlib.sha256(json.dumps(hits).encode()).hexdigest(),
                                  differences=len(differences), returned=sum(map(len,hits)))
            if differences:
                print("FIRST DIFF",policy, queries[differences[0]], hits[differences[0]],reference[differences[0]])
            if policy=="mapped":
                cli = ROOT/"target/release/sift"
                info = json.loads(subprocess.check_output(
                    [cli,"--dir",home,"--mmap-segments","bench","--retrieval-only",
                     "--iterations","1000","--query","alpha0","--query","alpha2 OR alpha8"], env=ENV))
                cache = info["store"]["index"]["segment_cache"]
                print("CACHE",json.dumps(cache))
                if not (cache["file_hits"] and cache["impact_hits"]):
                    raise ValueError("mapped or cached path not exercised")
        print("PARITY", policy, report[policy], flush=True)
    print("DIFFERENTIAL",json.dumps(dict(documents=n, queries=len(queries), readers=report)))
    if any(r["differences"] for r in report.values()):
        raise ValueError("top-k parity failed")


if __name__ == "__main__":
    with TemporaryDirectory() as root:
        replay(Path(root))
