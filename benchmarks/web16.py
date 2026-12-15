"""Measure standalone Atlas snapshots on the pinned whole-page WET replay.

Linux, Python 3.11+ and GNU time. Compare URL lists to the full positional
store. The WET archive has no relevance judgments. Controls run a new process
per search. Atlas audit batches both modes in a single process after a fresh
open. Their timings measure different workloads. The SQLite inputs go away
before Atlas readers run. No result URLs or page excerpts leave the workspace.
"""
import argparse
from contextlib import closing
from hashlib import sha256
import json
from math import ceil
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import web15
from web15 import (ACTIVE, DOCS_SHA256, ENV, EXPECTED, EXTRA, MORE, QUERIES,
                   TIMER, compare, emit, overlap, require, usage)

PROFILES = ("complete", "balanced", "dense", "compact", "focus", "passages")
CONTROLS = ("full", "layered")
FAMILIES = {"original": QUERIES, **EXTRA, **MORE}
PROBES = [q for queries in FAMILIES.values() for q in queries]
COUNT = EXPECTED["indexed"]
LOCALE = ENV | {"LC_ALL": "C"}


def identity(store):
    """Expand SQLite prefix IDs before hashing, exactly as the Atlas writer does."""
    path = store / "sift.sqlite3"
    digest, urls = sha256(), set()
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        prefixes = {}
        if db.execute("SELECT 1 FROM sqlite_schema WHERE name='url_prefixes'").fetchone():
            prefixes = dict(db.execute("SELECT id,prefix FROM url_prefixes"))
        for doc, url, body in db.execute("SELECT id,url,digest FROM docs ORDER BY id"):
            if url.startswith("@"):
                code, path = url[1:].split("/", 1)
                url = prefixes[int(code)] + path
            require(url and "\0" not in url and len(body) == 32, "invalid document")
            digest.update(doc.to_bytes(8, "little"))
            digest.update(url.encode("utf-8") + b"\0" + body)
            urls.add(url)
    require(len(urls) == COUNT, "non-unique or missing expanded URLs")
    return digest.hexdigest(), urls


def controlled_build(root, binary, with_passages):
    plans = {name: web15.PLANS[name] for name in CONTROLS}
    if with_passages:
        args, flags = plans["layered"]
        args = list(args)
        args[args.index("--evidence-bytes")+1] = "0"
        plans["passage_stage"] = ((*args, "--atlas-passages"), flags)
    stores = {name: root/name for name in plans}
    previous = web15.PLANS
    try:
        web15.PLANS = plans
        archive, seconds = web15.ingest(root, binary, stores)
    finally:
        web15.PLANS = previous
    rows = {}
    anchor = None
    for name, store in stores.items():
        compiler, build = web15.build_metrics(root, binary, store)
        env = LOCALE | (ACTIVE if name == "layered" else {})

        def call(action):
            return json.loads(subprocess.check_output([binary, "--dir", store, action],
                                                      env=env, timeout=600))

        require(call("check")["integrity"] == "ok", f"control integrity failure in {name}")
        info = compare["inspect"](store, call("stats"))
        require(info["docs_sha256"] == DOCS_SHA256 and info["documents"] == COUNT
                and not info["index"]["pending_documents"], f"corpus drift in {name}")
        current = identity(store)
        if anchor is None:
            anchor = current
        require(current == anchor, "different expanded document identities")
        row = rows[name] = {k: info[k] for k in (
            "documents", "index_bytes", "used_bytes", "bytes_per_document", "file_bytes",
            "directory_bytes", "docs_sha256")}
        row.update(compiler=compiler, build=build, flags=plans[name][0], writer_env=plans[name][1],
                   expanded_sha256=current[0])
    return archive, seconds, rows, anchor


def check_urls(urls, known):
    require(isinstance(urls, list) and len(urls) <= 10
            and all(isinstance(s, str) and s in known for s in urls)
            and len(set(urls)) == len(urls), "unknown or repeated URL or invalid result count")


