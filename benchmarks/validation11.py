"""Compare 0.10 and 0.11 on one streamed WET object, without an archive file.

Linux, Python 3.10+, GNU time. The default uses the historical 5,000-record
prefix. Redirect stdout to a JSON file. Concurrent import wall time covers
the entire fan-out, so it is unsuitable for per-engine throughput claims.
"""
import argparse
from contextlib import closing, redirect_stdout
import hashlib
import json
import os
from pathlib import Path
import runpy
import shlex
import sqlite3
from statistics import median
import subprocess
import sys
import tempfile
import time


shared = runpy.run_path(str(Path(__file__).with_name("discovery.py")))
ENV, io_run = shared["ENV"], shared["io_run"]
compare = shared["compare"]
QUERIES = compare["QUERIES"]["wet"]
DISCOVERY = shared["FLAGS"]["discovery"]
BALANCED = ("--balanced", "--target-page-bytes", "896", "--premium-percent", "3",
            "--token-compression")
ROUNDS = compare["ROUNDS"]
ITERATIONS = compare["ITERATIONS"]


def configurations(old, new, sweep=False):
    if sweep:
        plans = {"0.10-full": (old, (), False), "0.11-full": (new, (), False),
                 "0.11-discovery-direct": (new, DISCOVERY, True)}
        for size in (512, 640, 768, 896):
            flags = ("--balanced", "--target-page-bytes", str(size), "--premium-percent", "3",
                     "--token-compression")
            plans[f"balanced-{size}-direct"] = (new, flags, True)
        return plans
    # Use explicit writer choices for stdin. There is no file size from
    # which to infer the automatic direct-pack threshold.
    return {
        "0.10-full": (old, (), False),
        "0.10-discovery": (old, DISCOVERY, False),
        "0.11-full": (new, (), False),
        "0.11-discovery": (new, DISCOVERY, False),
        "0.11-balanced": (new, BALANCED, False),
        "0.11-direct": (new, (), True),
    }


def posting_env(name):
    if name == "0.12-exact":
        return {"SIFT_IMPACT_POSTINGS_BYTES":"0"}
    if name.startswith("0.12-postings-"):
        return {"SIFT_IMPACT_POSTINGS_BYTES":str(int(name.rsplit("-", 1)[1]))}
    return {}


def ingest(root, plans, stores, full):
    launchers, options = [], []
    for name, (binary, flags, direct) in plans.items():
        command = ["/usr/bin/time", "-f", "%M %O", "-o", str(root / f"io-{name}"), str(binary)]
        if settings := posting_env(name):
            command[-1:] = ["env", *(f"{k}={v}" for k,v in settings.items()), str(binary)]
        if name.startswith(("0.11-", "0.12-")) and not direct:
            command.append("--staged")
        launcher = root / f"run-{name}"
        launcher.write_text('#!/bin/sh\nexec ' + shlex.join(command) + ' "$@"\n')
        launcher.chmod(0o700)
        launchers.append(launcher)
        options.append((*flags, "--direct-pack") if direct else flags)
    start = time.monotonic()
    limit = 50_000 if full else 5000
    with redirect_stdout(sys.stderr):
        reports = shared["stream"](launchers, list(stores.values()), limit, ENV, import_options=options)
    elapsed = time.monotonic() - start
    if list(root.rglob("*.wet*")):
        raise RuntimeError("archive left on disk")
    metrics = {}
    for name, report in zip(plans, reports, strict=True):
        if (report["sources"] != reports[0]["sources"]
                or report["submitted"] != reports[0]["submitted"]
                or (full and report["stop"] != "complete")
                or (not full and report["submitted"] != limit)):
            raise RuntimeError(f"inconsistent WET input for {name}")
        if report["direct_pack"] != plans[name][2]:
            raise RuntimeError(f"unexpected pack path for {name}")
        rss, blocks = map(int, (root / f"io-{name}").read_text().split())
        metrics[name] = {key: report[key] for key in
                         ("submitted", "indexed", "updated", "duplicate", "stop", "direct_pack")}
        metrics[name].update(max_rss_kib=rss, oublock_bytes=blocks * 512)
        if "bootstrap" in report:
            metrics[name]["bootstrap"] = report["bootstrap"]
    return reports[0]["sources"][0], elapsed, metrics


def inspect(store, stats, ingest_usage, pack_usage):
    row = compare["inspect"](store, stats)
    if row["index"]["pending_documents"]:
        raise RuntimeError("pack left a writable tail")
    with closing(sqlite3.connect((store / "sift.sqlite3").as_uri() + "?mode=ro", uri=True)) as db:
        eligible, mean = db.execute("SELECT sum(quality >= 0.8), avg(quality) FROM docs").fetchone()
        # Includes title, URL, gap markers and any stale slots.
        gross = db.execute("SELECT sum(tokens) FROM packed_segments").fetchone()[0]
    host = ingest_usage["oublock_bytes"] + pack_usage["oublock_bytes"]
    row.update(density=stats["density"], quality_at_least_08=eligible, mean_quality=mean,
               gross_tokens=gross, ingest=ingest_usage, pack=pack_usage, host_output_bytes=host,
               host_output_per_document=host / row["documents"],
               directory_bytes_per_document=row["directory_bytes"] / row["documents"])
    return row


