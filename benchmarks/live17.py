"""One-CPU replay of the previous live writer and its Atlas replacement.

Run on Linux with the candidate and a pinned 0.16 binary, respectively.
The metric is uncached top-ten lexical retrieval with normal result construction.
No query is supplied to a builder. Never log downloaded text, IDs or URLs.
"""
import argparse
from contextlib import closing
from hashlib import sha256
import http.client
import json
import os
from pathlib import Path
import socket
import sqlite3
import ssl
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import validation11
from web16 import (DOCS_SHA256, ENV, EXPECTED, PROBES, QUERIES, TIMER, compare,
                   emit, overlap, require, usage)

RAM = ("--ram-mib", "4096")
ROUNDS = 4


def call(binary, store, *args, log=None):
    cmd = [binary, "--dir", store, *RAM, *args]
    if log is not None:
        cmd = [*TIMER, log, *cmd]
    return json.loads(subprocess.check_output(cmd, env=ENV | {"LC_ALL": "C"}, timeout=600))


def ingest(root, engines, offline):
    plans = {name: (binary, ("--staged", *RAM, *flags), False)
             for name, (binary, flags) in engines.items()}
    if not offline:
        wet = root / "wet"
        wet.mkdir()
        try:
            name, _, rows = validation11.ingest(wet, plans, {k: wet/k for k in plans}, True)
        except (ConnectionError, TimeoutError, socket.gaierror, ssl.SSLError,
                http.client.HTTPException, EOFError) as error:
            print("WET transport unavailable:", type(error).__name__, flush=True)
        except RuntimeError as error:
            if not str(error).startswith(("Common Crawl HTTP", "Archive requested")):
                raise
            print("WET unavailable:", str(error), flush=True)
        else:
            require(all(all(row[k] == v for k, v in EXPECTED.items()) for row in rows.values()),
                    "pinned importer counts changed")
            return wet, name, list(QUERIES), PROBES
    # Distinct output label and directory. Never substitute generated numbers
    # for WET when a compiler, query or identity check fails.
    generated = root / "generated"
    generated.mkdir()
    cmd = compare["input_command"]("generated", generated)
    for name, (binary, flags) in engines.items():
        row = call(binary, generated/name, "--staged", *flags, *cmd, "--tier", "auto")
        require(row["indexed"] == 10000 and row["stop"] == "complete", "generated import failed")
    original = list(compare["QUERIES"]["generated"]) + ["algebra", "statistics OR ecology"]
    extra = [f"w{i * 41}" for i in range(48)] + [f"w{i * 31} OR w{i * 29 + 7}" for i in range(48)]
    return generated, "generated-10000", original, original + extra


def atlas_files(store):
    with closing(sqlite3.connect((store/"sift.sqlite3").as_uri()+"?mode=ro", uri=True)) as db:
        pending, = db.execute("""
            SELECT COUNT(*) FROM atlas_versions v
            LEFT JOIN atlas_publications p ON p.bucket = v.bucket
            WHERE p.token IS NOT v.token
        """).fetchone()
        require(pending == 0, "cannot time partial or stale snapshot publication")
    return {p.relative_to(store): (p.stat().st_ino, p.stat().st_size, p.stat().st_mtime_ns)
            for p in (store/"atlas-live").rglob("atlas.sft")}


def refresh(binary, store, label):
    start = time.perf_counter()
    report = call(binary, store, "--snapshot-timeout", "240", "atlas", "refresh")
    elapsed = time.perf_counter() - start
    emit("REFRESH17", dict(phase=label, seconds=elapsed,
                           **{k: v for k, v in report.items() if isinstance(v, (int, float))}))
    if label == "one-edit":
        require(report["compiled_documents"] == 1, "an edit recompiled unrelated documents")
    if label == "unchanged":
        require(report["compiled_documents"] == 0, "an idle refresh recompiled documents")
    return elapsed


def delta(binary, store):
    original = atlas_files(store)
    idle = refresh(binary, store, "unchanged")
    require(original == atlas_files(store), "unchanged snapshot was rebuilt")
    # Change an existing URL, including its body, to force a real mutation.
    with closing(sqlite3.connect((store/"sift.sqlite3").as_uri()+"?mode=ro", uri=True)) as db:
        url, ts = db.execute("SELECT url,timestamp FROM docs ORDER BY id DESC LIMIT 1").fetchone()
    require(url.startswith(("https://", "http://")), "expected a plain URL")
    patch = store.parent/"patch.jsonl"
    patch.write_text(json.dumps(dict(url=url, timestamp=ts+1, title="Iridescent morning",
                                     text="Luminous aurora and zircolumina light the northern sky.",
                                     quality=.9, lang="en")) + "\n", encoding="utf-8")
    update = call(binary, store, "--balanced", "import", patch, "--tier", "auto")
    require(update["updated"] == 1, "mutation did not replace a page")
    edit = refresh(binary, store, "one-edit")
    new = atlas_files(store)
    unchanged = sum(v == new.get(k) for k, v in original.items())
    require(unchanged == len(original) and len(new) == unchanged + 1,
            "single edit should preserve the existing runs and add one delta")
    result = call(binary, store, "search", "--lexical", "zircolumina")
    require([hit["url"] for hit in result["results"]] == [url], "updated content missing")
    return dict(noop_s=idle, edit_s=edit, reused_files=unchanged, prior_files=len(original),
                new_files=len(new)-unchanged, compiled_documents=1)


