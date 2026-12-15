"""Concurrent HTTP readers and repeated automatic Balanced publications, offline.

python3 -I benchmarks/soak18.py ./sift --rounds 30 --output soak18.json
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
import os
from pathlib import Path
import runpy
import sqlite3
import subprocess
import tempfile
import threading
import time

bench = runpy.run_path(str(Path(__file__).with_name("scale18.py")))
require, profile, runtime = (bench[k] for k in ("require", "profile", "RUNTIME"))


def measure(binary, root, rounds, project=False, rolling=False, exact=False):
    rolling = rolling or exact
    project = project or rolling
    ram = 512 if rolling else 128
    base = [binary, "--dir", root/"db", "--balanced", "--ram-mib", str(ram)]
    if project:
        base.append("--experimental-projection")
    if exact:
        base.append("--exact-phrases")
    # Keep the longer text in the opt-in test so successive builds exercise
    # the same input. This synthetic fixture measures update behavior only.
    tail = (" An observatory logged the rotation, time, and sky brightness at each telescope." * 14
            if project else "")
    options = ["--no-crawl", "--no-seed", "--snapshot-interval", "1s",
               "--snapshot-timeout", "30s", "--query-cache-mib", "0"]
    initial = 16384
    per_round = 64
    report = dict(revision=os.getenv("GITHUB_SHA"), binary_sha256=sha256(binary.read_bytes()).hexdigest(),
                  start_docs=initial, replacements_per_round=per_round, rounds=rounds,
                  readers=2, ram_mib=ram, rolling=rolling, interval_s=1, publications=[])

    def put(ids, generation):
        if rolling and generation == 0:
            initial_wet = bytearray()
            for i in ids:
                marker = "edition0" if i == 0 else "example"
                text = (f"Report {i}\n{marker} field{i % 17} stellar orbit visible item{i} issue0"
                        + tail).encode()
                header = ("WARC/1.0\r\nWARC-Type: conversion\r\n"
                          f"WARC-Target-URI: https://d{i % 128}.test/{i}\r\n"
                          "WARC-Date: 2023-01-01T10:20:30Z\r\n"
                          f"Content-Length: {len(text)}\r\n\r\n")
                initial_wet.extend(header.encode() + text + b"\r\n\r\n")
            row = json.loads(subprocess.check_output([*base, "--staged", "--ram-bootstrap",
                "import", "-", "--format", "wet"], input=bytes(initial_wet),
                env=runtime["ENV"], timeout=180))
            require(row["indexed"] == initial and row["bootstrap"]["report"]["files"] > 1, row)
            return
        records = []
        for i in ids:
            marker = f"edition{generation}" if i == 0 else "example"
            records.append(json.dumps(dict(url=f"https://d{i % 128}.test/{i}", title=f"Report {i}",
                text=f"{marker} field{i % 17} stellar orbit visible item{i} issue{generation}" + tail,
                lang="en", timestamp=1700000000+generation, quality=.8)))
        data = ("\n".join(records)+"\n").encode()
        row = json.loads(subprocess.check_output([*base, "import", "-"], input=data,
                                                 env=runtime["ENV"], timeout=60))
        require(row["updated" if generation else "indexed"] == len(ids), row)

    def current(get, generation):
        deadline = time.monotonic()+30
        while time.monotonic() < deadline:
            stats = get()
            reader = stats.get("atlas_reader") or {}
            atlas = stats["atlas"]
            if (atlas["pending_ranges"] == 0 and reader.get("documents") == initial and
                    reader["publication"] == atlas["publication"]):
                phrase = f"%22edition{generation}%20field0%20stellar%22" if exact else f"edition{generation}"
                page = get(f"/api/search?q={phrase}&lexical=true")
                hits = [h["url"] for h in page["results"]]
                if page.get("engine") == "atlas-balanced" and hits == ["https://d0.test/0"]:
                    return reader
            time.sleep(.025)
        raise TimeoutError(f"edition {generation} failed to become searchable")

    stop = threading.Event()

    def reader(get, seed):
        samples, fallback = [], 0
        while not stop.is_set():
            topic = (len(samples) + seed) % 17
            t = time.monotonic_ns()
            q = f"%22field{topic}%20stellar%20orbit%22" if exact else f"field{topic}"
            page = get(f"/api/search?q={q}&lexical=true")
            if exact:
                require(page.get("phrase_exact") and not page["partial"], "incomplete phrase response")
            samples.append((time.monotonic_ns()-t)/1e6)
            ids = {int(h["url"].rsplit("/", 1)[-1]) for h in page["results"]}
            require(len(ids) == 10 and all(i % 17 == topic for i in ids), "wrong HTTP top ten")
            require(page.get("cached") is False, "response cache enabled")
            fallback += page.get("engine") != "atlas-balanced"
            stop.wait(.01)
        require(samples, "no concurrent requests")
        return samples, fallback

    put(range(initial), 0)
    with runtime["server"](base, *options) as get, ThreadPoolExecutor(max_workers=2) as pool:
        report["initial"] = current(get, 0)
        if exact:
            require(report["initial"]["exact_phrases"], "expected v5")
        if project:
            published = runtime["call"](base, "check")
            report["sealed_initial"] = published["draft_documents"]
            layout_ok = (published.get("rolling") and published["draft_files"] > 1
                         if rolling else published["draft_files"] == 1)
            require(published["integrity"] == "ok" and layout_ok
                    and report["sealed_initial"] == initial, "wrong initial snapshot layout")
            report["initial_files"] = published["draft_files"]
            db = sqlite3.connect((root/"db"/"sift.sqlite3").as_uri()+"?mode=ro", uri=True)
            try:
                require(db.execute("SELECT COUNT(*) FROM docs").fetchone()[0] == 0,
                        "published source rows remain in the draft")
            finally:
                db.close()
        tasks = [pool.submit(reader, get, n) for n in (0, 9)]
        try:
            for n in range(1, rounds+1):
                started = time.monotonic()
                # Spread changes across the original ID space. Revisiting
                # row zero every pass detects stale search hits.
                ids = [0]+[1+((n*229+step*257) % (initial-1)) for step in range(per_round-1)]
                require(len(set(ids)) == per_round, "repeated row")
                put(ids, n)
                committed = time.monotonic()
                require(not get(f"/api/search?q=edition{n-1}&lexical=true")["results"],
                        "retired edition remained visible")
                status = current(get, n)
                report["publications"].append(dict(edition=n, publication=status["publication"],
                        segments=status["segments"], import_ms=(committed-started)*1000,
                        visible_after_import_ms=(time.monotonic()-committed)*1000))
                for task in tasks:
                    if task.done():
                        task.result()
        finally:
            stop.set()
        responses = [t.result() for t in tasks]
        report["http"] = profile([x for samples, _ in responses for x in samples])
        report["fallback"] = sum(n for _, n in responses)
    # Force-kill and reopen the same collection with the scheduler enabled.
    with runtime["server"](base, *options, clean_stop=True) as get:
        report["reopened"] = current(get, rounds)
        require(get("/health")["ok"], "unhealthy on restart")
    checked = runtime["call"](base, "check")
    require(checked["integrity"] == "ok", "integrity error")
    if project:
        require(checked["draft_documents"] == initial, "lost documents across restart")
        report["files_after_restart"] = checked["draft_files"]
        report["identity_after_restart"] = checked["draft_identity"]
    report["visibility"] = profile([r["visible_after_import_ms"] for r in report["publications"]])
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--exact-phrases", action="store_true", help="use v5 rolling snapshots and quoted queries")
    parser.add_argument("--rounds", type=int, default=30)
    parser.add_argument("--experimental-projection", action="store_true")
    parser.add_argument("--rolling", action="store_true",
                        help="start from a sharded WET bootstrap with a 512 MiB reader target")
    parser.add_argument("--output", type=Path, required=True)
    opt = parser.parse_args()
    require(opt.rounds > 0, "positive round count required")
    with tempfile.TemporaryDirectory() as name:
        summary = measure(opt.binary.resolve(strict=True), Path(name), opt.rounds, opt.experimental_projection, opt.rolling, opt.exact_phrases)
    opt.output.write_text(json.dumps(summary, indent=2, allow_nan=False)+"\n", encoding="utf-8")
    print("SOAK22" if opt.exact_phrases else "SOAK19" if opt.experimental_projection or opt.rolling else "SOAK18", summary["http"], summary["visibility"], "fallback", summary["fallback"])