def query_control(binary, store, known):
    env = LOCALE | (ACTIVE if store.name == "layered" else {})
    results, timings = [], {}
    for kind, flags in (("urls", ()), ("strict", ("--evidence-only",))):
        elapsed = []
        for i, query in enumerate(PROBES):
            start = time.monotonic()
            data = subprocess.check_output(
                [binary, "--dir", store, "search", "--lexical", "--limit", "10",
                 *flags, "--", query], env=env, timeout=180)
            elapsed.append(time.monotonic()-start)
            hits = json.loads(data)["results"]
            if kind == "strict":
                for hit in hits:
                    proof = hit["evidence"]
                    require(proof["spans_cover_query"] and proof["spans"] and
                            proof["match_field"] == "body", "unverified strict control result")
            require(all("\uf8ff" not in h["snippet"] for h in hits), "gap in control display")
            urls = [hit["url"] for hit in hits]
            check_urls(urls, known)
            if kind == "urls":
                results.append({})
            results[i][kind] = urls
        elapsed.sort()
        timings[kind] = dict(processes=len(elapsed), wall_s=sum(elapsed),
                             p50_ms=1000*elapsed[ceil(.50*len(elapsed))-1],
                             p95_ms=1000*elapsed[ceil(.95*len(elapsed))-1])
    return results, timings


def grade(reference, observed):
    """Aggregate and per-query diagnostics. Each mode has its own denominator."""
    require(len(reference) == len(observed) == len(PROBES), "wrong audit length")
    summaries, missing, diagnostics = {}, {}, []
    start = 0
    for family, probes in FAMILIES.items():
        stop = start + len(probes)
        expected = reference[start:stop]
        actual = observed[start:stop]
        summaries[family] = {mode: overlap([r[key] for r in expected], [r[key] for r in actual])
                             for mode, key in (("lexical", "urls"), ("strict", "strict"))}
        if "missing" in actual[0]:
            counts = [len(r["missing"]) for r in actual]
            missing[family] = dict(queries=sum(n > 0 for n in counts), operands=sum(counts))
        for a, b in zip(expected, actual, strict=True):
            values = []
            for key in ("urls", "strict"):
                x, y = a[key], b[key]
                values.extend((len(x), len(y), len(set(x) & set(y)), int(x == y)))
            values.append(len(b["missing"]) if "missing" in b else None)
            diagnostics.append(values)
        start = stop
    result = dict(overlap=summaries["original"],
                  probe_overlap={k: summaries[k]["lexical"] for k in EXTRA},
                  strict_probe={k: summaries[k]["strict"] for k in EXTRA},
                  new_queries={k: summaries[k]["lexical"] for k in MORE},
                  strict_new_queries={k: summaries[k]["strict"] for k in MORE},
                  diagnostics=diagnostics, all={})
    if missing:
        result["missing"] = missing
    for mode, key in (("lexical", "urls"), ("strict", "strict")):
        lists = [r[key] for r in observed]
        summary = result["all"][mode] = overlap([r[key] for r in reference], lists)
        summary["ordered_sha256"] = sha256(json.dumps(lists, separators=(",", ":")).encode()).hexdigest()
    return result


def timed(binary, store, action, *args):
    log = store.parent/f"{store.name}-{action}.usage"
    cmd = [*TIMER, log, binary, "--dir", store, "atlas", action, *args]
    reply = json.loads(subprocess.check_output(cmd, env=LOCALE, timeout=900))
    return reply, usage(log)


def size(store):
    path = store / "atlas.sft"
    require(path.is_file() and not path.is_symlink() and path.stat().st_nlink == 1
            and list(store.iterdir()) == [path], "expected one independent atlas.sft file")
    return path.stat().st_size


def atlas_build(binary, store, source, digest):
    info, build = timed(binary, store, "build", source, "--profile", store.name)
    n = size(store)
    require(info["bytes"] == n > 0 and info["documents"] == COUNT,
            "Atlas size or document count changed")
    require(info["docs_sha256"] == digest, "Atlas expanded identity mismatch")
    emit("BUILD16", dict(name=store.name, bytes=n, build=build))
    return dict(documents=COUNT, docs_sha256=digest, compiler=info, build=build,
                file_bytes=n, directory_bytes=n, used_bytes=n, bytes_per_document=n/COUNT)


