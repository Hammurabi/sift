"""Compare three writer policies using one Linux release build and identical input.

Only --workload wet reads the network. Its compressed stream goes to each
importer's stdin. Logs contain counts and identity digests, never page text.
"""
import argparse
from contextlib import closing
import sqlite3
import json
import os
from pathlib import Path
import runpy
import shlex
from statistics import median
import subprocess
import tempfile
import time


HERE = Path(__file__).resolve().parent
compare = runpy.run_path(str(HERE / "compare.py"))
io_run = runpy.run_path(str(HERE / "wear.py"))["io_run"]
stream = runpy.run_path(str(HERE / "web.py"))["stream"]
FLAGS = {
    "default": (),
    "token": ("--token-compression",),
    "discovery": ("--discovery", "--target-page-bytes", "640",
                  "--premium-percent", "3", "--token-compression"),
}
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
emit = compare["emit"]


def wet_stream(binary, root, stores, full=False):
    # Keep web.py's common byte stream, including all backoff/error handling.
    # GNU time captures wait4(2) accounting separately for each importer.
    launchers = []
    for name in FLAGS:
        path = root / f"run-{name}"
        cmd = ["/usr/bin/time", "-f", "%M %O", "-o", str(root / f"io-{name}"), str(binary)]
        path.write_text('#!/bin/sh\nexec ' + shlex.join(cmd) + ' "$@"\n')
        path.chmod(0o700)
        launchers.append(path)
    start = time.monotonic()
    reports = stream(launchers, list(stores.values()), 50_000 if full else 5000, ENV,
                     import_options=list(FLAGS.values()))
    emit("FANOUT", seconds=time.monotonic() - start, archive=reports[0]["sources"][0])
    assert not list(root.rglob("*.wet*")), "unexpected archive on disk"
    metrics = {}
    for name, report in zip(FLAGS, reports, strict=True):
        assert report["sources"] == reports[0]["sources"]
        if full:
            assert report["stop"]=="complete" and report["submitted"]==reports[0]["submitted"]
        else:
            assert report["submitted"]==5000
        rss, blocks = map(int, (root / f"io-{name}").read_text().split())
        metrics[name] = dict(max_rss_kib=rss, oublock_bytes=blocks * 512)
    return metrics


def generated(binary, root, stores):
    # The shared fixture pins explicit tiers. Compare automatic retention for all policies.
    command = (*compare["input_command"]("generated", root), "--tier", "auto")
    metrics = {}
    for name, store in stores.items():
        start = time.monotonic()
        result, usage = io_run([binary, "--dir", store, *command, *FLAGS[name]], ENV)
        assert result["indexed"] == 10_000, result
        metrics[name] = dict(usage, seconds=time.monotonic() - start)
    return metrics


def trial(binary, root, workload, full=False):
    stores = {name: root / name for name in FLAGS}
    queries = compare["QUERIES"][workload]
    ingest = wet_stream(binary, root, stores, full) if workload == "wet" else generated(binary, root, stores)

    def call(name, *args):
        return json.loads(subprocess.check_output([binary, "--dir", stores[name], *args],
                                                 env=ENV, timeout=180))

    rows, samples, rankings = {}, {}, {}
    for name, store in stores.items():
        _, pack = io_run([binary, "--dir", store, "pack"], ENV)
        assert call(name, "check")["integrity"] == "ok"
        stats = call(name, *FLAGS[name], "stats")
        row = compare["inspect"](store, stats)
        assert not row["index"]["pending_documents"]
        if name.startswith("discovery"):
            assert stats["density"]["discovery_documents"] > 0
        row.update(density=stats["density"], ingest=ingest[name], pack=pack,
                   host_output_bytes=ingest[name]["oublock_bytes"] + pack["oublock_bytes"])
        with closing(sqlite3.connect((store/"sift.sqlite3").as_uri()+"?mode=ro", uri=True)) as db:
            payload, ordinary, joint, derived, grouped = db.execute("""
                SELECT sum(length(cast(title AS blob))+length(body)),
                       total(substr(body,1,1)=x'eb'),total(substr(body,1,1)=x'ec'),
                       total(substr(body,1,1)=x'e8' AND substr(body,4,1)=x'eb'),
                       total(substr(body,1,1)=x'e9') FROM docs""").fetchone()
            shared = db.execute("SELECT coalesce(sum(length(data)),0) FROM display_groups").fetchone()[0]
            row["display"] = dict(field_bytes=payload+shared, tokens=ordinary,
                                  joint=joint, derived_tokens=derived, grouped=grouped)
        rows[name] = row
        samples[name] = []
        rankings[name] = []
        for query in queries:
            hits = call(name, "search", query, "--lexical", "--evidence")["results"]
            strict = call(name, "search", query, "--lexical", "--evidence-only")["results"]
            assert all(h["evidence"]["spans_cover_query"] and
                       h["evidence"]["spans"] for h in strict)
            assert all("\uf8ff" not in h["snippet"] for h in hits)
            rankings[name].append(([h["url"] for h in hits], [h["url"] for h in strict]))
    assert len({row["docs_sha256"] for row in rows.values()}) == 1, "document identity drift"
    assert rankings["default"] == rankings["token"], "lossless compression changed results"

    # One warm client per process, alternating order, same CPU and queries.
    command = ["bench", "--iterations", "200", *(a for q in queries for a in ("--query", q))]
    for i in range(4):
        for name in (reversed(FLAGS) if i % 2 else FLAGS):
            result, usage = io_run([binary, "--dir", stores[name], *command], ENV)
            samples[name].append({k: result[k] for k in
                                  ("queries_per_second", "p50_us", "p95_us", "p99_us",
                                   "results_returned")} | {"max_rss_kib": usage["max_rss_kib"]})
    for name, row in rows.items():
        sample = samples[name]
        timing = {k: median(s[k] for s in sample) for k in sample[0]}
        direct=[]
        for _ in range(4):
            result, _ = io_run([binary, "--dir", stores[name], "--no-display-cache", *command], ENV)
            assert result["results_returned"]==timing["results_returned"]
            direct.append(result["queries_per_second"])
        emit("MEASURE", workload=workload, policy=name, lexical=timing,
             direct_decode_qps=median(direct), **row)
        for idx, kind in enumerate(("lexical", "strict")):
            # Overlap is a relevance-change indicator, not judged recall.
            pairs = [(base[idx], new[idx]) for base, new in
                     zip(rankings["default"], rankings[name], strict=True)]
            emit("OVERLAP", policy=name, mode=kind, workload=workload,
                 baseline_hits=sum(len(a) for a, _ in pairs),
                 hits=sum(len(b) for _, b in pairs),
                 common_hits=sum(len(set(a) & set(b)) for a, b in pairs),
                 queries_with_hits=sum(bool(b) for _, b in pairs),
                 queries=len(queries))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--workload", choices=["generated", "wet"], default="generated")
    parser.add_argument("--full-object", action="store_true", help="read the entire pinned WET object")
    parser.add_argument("--sweep", action="store_true", help="also test discovery at 384 and 1024 bytes")
    args = parser.parse_args()
    if args.full_object and args.workload!="wet":
        parser.error("--full-object requires --workload wet")
    if args.sweep:
        for goal in ("384","1024"):
            FLAGS["discovery-"+goal] = ("--discovery", "--target-page-bytes",goal,
                                        "--premium-percent","3")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    emit("CONFIG", cpu=cpu, options=FLAGS, workload=args.workload, full_object=args.full_object)
    with tempfile.TemporaryDirectory() as tmp:
        trial(args.binary.resolve(strict=True), Path(tmp), args.workload,args.full_object)
