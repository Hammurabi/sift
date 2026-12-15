"""One growing Balanced collection, real CLI writes and loopback HTTP reads.

python3 -I benchmarks/scale18.py ./target/release/sift --output scale18.json
Use --pages 16384 for a smoke test. Only a run with at least ten million
distinct stored URLs is tagged as a scale run. No network crawl is required.
"""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import random
import runpy
import sqlite3
import subprocess
import tempfile
import time
from urllib.parse import urlencode

# Reuse the service harness and reporting conventions of the million-page test.
PREVIOUS = runpy.run_path(str(Path(__file__).with_name("million17.py")))
RUNTIME = PREVIOUS["RUNTIME"]
ENV = PREVIOUS["ENV"]
require, emit, profile = (PREVIOUS[k] for k in ("require", "emit", "profile"))
sizes, ready = PREVIOUS["sizes"], PREVIOUS["ready"]
SCALE = 10_000_000
RAM = 4096
TOPICS = PREVIOUS["TOPICS"]
REGIONS = "northern southern central eastern western coastal upland inland".split()
LANGUAGES = [("ar", "العراق بغداد"), ("fr", "rivière oiseaux"), ("zh", "上海 音乐")]
SEEN = {0: "steadycompass", 1: "fernquartz", 2: "fernquartz",
        3: "willowmaple", 4: "willowmaple"}
CHANGES = [(1, "amberbirch", "goldenacorn"),
           (1000, "redpoppy", "copperlily"),
           (10000, "purplelotus", "opalreef")]


def url(i):
    return f"https://d{(i // 256) % 32768}.test/{i}"