def atlas_read(binary, store, row, queries, known, reference):
    checked, check_time = timed(binary, store, "check")
    require(checked["integrity"] == "ok" and checked["documents"] == COUNT
            and checked["bytes"] == row["file_bytes"], "reopened snapshot failed integrity")
    require(checked["docs_sha256"] == row["docs_sha256"], "reopened documents changed")
    require(checked["columns_blake3"] == row["compiler"]["columns_blake3"],
            "reopened columns changed")
    audit, audit_time = timed(binary, store, "audit", queries)
    results = audit.pop("results")
    require(len(results) == len(PROBES) and size(store) == row["file_bytes"],
            "incomplete audit or snapshot size changed")
    for result in results:
        check_urls(result["urls"], known)
        check_urls(result["strict"], known)
        require(isinstance(result["missing"], list)
                and all(isinstance(s, str) for s in result["missing"]),
                "missing operand list required for every probe")
    row.update(check_process=check_time, audit_process=audit_time,
               audit=audit, **grade(reference, results))


def trial(root, binary, profiles):
    with TemporaryDirectory(dir=root) as staging:
        scratch = Path(staging)
        archive, seconds, runs, (digest, known) = controlled_build(scratch, binary, "passages" in profiles)
        # No probe file exists when any of the snapshots are built.
        for name in profiles:
            stage = "passage_stage" if name == "passages" else "layered"
            runs[name] = atlas_build(binary, root/name, scratch/stage, digest)
            runs[name]["built_from"] = stage
        stage_report = runs.pop("passage_stage", None)
        identities = {runs[name]["compiler"]["columns_blake3"] for name in profiles
                      if name in ("complete", "balanced", "passages")}
        require(len(identities) <= 1, "full-vocabulary operand sets differ")
        for name in CONTROLS:
            lists, times = query_control(binary, scratch/name, known)
            if name == "full":
                reference = lists
            row = runs[name]
            row.update(cli=times, **grade(reference, lists))
            emit("ATLAS16", dict(name=name, **row))
        full = runs["full"]
        require(full["overlap"]["lexical"]["hits"] == 100
                and full["overlap"]["strict"]["hits"] == 81
                and sum(r["hits"] for r in full["probe_overlap"].values()) == 665
                and sum(r["hits"] for r in full["strict_probe"].values()) == 606
                and sum(r["hits"] for r in full["new_queries"].values()) == 280,
                "reference denominator drift")

    # Read each file after removing both SQLite stores, their WALs and all launchers.
    queries = root/"queries.txt"
    queries.write_text("".join(q+"\n" for q in PROBES), encoding="utf-8")
    for name in profiles:
        row = runs[name]
        atlas_read(binary, root/name, row, queries, known, reference)
        row["saved_vs_layered_bytes"] = runs["layered"]["used_bytes"]-row["file_bytes"]
        emit("ATLAS16", dict(name=name, **row))
    return dict(archive=archive, fanout_seconds=seconds, ingest=EXPECTED, docs_sha256=DOCS_SHA256,
                expanded_sha256=digest, binary_sha256=sha256(binary.read_bytes()).hexdigest(),
                queries=QUERIES, probes=EXTRA, new_queries=MORE, diagnostic_order=list(FAMILIES),
                diagnostic_columns=["ref", "hits", "shared", "exact", "strict_ref", "strict_hits",
                                    "strict_shared", "strict_exact", "missing_operands"],
                profiles=profiles, passage_stage=stage_report, runs=runs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--profiles", nargs="+", choices=PROFILES, default=PROFILES)
    args = parser.parse_args()
    require(len(args.profiles) == len(set(args.profiles)), "duplicate profile")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    with TemporaryDirectory() as tmp:
        report = trial(Path(tmp).resolve(), args.binary.resolve(strict=True), args.profiles)
    emit("WEB16", dict(cpu=cpu, **report))


if __name__ == "__main__":
    main()
