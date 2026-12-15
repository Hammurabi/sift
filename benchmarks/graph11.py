"""Repeated navigation fixture. Linux, one CPU, two versions, no network."""
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import random
import resource
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic


def fixture(path, n):
    rng = random.Random(112)
    with path.open("w", encoding="utf8") as output:
        for i in range(n):
            doc = dict(url=f"https://bench.example/{i}", title=f"Model {i}",
                       text=f"record {i} " + " ".join(f"feature{rng.randrange(2048)}" for _ in range(160)),
                       timestamp=1790000000, tier="full",
                       links=[f"https://bench.example/{j}" for j in range(12)])
            print(json.dumps(doc, separators=(",", ":")), file=output)


def run(binary, root, path, flags):
    env = {k:v for k,v in os.environ.items() if not k.startswith("SIFT_")}

    def call(*args):
        return json.loads(subprocess.check_output([binary, "--dir", root, *flags, *args], env=env))

    def writes():
        return resource.getrusage(resource.RUSAGE_CHILDREN).ru_oublock*512

    before = writes()
    start = monotonic()
    report = call("import", path)
    call("pack")
    elapsed = monotonic() - start
    written = writes() - before
    graph = call("rank", "--iterations", "12")
    assert call("check")["integrity"] == "ok"
    stat = call("stats")
    with closing(sqlite3.connect((root/"sift.sqlite3").as_uri()+"?mode=ro", uri=True)) as db:
        raw = db.execute("SELECT sum(length(links)) FROM ranks").fetchone()[0]
        if db.execute("SELECT 1 FROM sqlite_master WHERE name='link_sets'").fetchone():
            raw += db.execute("SELECT coalesce(sum(length(edges)+length(tag)),0) FROM link_sets").fetchone()[0]
        scores = hashlib.sha256()
        for row in db.execute("SELECT id,pagerank FROM ranks ORDER BY id"):
            scores.update(str(row).encode())
    return dict(direct=report["direct_pack"], docs=stat["documents"], edges=graph["edges"],
                live=stat["database_used_bytes"], directory=stat["bytes"], link_payload=raw,
                score_sha256=scores.hexdigest(), import_and_pack_s=elapsed, host_writes=written)


def compare(root, old, new):
    os.sched_setaffinity(0, {min(os.sched_getaffinity(0))})
    n = 10000
    path = root/"graph.jsonl"
    fixture(path, n)
    assert path.stat().st_size >= 16*1024**2
    runs = {key:run(binary, root/key, path, flags) for key, binary, flags in
            [("old", old, []), ("staged", new, ["--staged"]), ("auto", new, [])]}
    assert all(row["docs"] == n and row["edges"] == 12*(n-1) for row in runs.values())
    assert len({r["score_sha256"] for r in runs.values()}) == 1
    assert runs["auto"]["direct"] and not runs["staged"]["direct"]
    assert runs["auto"]["link_payload"] < runs["old"]["link_payload"]/5
    return dict(fixture_sha256=hashlib.sha256(path.read_bytes()).hexdigest(), runs=runs)


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        print("GRAPH11", json.dumps(compare(Path(tmp), *sys.argv[1:]), sort_keys=True))