def rankings(call):
    observed = {"lexical": [], "strict": []}
    for q in QUERIES:
        for kind, flag in (("lexical", "--evidence"), ("strict", "--evidence-only")):
            hits = call("search", q, "--limit", "10", "--lexical", flag)["results"]
            if any("\uf8ff" in h["snippet"] for h in hits):
                raise RuntimeError("gap marker in display")
            if kind == "strict" and any(not h["evidence"]["spans_cover_query"]
                                        or not h["evidence"]["spans"] for h in hits):
                raise RuntimeError("strict result without covering evidence")
            observed[kind].append([h["url"] for h in hits])
    return observed


def overlap(baseline, actual):
    # URL overlap measures the change in the top ten. The WET object has
    # no qrels, so this must never be labelled relevance or judged recall.
    pairs = list(zip(baseline, actual, strict=True))
    base = sum(len(a) for a, _ in pairs)
    common = sum(len(set(a) & set(b)) for a, b in pairs)
    return dict(queries=len(pairs), baseline_hits=base, common_hits=common,
                fraction=common / base if base else None,
                identical_lists=sum(a == b for a, b in pairs),
                hits=sum(map(len, actual)), queries_with_hits=sum(map(bool, actual)))


def trial(root, old, new, full, sweep=False, *, custom=None, versions=("0.10", "0.11")):
    plans = configurations(old, new, sweep) if custom is None else custom
    stores = {name: root / name for name in plans}
    archive, seconds, usage = ingest(root, plans, stores, full)
    rows, hits = {}, {}
    for name, (binary, flags, _) in plans.items():
        store = stores[name]

        env = ENV | posting_env(name)

        def call(*args):
            return json.loads(subprocess.check_output([binary, "--dir", store, *args],
                                                      env=env, timeout=180))

        _, pack = io_run([binary, "--dir", store, "pack"], ENV)
        if call("check")["integrity"] != "ok":
            raise RuntimeError(f"integrity failure for {name}")
        rows[name] = inspect(store, call(*flags, "stats"), usage[name], pack)
        hits[name] = rankings(call)
    if len({row["docs_sha256"] for row in rows.values()}) != 1:
        raise RuntimeError("input identities differ after indexing")

    # Same historical query mix and warm single-client, top-ten benchmark.
    # Reverse order every round to balance systematic drift.
    command = ("bench", "--iterations", str(ITERATIONS),
               *(arg for query in QUERIES for arg in ("--query", query)))
    samples = {name: [] for name in plans}
    for i in range(ROUNDS):
        for name in (reversed(plans) if i % 2 else plans):
            result, resource = io_run([plans[name][0], "--dir", stores[name], *command], ENV)
            sample = {key: result[key] for key in ("queries_per_second", "p50_us", "p95_us",
                                                    "p99_us", "results_returned")}
            samples[name].append(dict(sample, max_rss_kib=resource["max_rss_kib"]))
    for name, row in rows.items():
        row["rounds"] = samples[name]
        row["lexical"] = {k: median(r[k] for r in samples[name]) for k in samples[name][0]}
        row["overlap"] = {
            base: {kind: overlap(hits[base][kind], actual) for kind, actual in hits[name].items()}
            for base in (v+"-full" for v in versions)
        }
    return dict(workload="wet", full_object=full, archive=archive, fanout_seconds=seconds,
                queries=QUERIES, iterations=ITERATIONS, rounds=ROUNDS,
                binary_sha256={v: hashlib.sha256(path.read_bytes()).hexdigest()
                               for v, path in zip(versions, (old, new), strict=True)},
                runs=rows)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--old", type=Path, required=True, help="SIFT 0.10 release executable")
    parser.add_argument("--new", type=Path, required=True, help="SIFT 0.11 release executable")
    parser.add_argument("--full-object", action="store_true", help="consume the complete WET object")
    parser.add_argument("--sweep", action="store_true", help="compare reduced coverage targets under direct packing")
    args = parser.parse_args()
    old, new = (p.resolve(strict=True) for p in (args.old, args.new))
    if old.samefile(new):
        parser.error("provide two distinct release builds")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    with tempfile.TemporaryDirectory() as tmp:
        report = trial(Path(tmp), old, new, args.full_object, args.sweep)
    print(json.dumps(dict(report, cpu=cpu), indent=2, sort_keys=True, allow_nan=False))