def batch(source, ids, markers, edited):
    """Fixed, safe literals and integers only. Keep at most one chunk on disk."""
    started = time.monotonic()
    digest = hashlib.sha256()
    with source.open("wb") as stream:
        for i in ids:
            topic = TOPICS[i % len(TOPICS)]
            region = REGIONS[(i // len(TOPICS)) % len(REGIONS)]
            lang, native = LANGUAGES[(i // 127) % 3] if i % 127 == 0 else ("en", "")
            site = ((i * 2654435761) >> 16) % 32749
            material = "cobalt" if i % 7 == 0 else "granite"
            status = "revised" if edited else "survey"
            note = f"{region} {topic} {status} of {material} at station{site} record {i}"
            note += (" " + native if native else "") + (" " + markers[i] if i in markers else "")
            row = (f'{{"url":"{url(i)}","title":"{topic} notes","lang":"{lang}",'
                   f'"text":"{note}","quality":0.7,"timestamp":{1700000000 + int(edited)}}}\n').encode()
            stream.write(row)
            digest.update(row)
    return dict(records=len(ids), bytes=source.stat().st_size, sha256=digest.hexdigest(),
                generation_s=time.monotonic()-started)


def search(get, q, expected=None, allow_fallback=False):
    path = "/api/search?" + urlencode(dict(q=q, lexical="true", limit=10))
    start = time.monotonic_ns()
    result = get(path)
    elapsed = (time.monotonic_ns() - start) / 1e6
    atlas = result.get("engine") == "atlas-balanced"
    require((atlas or allow_fallback) and result.get("cached") is False,
            f"unexpected engine or cache for {q}")
    ids = []
    for hit in result["results"]:
        i = int(hit["url"].rsplit("/", 1)[-1])
        require(hit["url"] == url(i), "unexpected result origin")
        ids.append(i)
    require(0 < len(ids) == len(set(ids)) <= 10, f"invalid results for {q}: {ids}")
    if expected is not None:
        require(sorted(ids) == sorted(expected), f"wrong results for {q}: {ids} vs {expected}")
    return ids, elapsed, atlas


def probes(get, pages):
    rare = {"steadycompass": [0], "fringestone": [pages-1], "fernquartz": [1, 2]}
    valid = {"astronomy": lambda i: TOPICS[i % len(TOPICS)] == "astronomy",
             "networks -cobalt": lambda i: TOPICS[i % len(TOPICS)] == "networks" and i % 7,
             "climate OR energy": lambda i: TOPICS[i % len(TOPICS)] in ("climate", "energy"),
             "optics cobalt": lambda i: TOPICS[i % len(TOPICS)] == "optics" and i % 7 == 0,
             "العراق": lambda i: i % 381 == 0,
             "rivière": lambda i: i % 381 == 127,
             "上海": lambda i: i % 381 == 254}
    samples = []
    timings = {}
    top = {}
    for q in [*rare, *valid]:
        hits, _, _ = search(get, q, rare.get(q))
        if q in valid:
            require(len(hits) == 10 and all(0 <= i < pages and valid[q](i) for i in hits),
                    f"invalid hit for {q}: {hits}")
        top[q] = hits
    for _ in range(5):
        for q in top:
            hits, ms, _ = search(get, q)
            require(hits == top[q], f"unstable ranking for {q}")
            timings.setdefault(q, []).append(ms)
            samples.append(ms)
    return dict(top_tens=top, warm_http=profile(samples), milliseconds_by_query=timings)


def measure(binary, pages, workers, root):
    store = root / "collection"
    source = root / "batch.jsonl"
    base = [binary, "--dir", store, "--ram-mib", str(RAM)]
    result = dict(revision=os.getenv("GITHUB_SHA"), binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                  corpus="generated-scale-18", pages=pages, workers=workers, ram_mib=RAM,
                  input=[], updates={})

    def call(command, timeout=1800):
        start = time.monotonic()
        out = subprocess.check_output(command, timeout=timeout, env=ENV)
        return json.loads(out), time.monotonic()-start

    def ingest(ids, markers, edited=False, initial=False):
        data = batch(source, ids, markers, edited)
        flags = ["--max-storage", "3TB"] if initial else []
        report, elapsed = call([*base, "--balanced", *flags, "import", source, "--direct-pack",
                                "--tier", "auto", "--limit", str(len(ids)+1)])
        source.unlink()
        require(report["stop"] == "complete" and report["submitted"] == len(ids)
                and report["updated" if edited else "indexed"] == len(ids), report)
        return dict(**data, import_s=elapsed, direct_pack=report["direct_pack"])

    def census(expected):
        with closing(sqlite3.connect((store/"sift.sqlite3").as_uri()+"?mode=ro", uri=True)) as db:
            rows = db.execute("SELECT COUNT(*) FROM docs").fetchone()[0]
            # docs.url has a UNIQUE index. Count the distinct stored keys as well.
            urls = db.execute("SELECT COUNT(*) FROM (SELECT DISTINCT url FROM docs)").fetchone()[0]
            require(rows == urls == expected, f"rows={rows}, urls={urls}, expected={expected}")
            books, frames = db.execute("SELECT COUNT(*), SUM(length(data)) FROM atlas_books").fetchone()
            for table in ("fts_docsize", "fts_idx", "packed_segments", "packed_blocks"):
                require(db.execute(f"SELECT 1 FROM {table} LIMIT 1").fetchone() is None, table)
            require(0 < books <= rows and frames > 0, "missing searchable source")
            return dict(rows=rows, unique_urls=urls, books=books, book_payload_bytes=frames,
                        duplicate_postings=0)

    def serve():
        return RUNTIME["server"]([*base, "--balanced"], "serve", "--query-cache-mib", "0")

    def publish(total, get=None, compact=False, bulk=False):
        flags = ["--compact-atlas"] if compact else []
        cmd = [*base, "--snapshot-timeout", "4m", "--snapshot-workers", str(workers),
               *flags, "atlas", "refresh"]
        start = time.monotonic()
        samples = []
        fallback = 0
        if get is None:
            report, elapsed = call(cmd)
        else:
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, env=ENV)
            try:
                while proc.poll() is None:
                    require(time.monotonic()-start < 1800, "publication stalled")
                    # An in-flight query can outlive a file during compaction.
                    _, ms, atlas = search(get, "steadycompass", [0], allow_fallback=True)
                    samples.append(ms)
                    fallback += int(not atlas)
                    try:
                        proc.wait(timeout=0.15 if bulk else 0.025)
                    except subprocess.TimeoutExpired:
                        pass
                elapsed = time.monotonic()-start
                output = proc.communicate(timeout=10)[0]
                require(proc.returncode == 0, f"publisher exited with {proc.returncode}")
                report = json.loads(output)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=10)
                proc.stdout.close()
        require(report["documents"] == total, report)
        row = dict(refresh_s=elapsed, publication=report)
        if get is not None:
            row["reader"] = ready(get, total)
            row["refresh_and_swap_s"] = time.monotonic()-start
            row["http_during_refresh"] = profile(samples) if samples else dict(n=0)
            row["fallback_requests"] = fallback
            search(get, "steadycompass", [0])
        return row

    def record(label, data):
        result["updates"][label] = data
        emit(label, data)

    # Publish one prefix so live queries can be checked while the rest builds.
    prefix = 1_048_576 if pages >= SCALE else 4096
    marks = {**SEEN, pages-1: "fringestone"}
    result["input"].append(ingest(range(prefix), marks, initial=True))
    result["prefix"] = publish(prefix)
    require(result["prefix"]["publication"]["compiled_documents"] == prefix, "incomplete prefix")
    emit("PREFIX18", result["prefix"])
    for first in range(prefix, pages, 1_000_000):
        stop = min(first+1_000_000, pages)
        chunk = ingest(range(first, stop), marks)
        result["input"].append(chunk)
        emit("INGEST18", dict(total=stop, **chunk))
    result["initial_count"] = census(pages)
    with serve() as get:
        RUNTIME["wait_until"](get, lambda r: r["atlas_reader"]["documents"] == prefix,
                              "prefix reader", seconds=180)
        search(get, "steadycompass", [0])
        initial = publish(pages, get, bulk=True)
        require(initial["publication"]["compiled_documents"] == pages-prefix, initial)
        result["initial"] = initial
    result["initial"].update(sizes(store, pages))
    result["import_s"] = sum(row["import_s"] for row in result["input"])
    result["publication_s"] = result["prefix"]["refresh_s"] + initial["refresh_s"]
    result["import_and_publish_s"] = result["import_s"] + result["publication_s"]
    emit("INITIAL18", result["initial"])

    total = pages
    start = time.monotonic()
    with serve() as get:
        reader = ready(get, total)
        if pages >= SCALE:
            require(reader["disk"], "expected disk reader for ten million pages")
        result["load_and_listen_s"] = time.monotonic()-start
        result["queries"] = probes(get, pages)
        emit("WARM18", result["queries"]["warm_http"])
        idle = publish(total)
        require(idle["publication"]["compiled_documents"] == idle["publication"]["rebuilt_buckets"] == 0, idle)
        result["idle"] = idle
        for n, marker, _ in CHANGES:
            row = ingest(range(total, total+n), {total+n-1: marker})
            total += n
            row.update(publish(total, get))
            search(get, marker, [total-1])
            record(f"append_{n}", row)

        report, duration = call([*base, "remove", url(3)])
        require(report["removed"], report)
        total -= 1
        record("remove", dict(remove_s=duration, **publish(total, get)))
        search(get, "willowmaple", [4])
        # Consolidate only the fragmented prefix and tail before the scattered
        # recrawls. Compare result identity on both sides of the merge.
        before = search(get, "astronomy")[0]
        compact = publish(total, get, compact=True)
        require(compact["publication"]["compacted_buckets"] > 0, compact)
        require(search(get, "astronomy")[0] == before, "compaction changed ranking")
        record("compact", compact)
        rng = random.Random(180)
        scattered = rng.sample(range(5, pages-1), 11000)
        for n, _, marker in CHANGES:
            ids = [1] if n == 1 else scattered[:n]
            if n > 1:
                del scattered[:n]
            row = ingest(ids, {ids[-1]: marker}, edited=True)
            row.update(publish(total, get))
            search(get, marker, [ids[-1]])
            search(get, "fernquartz", [2])
            row["marker_id"] = ids[-1]
            record(f"replace_{n}", row)
        require(get("/health")["ok"], "service health failure")
        final_top = search(get, "astronomy")[0]

    # Exiting the harness kills the server without a graceful shutdown.
    with serve() as get:
        result["reopened"] = ready(get, total)
        require(search(get, "astronomy")[0] == final_top, "restart changed ranking")
        for n, _, marker in CHANGES:
            search(get, marker, [result["updates"][f"replace_{n}"]["marker_id"]])
        search(get, "willowmaple", [4])
        search(get, "fernquartz", [2])
    require(sum(s["http_during_refresh"]["n"] for s in result["updates"].values()) > 0,
            "no concurrent update probes")
    result["final"] = dict(**census(total), **sizes(store, total))
    result["ten_million_verified"] = result["initial_count"]["unique_urls"] >= SCALE
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--pages", type=int, default=SCALE)
    parser.add_argument("--workers", type=int, default=3)
    parser.add_argument("--output", type=Path, required=True)
    opt = parser.parse_args()
    require(opt.pages >= 16384 and 1 <= opt.workers <= 16, "minimum 16,384 pages and 1–16 workers")
    with tempfile.TemporaryDirectory(prefix="sift-scale-") as directory:
        report = measure(opt.binary.resolve(strict=True), opt.pages, opt.workers, Path(directory))
    opt.output.write_text(json.dumps(report, indent=2, allow_nan=False)+"\n", encoding="utf-8")
    emit("SCALE18", dict(pages=report["pages"], verified=report["ten_million_verified"],
                         import_and_publish_s=report["import_and_publish_s"], final=report["final"]))