def measure(root, pairs, questions, repeats, lists, samples):
    count = len(questions) * repeats
    args = ("bench", "--iterations", str(count),
            *(a for query in questions for a in ("--query", query)))
    for i in range(ROUNDS):
        for name in (reversed(pairs) if i % 2 else pairs):
            log = root/"reader.time"
            row = call(pairs[name], root/name, *args, log=log)
            require(row["queries"] == questions and row["warmup"] == len(questions) and
                    row["iterations"] == count, "reader workload drift")
            if name == "atlas":
                require(0 < row["atlas_queries"] <= count, "Atlas did not handle any timed query")
                actual = row["warm_ids"]
                require(len(actual) == len(questions) and
                        all(len(set(ids)) == len(ids) <= 10 for ids in actual), "invalid top ten")
                # The freshness multiplier advances with wall time. Compare
                # the first warm pass and record subsequent drift separately.
                lists.setdefault(name, actual)
            sample = {k: row[k] for k in ("queries_per_second", "p50_us", "p95_us",
                                          "p99_us", "results_returned")}
            sample.update(peak_rss_kib=usage(log)["peak_rss_kib"],
                          atlas_queries=row.get("atlas_queries", 0), iterations=count)
            if name == "atlas":
                sample["changed_top_tens"] = sum(a != b for a, b in zip(lists[name], actual))
            samples[name].append(sample)
    return {name: {k: median(r[k] for r in rows) for k in rows[0]} for name, rows in samples.items()}


def trial(root, current, previous, offline):
    engines = {"full": (previous, ()), "live": (previous, ("--balanced",)),
               "atlas": (current, ("--balanced",))}
    root, archive, short, extended = ingest(root, engines, offline)
    output = dict(archive=archive, queries=extended, sizes={}, tests={}, versions={})
    for name, (binary, _) in engines.items():
        store = root/name
        call(binary, store, "pack")
        require(call(binary, store, "check")["integrity"] == "ok", "integrity check failed")
        info = compare["inspect"](store, call(binary, store, "stats"))
        require(not info["index"]["pending_documents"], "unpacked reader")
        require(output.setdefault("docs_sha256", info["docs_sha256"]) == info["docs_sha256"],
                "ordered URL, ID or digest differs between readers")
        if archive != "generated-10000":
            require(info["docs_sha256"] == DOCS_SHA256, "archive identity changed")
        output["versions"][name] = sha256(binary.read_bytes()).hexdigest()
        output["documents"] = count = info["documents"]
        output["sizes"][name] = dict(db_bytes=info["used_bytes"],
                                      db_bytes_per_page=info["bytes_per_document"],
                                      directory_bytes=info["directory_bytes"],
                                      directory_bytes_per_page=info["directory_bytes"]/count)
    require(output["versions"]["live"] != output["versions"]["atlas"], "identical executables")
    store = root/"atlas"
    output["first_build_s"] = refresh(current, store, "initial")
    files = atlas_files(store)
    require(len(files) >= 2, "expected multiple independent Atlas files")
    snapshots = sum(size for _, size, _ in files.values())
    directory = sum(p.stat().st_size for p in store.rglob("*") if p.is_file())
    output["sizes"]["atlas"].update(files=len(files), snapshot_bytes=snapshots,
                                     snapshot_bytes_per_page=snapshots/count,
                                     directory_bytes=directory, directory_bytes_per_page=directory/count)
    # IDs identify the same URLs on every reader after the identity check.
    # Run untimed references on the unmodified binary before timing both builds.
    controls = {}
    for name in ("full", "live"):
        controls[name] = [[hit["id"] for hit in call(previous, root/name, "search",
                          "--lexical", "--limit", "10", "--", q)["results"]] for q in extended]
    if archive != "generated-10000":
        require(sum(map(len, controls["full"])) == 1045, "reference hit count changed")
    for group, questions, repeats in (("original", short, 50), ("extended", extended, 10)):
        pairs = {"live": previous, "atlas": current}
        samples = {k: [] for k in pairs}
        lists = {k: v[:len(questions)] for k, v in controls.items()}
        medians = measure(root, pairs, questions, repeats, lists, samples)
        agreement = {k: overlap(lists["full"], lists[k]) for k in pairs}
        different = [i for i, (a, b) in enumerate(zip(lists["full"], lists["atlas"])) if a != b]
        output["tests"][group] = dict(rounds=samples, medians=medians, agreement=agreement,
                                      atlas_differences=different)
        emit("DIFF17", dict(group=group, indices=different))
        emit("MATCH17", dict(group=group, medians=medians, agreement=agreement))
    output["update"] = delta(current, store)
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("previous", type=Path)
    parser.add_argument("--offline", action="store_true", help="use only the generated workload")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    with TemporaryDirectory() as temp:
        report = trial(Path(temp).resolve(), args.candidate.resolve(strict=True),
                       args.previous.resolve(strict=True), args.offline)
    report.update(cpu=cpu, revision=os.environ.get("GITHUB_SHA"), ram_mib=4096,
                  baseline_revision=os.environ.get("PREVIOUS"))
    if args.output:
        args.output.write_text(json.dumps(report, indent=2, allow_nan=False)+"\n", encoding="utf-8")
    summary = {k: v for k, v in report.items() if k != "queries"}
    summary["tests"] = {k: {m: v[m] for m in ("medians", "agreement")}
                        for k, v in report["tests"].items()}
    emit("LIVE17", summary)


if __name__ == "__main__":
    main()
