"""Same-runner comparison of SIFT, Lucene Core and SQLite FTS5.

python -I benchmarks/engines.py target/release/sift lucene-core-9.12.3.jar

Synthetic ASCII bodies, no network or private input. Each implementation
parses the same text and returns ten ranked internal IDs per search. SIFT
runs its query parser. Lucene constructs native term/Boolean queries from
the small grammar here. SQLite executes MATCH via Python's sqlite3 driver.
These are different APIs and BM25 implementations. Results describe this
fixture only, with no claims about relevance or other engine benchmarks.
"""
import argparse
from contextlib import closing
import hashlib
import itertools
import json
import math
import os
from pathlib import Path
import random
import sqlite3
from statistics import median
import subprocess
import tempfile
import time

DOCUMENTS = 50_000
WARM = 10_000
TIMED = 5_000
VERSION = "9.12.3"
METRICS = ("queries_per_second", "p50_us", "p95_us", "p99_us")
QUERIES = (
    "sentinel", "w199", "w18", "w77", "w3999", "w2281",
    "topic0", "topic3", "topic11", "featured",
    "topic0 AND w333", "topic3 AND w404", "topic9 AND w1",
    "featured AND w48", "featured AND topic7",
    "w999 OR w177", "w771 OR w6", "w82 OR topic2",
    "w3890 OR w70", "topic6 OR topic12",
)


def emit(label, **record):
    print(label, json.dumps(record, sort_keys=True), flush=True)


