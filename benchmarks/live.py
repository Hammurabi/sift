"""Reproducible mixed-tail and update diagnostics on one Linux logical CPU.

python3 -I benchmarks/live.py path/to/sift-0.8 path/to/sift-candidate
Each timing state has the same 20k logical pages except for an explicit
withdrawal. Wall times exclude fixture preparation, validation and startup.
Host accounting covers the measured CLI commands, never SSD-internal writes.
"""
import argparse
from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import runpy
import shutil
import sqlite3
from statistics import median
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
documents = runpy.run_path(str(HERE.parent / "tools" / "benchmark.py"))["documents"]
io_run = runpy.run_path(str(HERE / "wear.py"))["io_run"]
LABELS = ("baseline", "candidate")
N = 20_000
TAILS = (0, 1, 128, 4096)
LINKS = 500
ROUNDS = 4
ITERATIONS = 80
QUERIES = ("solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107",
           "observation 42", "w25 site:journal5.example", "intitle:robotics",
           "field", "field OR radio")
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}


def emit(tag, **values):
    print(tag, json.dumps(values, sort_keys=True), flush=True)


def call(base, *args):
    return json.loads(subprocess.check_output([*base, *args], env=ENV, timeout=60))


def fixture(root):
    docs = list(documents(N))
    for doc in docs:
        doc["timestamp"] = 4_000_000_000  # Constant freshness for all comparisons.

    def write(name, items):
        path = root / (name + ".jsonl")
        with path.open("w", encoding="utf-8", newline="\n") as out:
            for item in items:
                print(json.dumps(item, separators=(",", ":")), file=out)
        return path

    common = N - max(TAILS)
    cuts = {n: (write(f"before{n}", docs[common:N-n]), write(f"after{n}", docs[N-n:]))
            for n in TAILS if n}
    changed = [dict(docs[i], links=[docs[i + 1]["url"]]) for i in range(0, N, N // LINKS)]
    return (write("all", docs), write("common", docs[:common]), cuts,
            write("links", changed), docs[0]["url"])


def signature(base):
    path = (base[2] / "sift.sqlite3").as_uri() + "?mode=ro"
    identity = sha256()
    with closing(sqlite3.connect(path, uri=True)) as db:
        for docid, url, digest in db.execute("SELECT id,url,digest FROM docs ORDER BY id"):
            identity.update(docid.to_bytes(8, "little") + url.encode("utf-8") + b"\0" + digest)
        edges = db.execute("SELECT count(*) FROM ranks WHERE links IS NOT NULL").fetchone()[0]
    return identity.hexdigest(), edges


def replies(base):
    rows = []
    for q in QUERIES:
        page = call(base, "search", q, "--lexical", "--limit", "10")
        rows.append((page["candidates"], page["has_more"],
                     [(d["id"], d["url"], d["title"], d["snippet"]) for d in page["results"]]))
    return rows


def parity(a, b, trial):
    bad = [q for q, x, y in zip(QUERIES, a, b, strict=True) if x != y]
    if bad:
        raise AssertionError(f"ordered top ten, candidates or pagination changed on {trial}: {bad}")


def packed_build(base, source, label, direct=False):
    stages = {}
    for name, args in (("import", ["import", source] + (["--direct-pack"] if direct else [])),
                       ("pack", ["pack"])):
        result, io = io_run([*base, *args], ENV)
        if name == "import":
            assert result["indexed"] == N and result["submitted"] == N
            if direct:
                assert result["direct_pack"] and call(base, "stats")["index"]["pending_documents"] == 0
        stages[name] = io["write_bytes"]
    stats = call(base, "stats")
    assert stats["documents"] == N and stats["index"]["packed_documents"] == N
    assert call(base, "check")["integrity"] == "ok"
    emit("BULK", build=label, direct=direct, documents=N, accounting=io["accounting"],
         bytes_by_phase=stages, total_bytes=sum(stages.values()),
         live_bytes=stats["database_used_bytes"], segments=stats["index"]["segments"])
    return sum(stages.values())


def link_refresh(base, changes, label, expected):
    before = signature(base)
    segments = call(base, "stats")["index"]
    report, io = io_run([*base, "import", changes], ENV)
    assert report["updated"] == LINKS and report["indexed"] == 0
    after = signature(base)
    assert before[1] == 0 and after[1] == LINKS
    counts = call(base, "stats")["index"]
    assert call(base, "check")["integrity"] == "ok"
    if label == "candidate":
        assert before[0] == after[0] and segments == counts, "link-only changes rewrote postings"
        parity(expected, replies(base), "link-only refresh")
    emit("LINK_REFRESH", build=label, linked=LINKS, ids_unchanged=before[0] == after[0],
         pending=counts["pending_documents"], stale=counts["stale_documents"],
         write_bytes=io["write_bytes"], accounting=io["accounting"])


def run_trial(bases, pending, retired, expectations, turn):
    state = (pending, retired)
    for base in bases:
        stats = call(base, "stats")
        index = stats["index"]
        assert (stats["documents"], index["pending_documents"], index["stale_documents"]) == (
            N - retired, pending, retired), (state, stats)
        assert call(base, "check")["integrity"] == "ok"
        identity = signature(base)
        pages = replies(base)
        expected_id, gold = expectations.setdefault(retired, (identity, pages))
        assert identity == expected_id, f"mismatched documents in {state}"
        parity(gold, pages, state)

    args = ["bench", "--iterations", str(ITERATIONS)]
    for query in QUERIES:
        args += ["--query", query]
    runs = [[], []]
    metrics = ("queries_per_second", "p50_us", "p95_us", "p99_us")
    for i in range(ROUNDS):
        first = (i + turn) % 2
        for b in (first, 1 - first):
            result = call(bases[b], *args)
            runs[b].append({key: result[key] for key in metrics})
    qps = []
    for label, samples in zip(LABELS, runs):
        row = {key: median(s[key] for s in samples) for key in metrics}
        rates = [s["queries_per_second"] for s in samples]
        emit("LIVE", build=label, pending=pending, retired=retired, parity=len(QUERIES),
             qps_min=min(rates), qps_max=max(rates), **row)
        qps.append(row["queries_per_second"])
    emit("LIVE_RATIO", pending=pending, retired=retired, factor=qps[1] / qps[0])
    return qps


def compare(root, bins):
    initial, prefix, cuts, changes, retired_url = fixture(root)
    clean = [[binary, "--dir", root / label] for label, binary in zip(LABELS, bins)]
    expected = {}
    for label, base in zip(LABELS, clean):
        written = packed_build(base, initial, label)
    packed = run_trial(clean, 0, 0, expected, 0)
    direct = [bins[1], "--dir", root / "direct"]
    direct_writes = packed_build(direct, initial, "candidate", True)
    assert signature(direct) == expected[0][0]
    parity(expected[0][1], replies(direct), "direct ingestion")
    if written and direct_writes:
        emit("BULK_COMPARE", direct_vs_regular=direct_writes / written, parity=len(QUERIES))

    for label, base in zip(LABELS, clean):
        # All CLI processes have exited. Copy a closed database for the
        # independent graph test, including any sidecars on this runner.
        links = [base[0], "--dir", root / (label + "-links")]
        shutil.copytree(base[2], links[2])
        link_refresh(links, changes, label, expected[0][1])
        assert call(base, "remove", retired_url)["removed"]
    run_trial(clean, 0, 1, expected, 1)

    seeds = []
    for label, binary in zip(LABELS, bins):
        seed = [binary, "--dir", root / (label + "-prefix")]
        assert call(seed, "import", prefix)["indexed"] == N - max(TAILS)
        call(seed, "pack")
        seeds.append(seed)
    for turn, (pending, (before, after)) in enumerate(cuts.items(), 2):
        bases = []
        for label, seed in zip(LABELS, seeds):
            base = [seed[0], "--dir", root / f"{label}-{pending}"]
            shutil.copytree(seed[2], base[2])
            if before.stat().st_size:
                assert call(base, "import", before)["indexed"] == max(TAILS) - pending
                call(base, "pack")
            assert call(base, "import", after)["indexed"] == pending
            bases.append(base)
        mixed = run_trial(bases, pending, 0, expected, turn)
        emit("RETENTION", pending=pending, **{label: m / p for label, m, p in zip(LABELS, mixed, packed)})
        if pending == max(TAILS):
            for base in bases:
                assert call(base, "remove", retired_url)["removed"]
            run_trial(bases, pending, 1, expected, turn + 1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    if not hasattr(os, "sched_getaffinity"):
        parser.error("Linux is required for CPU affinity and process accounting")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    bins = [p.resolve(strict=True) for p in (args.baseline, args.candidate)]
    versions = [subprocess.check_output([p, "--version"], env=ENV, text=True).strip() for p in bins]
    emit("LIVE_SETUP", cpu=cpu, versions=versions, documents=N, queries=QUERIES, rounds=ROUNDS,
         iterations=ITERATIONS, input="tools/benchmark.py seed 83", timestamp=4_000_000_000)
    with tempfile.TemporaryDirectory(prefix="sift-live-") as temp:
        compare(Path(temp).resolve(), bins)


if __name__ == "__main__":
    main()
