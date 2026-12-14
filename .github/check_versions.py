"""Compare two trusted Linux release binaries on the same CPU and input."""
import json
import os
from pathlib import Path
import runpy
import statistics
import subprocess
import sys
import tempfile
import time


QUERIES = ("solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107",
           "observation 42", "w25 site:journal5.example", "intitle:robotics")
COUNT = 10_000
ROUNDS = 4
ITERATIONS = 1000


def main(root, binaries):
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    path = Path(__file__).resolve().parents[1] / "tools" / "benchmark.py"
    fixture = root / "input.jsonl"
    with fixture.open("w", encoding="utf-8") as fp:
        for doc in runpy.run_path(str(path))["documents"](COUNT):
            print(json.dumps(doc, separators=(",", ":")), file=fp)
    args = ["bench", "--iterations", str(ITERATIONS)]
    for q in QUERIES:
        args.extend(["--query", q])

    measurements = [[], []]
    rankings = [[], []]
    for n in range(ROUNDS):
        for i in (range(2) if n % 2 == 0 else (1, 0)):
            directory = root / f"store-{n}-{i}"

            def call(*cmd):
                return json.loads(subprocess.check_output(
                    [binaries[i], "--dir", directory, *cmd], env=env))

            start = time.perf_counter()
            imported = call("import", fixture)
            seconds = time.perf_counter() - start
            assert imported["indexed"] == COUNT, imported
            assert call("check")["integrity"] == "ok"
            result = call(*args)
            store = result["store"]
            row = dict(docs_s=COUNT / seconds, qps=result["queries_per_second"],
                       p95_us=result["p95_us"], bytes=store["bytes"],
                       used=store["database_used_bytes"])
            print("SAMPLE", n, i, json.dumps(row), flush=True)
            measurements[i].append(row)
            if n == 0:
                for q in QUERIES:
                    hits = call("search", q, "--lexical")["results"]
                    rankings[i].append([h["url"] for h in hits])

    for i, binary in enumerate(binaries):
        version = subprocess.check_output([binary, "--version"], text=True, env=env).strip()
        medians = {k: statistics.median(r[k] for r in measurements[i])
                   for k in measurements[i][0]}
        print("COMPARE", json.dumps(dict(version=version, cpu=cpu, rounds=ROUNDS,
                                          iterations=ITERATIONS, **medians)))
    diff = [q for q, a, b in zip(QUERIES, *rankings) if a != b]
    print("RANKINGS", json.dumps(dict(queries=len(QUERIES), changed=diff,
                                      returned=[len(r) for r in rankings[0]])))


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: check_versions.py BASELINE CANDIDATE")
    with tempfile.TemporaryDirectory(prefix="sift-compare-") as temp:
        main(Path(temp), [Path(p).resolve(strict=True) for p in sys.argv[1:]])
