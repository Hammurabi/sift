"""Compare two SIFT builds on the same data. Only --workload wet or all uses the network."""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import runpy
import sqlite3
from statistics import median
import subprocess
import tempfile
import time


QUERIES = {
    "generated": ("solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107",
                  "observation 42", "w25 site:journal5.example", "intitle:robotics"),
    "templates": ("record3181", "errata", '"marker harbor"', '"marker inland"',
                  '"tidal atlas"', "shoal* -errata", "sector18 OR sector27",
                  "intitle:coastal site:station3.example", "beacon ridge", "café"),
    "wet": ("news", "information", "travel", "computer", "contact", "design",
            '"new york"', "science OR research", "intitle:home", "data -policy"),
}
LABELS = ("baseline", "candidate")
ROUNDS = 4
ITERATIONS = 200


def templates():
    """A sliding window of shared sections, interrupted by edits and unique text."""
    sections = [
        f"Harbor survey of sector{n} follows the tidal atlas for the northern coast. "
        "At low water the field team compared each beacon with the hand drawn chart, "
        "marked the changing shoals and recorded the depth near the quay. "
        f"The sheet for station{n % 16} includes the surveyor's notes, "
        "a sketch of the ridge above the pier and the position of the eastern marker."
        for n in range(64)
    ]
    for i in range(4096):
        host = i % 16
        offset = (i * 17 + i // 64) % len(sections)
        parts = [sections[(offset + j) % len(sections)] for j in range(8)]
        if i % 7 == 0:
            parts[3] = parts[3].replace("Harbor", "Inland").replace("northern", "southern")
        if i % 97 == 0:
            parts[5] = parts[5].replace("changing shoals", "changing shoals and chart errata")
        parts.insert(i % 9, f"Local observation record{i} for the café near the dock.")
        yield {
            "url": f"https://station{host}.example/log/{i}",
            "title": f"Coastal log {i} for station {host}",
            "text": "\n\n".join(parts),
            "timestamp": 1794240000 + i,
            "quality": (i % 997) / 997,
            "lang": "en",
            "tier": ("full", "passage", "compact", "compact")[i % 4],
        }


def input_command(name, root):
    if name == "wet":
        return ()  # web.py streams one HTTP response to both binaries
    if name == "generated":
        tool = Path(__file__).resolve().parents[1] / "tools" / "benchmark.py"
        docs = runpy.run_path(str(tool))["documents"](10_000)
    else:
        docs = templates()
    fixture = root / "input.jsonl"
    with fixture.open("w", encoding="utf-8", newline="\n") as fp:
        for row in docs:
            print(json.dumps(row, separators=(",", ":")), file=fp)
    return "import", fixture


def inspect(directory, stats):
    """Count live B-tree pages, including overflow pages and implicit indexes."""
    path = directory / "sift.sqlite3"
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        pages = dict(db.execute("""
            SELECT s.tbl_name, sum(d.pgsize)
            FROM dbstat d JOIN sqlite_schema s ON s.name=d.name
            WHERE s.tbl_name GLOB 'fts_*' OR s.tbl_name GLOB 'packed_*'
            GROUP BY s.tbl_name ORDER BY s.tbl_name
        """))
        used = db.execute("""
            SELECT (page_count - freelist_count) * page_size
            FROM pragma_page_count(), pragma_freelist_count(), pragma_page_size()
        """).fetchone()[0]
        identity = hashlib.sha256()
        count = 0
        for row in db.execute("SELECT id,url,hex(digest) FROM docs ORDER BY id"):
            identity.update((json.dumps(row, separators=(",", ":")) + "\n").encode())
            count += 1
    index = stats["index"]
    if not count or count != stats["documents"] or count != index["packed_documents"] + index["pending_documents"]:
        raise AssertionError("database and live document counters disagree")
    if "packed_blocks" not in pages or used != stats["database_used_bytes"]:
        raise AssertionError("invalid database page accounting")
    return dict(documents=count, docs_sha256=identity.hexdigest(), tiers=stats["tiers"],
                index_bytes=sum(pages.values()), index_breakdown=pages, used_bytes=used,
                bytes_per_document=used / count, file_bytes=path.stat().st_size,
                directory_bytes=sum(p.stat().st_size for p in directory.rglob("*") if p.is_file()),
                index=index)


def emit(tag, **data):
    print(tag, json.dumps(data, sort_keys=True), flush=True)


def compare(name, root, binaries, env, gate=False):
    command = input_command(name, root)
    queries = QUERIES[name]
    bench = ("bench", "--iterations", str(ITERATIONS),
             *(arg for query in queries for arg in ("--query", query)))
    stores = [root / label for label in LABELS]

    def call(i, *args):
        return json.loads(subprocess.check_output(
            [binaries[i], "--dir", stores[i], *args], env=env, cwd=root))

    def results(i):
        pages = []
        for query in queries:
            page = call(i, "search", query, "--lexical", "--limit", "10")
            hits = [(r["url"], r["title"], r["snippet"]) for r in page["results"]]
            pages.append((page["candidates"], hits))
        return pages

    times = [{}, {}]
    sources = []
    if name == "wet":
        stream = runpy.run_path(str(Path(__file__).resolve().with_name("web.py")))["stream"]
        started = time.perf_counter()
        reports = stream(binaries, stores, 5000, env)
        emit("FANOUT", combined_seconds=time.perf_counter() - started)
    for i, label in enumerate(LABELS):
        start = time.perf_counter()
        source = reports[i] if name == "wet" else call(i, *command)
        if name != "wet":
            times[i]["ingest_seconds"] = time.perf_counter() - start
        if name == "wet":
            if len(source["sources"]) != 1 or source["submitted"] != 5000 or list(root.rglob("*.wet*")):
                raise AssertionError("unexpected Common Crawl input or residual archive")
            sources.append(source["sources"][0])
        elif source["indexed"] != {"generated": 10_000, "templates": 4096}[name]:
            raise AssertionError("incomplete fixture import")
        emit("INGEST", workload=name, build=label, **times[i], indexed=source["indexed"],
             archive=sources[-1] if sources else None)
    if len(set(sources)) > 1:
        raise AssertionError("Common Crawl objects differ")

    initial = None
    before_pack = None
    mismatches = []
    for phase in ("automatic", "packed"):
        rows = []
        for i, label in enumerate(LABELS):
            if phase == "packed":
                start = time.perf_counter()
                report = call(i, "pack")
                times[i].update(pack_seconds=time.perf_counter() - start, rewrites=report["rewrites"])
            if call(i, "check")["integrity"] != "ok":
                raise AssertionError(f"check failed for {label} in {phase}")
            row = inspect(stores[i], call(i, "stats"))
            if phase == "packed" and row["index"]["pending_documents"]:
                raise AssertionError("pack left pending documents")
            initial = initial or row["docs_sha256"]
            if row["docs_sha256"] != initial:
                raise AssertionError(f"document IDs, URLs or body digests changed for {label} in {phase}")
            row.update(times[i])
            rows.append(row)

        # Each subprocess warms its query list first. Reverse execution order
        # on alternate rounds to reduce bias from CPU and page-cache warming.
        samples = [[], []]
        for round_no in range(ROUNDS):
            for i in (round_no % 2, 1 - round_no % 2):
                result = call(i, *bench)
                samples[i].append({k: result[k] for k in ("queries_per_second", "p50_us", "p95_us", "p99_us")})
        for i, row in enumerate(rows):
            row.update({k: median(s[k] for s in samples[i]) for k in samples[i][0]})
            if i == 1 and phase == "packed":
                emit("LOOKUPS", workload=name, **call(i, *bench).get("bounds", {}))
            emit("MEASURE", workload=name, phase=phase, build=LABELS[i], **row)

        rankings = [results(i) for i in range(2)]
        changed = [q for q, a, b in zip(queries, *rankings) if a != b]
        if changed:
            mismatches.append((name, phase, changed))
        if before_pack is None:
            before_pack = rankings
        else:
            # Separate a version difference from any preexisting effect of
            # switching from FTS5 to sealed segments in the baseline.
            for i, label in enumerate(LABELS):
                drift = [q for q, a, b in zip(queries, before_pack[i], rankings[i]) if a != b]
                emit("CONSOLIDATION", workload=name, build=label, changed=drift)
                if i == 1 and drift:
                    mismatches.append((name, "candidate consolidation", drift))
        old, new = rows
        emit("DELTA", workload=name, phase=phase, queries=len(queries), changed=changed,
             identical_top10=sum([h[0] for h in a[1]] == [h[0] for h in b[1]]
                                 for a, b in zip(*rankings)),
             index_saving_pct=100 * (1 - new["index_bytes"] / old["index_bytes"]),
             database_saving_pct=100 * (1 - new["used_bytes"] / old["used_bytes"]),
             qps_factor=new["queries_per_second"] / old["queries_per_second"])
        if gate and name == "wet" and phase == "packed":
            checks = {
                "speedup_25pct": new["queries_per_second"] >= old["queries_per_second"] * 1.25,
                "smaller_database": new["used_bytes"] < old["used_bytes"],
                "smaller_index": new["index_bytes"] < old["index_bytes"],
                "faster_p95": new["p95_us"] < old["p95_us"],
                "faster_p99": new["p99_us"] < old["p99_us"],
            }
            emit("WEB_GATE", **checks)
            failed = [key for key, passed in checks.items() if not passed]
            if failed:
                mismatches.append((name, phase, failed))
    return mismatches


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--workload", default="offline", choices=("offline", "all", *QUERIES))
    parser.add_argument("--web-gate", action="store_true",
                        help="require 25%% more packed web QPS, smaller index and DB, and lower p95/p99")
    args = parser.parse_args()
    if args.web_gate and args.workload not in ("all", "wet"):
        parser.error("--web-gate requires --workload wet or all")
    binaries = [p.resolve(strict=True) for p in (args.baseline, args.candidate)]
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    cpu = None
    if hasattr(os, "sched_getaffinity"):
        cpu = min(os.sched_getaffinity(0))
        os.sched_setaffinity(0, {cpu})
    versions = [subprocess.check_output([p, "--version"], env=env, text=True).strip() for p in binaries]
    emit("COMPARE", versions=versions, cpu=cpu, rounds=ROUNDS, iterations=ITERATIONS,
         sqlite=sqlite3.sqlite_version)
    errors = []
    for name in QUERIES:
        if args.workload in ("all", name) or (args.workload == "offline" and name != "wet"):
            with tempfile.TemporaryDirectory(prefix="sift-compare-") as temp:
                errors.extend(compare(name, Path(temp).resolve(), binaries, env, args.web_gate))
    if errors:
        raise AssertionError(f"parity or performance checks failed on {errors}")


if __name__ == "__main__":
    main()