def corpus(lines, records):
    """IDs 1, 5001, ... are the exact answer set to the first query."""
    rng = random.Random(45383)
    digest = hashlib.sha256()
    with lines.open("wb") as text, records.open("wb") as jsonl:
        for i in range(DOCUMENTS):
            flag = "featured" if (i // 16) % 4 == 0 else "ordinary"
            tokens = [f"topic{i % 16}", flag] + [f"w{rng.randrange(4096)}" for _ in range(96)]
            if i % 5000 == 0:
                tokens[-1] = "sentinel"
            body = " ".join(tokens)
            raw = (body + "\n").encode("ascii")
            text.write(raw)
            digest.update(raw)
            # SIFT requires URL and title fields. Their token counts are fixed.
            # None of their terms occur in any query.
            doc = dict(url=f"https://search.example/doc/{i}", title="Entry", text=body,
                       tier="compact", timestamp=1794240000, lang="en")
            jsonl.write((json.dumps(doc, separators=(",", ":")) + "\n").encode("ascii"))
    return digest.hexdigest()


def sqlite_build(path, lines):
    with closing(sqlite3.connect(path)) as db, lines.open(encoding="ascii") as source:
        db.execute("CREATE VIRTUAL TABLE pages USING fts5(body,content='',tokenize='unicode61')")
        db.executemany("INSERT INTO pages(rowid,body) VALUES(?,?)",
                       ((i, line.rstrip("\n")) for i, line in enumerate(source, 1)))
        db.execute("INSERT INTO pages(pages) VALUES('optimize')")
        db.commit()
        return db.execute("SELECT count(*) FROM pages").fetchone()[0]


def sqlite_run(path):
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        # ORDER BY rank is FTS5's native BM25 fast path.
        def top(query):
            return db.execute("SELECT rowid FROM pages WHERE pages MATCH ? "
                              "ORDER BY rank LIMIT 10", (query,)).fetchall()

        for i in range(WARM):
            if len(top(QUERIES[i % len(QUERIES)])) != 10:
                raise RuntimeError("FTS5 returned fewer than ten matches")
        samples = []
        hits = 0
        start = time.perf_counter_ns()
        for i in range(TIMED):
            t = time.perf_counter_ns()
            rows = top(QUERIES[i % len(QUERIES)])
            samples.append(time.perf_counter_ns() - t)
            hits += len(rows)
        elapsed = time.perf_counter_ns() - start
        samples.sort()
        result = {f"p{p}_us": samples[math.ceil(p * TIMED / 100) - 1] / 1000 for p in (50, 95, 99)}
        result.update(queries_per_second=TIMED * 1e9 / elapsed, results_returned=hits,
                      first_ids=[doc for doc, in top(QUERIES[0])])
        return result


def compare(sift, jar, root):
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    script = Path(__file__).resolve().with_name("LuceneBench.java")
    subprocess.run(["javac", "-cp", jar, "-d", root, script], cwd=root, env=env, check=True)
    java = ["java", "-XX:ActiveProcessorCount=1", "-Xmx1g", "--add-modules=jdk.incubator.vector",
            "-cp", str(root) + os.pathsep + str(jar), "LuceneBench"]
    lines = root / "bodies.txt"
    jsonl = root / "input.jsonl"
    sqlite = root / "sqlite.db"
    lucene = root / "lucene"
    store = root / "sift"
    cli = [sift, "--dir", store]

    def call(*args):
        return json.loads(subprocess.check_output(args, cwd=root, env=env))

    emit("CORPUS", documents=DOCUMENTS, tokens_per_body=98, sha256=corpus(lines, jsonl),
         cpu=cpu, queries=QUERIES, warmup=WARM, timed=TIMED, sqlite=sqlite3.sqlite_version,
         sift=subprocess.check_output([sift, "--version"], env=env, text=True).strip(),
         lucene=VERSION, lucene_jar_sha256=hashlib.sha256(jar.read_bytes()).hexdigest())

    imported = call(*cli, "import", jsonl)
    if imported["indexed"] != DOCUMENTS:
        raise RuntimeError(f"SIFT count mismatch {imported}")
    call(*cli, "pack")
    stats = call(*cli, "stats")
    if (stats["documents"] != DOCUMENTS or stats["index"]["pending_documents"] != 0
            or call(*cli, "check")["integrity"] != "ok"):
        raise RuntimeError("SIFT integrity, consolidation or document count mismatch")
    built = call(*java, "build", lucene, lines)
    if built["documents"] != DOCUMENTS or built["lucene"] != VERSION:
        raise RuntimeError(f"unexpected Lucene build {built}")
    if sqlite_build(sqlite, lines) != DOCUMENTS:
        raise RuntimeError("FTS5 count mismatch")
    # These are intentionally NOT equivalent footprints. The SIFT store
    # includes display copies and URL, rank, digest and other structures.
    emit("FILES", sift_whole_store_bytes=sum(p.stat().st_size for p in store.rglob("*") if p.is_file()),
         sift_segments=stats["index"]["segments"], sqlite_contentless_bytes=sqlite.stat().st_size,
         lucene_index_with_source_ids_bytes=sum(p.stat().st_size for p in lucene.rglob("*") if p.is_file()))

    engines = {
        "sift": lambda: call(*cli, "bench", "--retrieval-only", "--iterations", str(TIMED),
                             *(v for q in QUERIES for v in ("--query", q))),
        "lucene": lambda: call(*java, "run", lucene, str(WARM), str(TIMED), *QUERIES),
        "sqlite_fts5": lambda: sqlite_run(sqlite),
    }
    runs = {engine: [] for engine in engines}
    expected = list(range(1, DOCUMENTS + 1, 5000))
    for trial, order in enumerate(itertools.permutations(engines), 1):
        for slot, engine in enumerate(order, 1):
            result = engines[engine]()
            if (result.get("warmup", WARM) != WARM
                    or result["results_returned"] != TIMED * 10 or sorted(result["first_ids"]) != expected
                    or result.get("documents", DOCUMENTS) != DOCUMENTS):
                raise RuntimeError(f"{engine} hit count or ID mismatch {result}")
            measured = {key: result[key] for key in METRICS}
            if not all(math.isfinite(x) and x > 0 for x in measured.values()):
                raise RuntimeError("invalid measurement")
            runs[engine].append(measured)
            emit("ENGINE_RUN", trial=trial, slot=slot, engine=engine, **measured)

    for engine, samples in runs.items():
        rates = [row["queries_per_second"] for row in samples]
        emit("ENGINE_MEDIAN", engine=engine, rounds=len(samples), qps_min=min(rates),
             qps_max=max(rates), **{key: median(s[key] for s in samples) for key in METRICS})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sift", type=Path)
    parser.add_argument("lucene_core_jar", type=Path)
    args = parser.parse_args()
    if not hasattr(os, "sched_setaffinity"):
        parser.error("Linux CPU affinity support required")
    with tempfile.TemporaryDirectory(prefix="sift-engines-") as temp:
        compare(args.sift.resolve(strict=True), args.lucene_core_jar.resolve(strict=True),
                Path(temp).resolve())
