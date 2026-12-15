"""Paired, offline end-to-end trials. Usage: python3 -I service.py BASELINE CANDIDATE.

Each store is built from the same deterministic input. Cold trials restart the
process, never flushing the OS page cache. The warm CLI and process-cold trials
use a single logical CPU on Linux. HTTP clients, server and importer share the
runner's available CPUs. The server response cache is disabled throughout.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, closing
import http.client
import json
import math
import os
from pathlib import Path
import runpy
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time


N, ADDED = 10_000, 4096
CLIENTS, WORKERS = 4, 4
HOST = "127.0.0.1"
QUERIES = ("solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107",
           "observation 42", "w25 site:journal5.example", "intitle:robotics")
BODIES = [json.dumps(dict(q=q, limit=10, lexical=True)) for q in QUERIES]
LABELS = ("baseline", "candidate")
ENV = {key: value for key, value in os.environ.items() if not key.startswith("SIFT_")}
clock = time.perf_counter_ns


def emit(phase, **data):
    print("SERVICE", phase, json.dumps(data, sort_keys=True), flush=True)


def call(base, *args):
    return json.loads(subprocess.check_output([*base, *args], env=ENV, timeout=120))


def signature(reply):
    return (reply["candidates"], reply["has_more"],
            [(r["id"], r["url"], r["title"], r["snippet"]) for r in reply["results"]])


def stable(base):
    return [signature(call(base, "search", q, "--lexical")) for q in QUERIES]


def summarize(intervals):
    samples = sorted((end - start) / 1000 for start, end in intervals)
    elapsed = max(end for _, end in intervals) - min(start for start, _ in intervals)
    assert samples and elapsed > 0
    return dict(requests=len(samples), qps=round(len(samples) * 1e9 / elapsed, 2),
                **{f"p{p}_us": round(samples[math.ceil(p * len(samples) / 100) - 1], 2)
                   for p in (50, 95, 99)})


def direct(bases, expected):
    pinned = os.sched_getaffinity(0) if hasattr(os, "sched_getaffinity") else None
    if pinned:
        os.sched_setaffinity(0, {min(pinned)})
    try:
        # Alternate order within pairs. Each fresh process does exactly one search.
        cold = [[], []]
        for n in range(128):
            j = n % len(QUERIES)
            for i in ((n + n // len(QUERIES)) % 2, 1 - (n + n // len(QUERIES)) % 2):
                start = clock()
                buf = subprocess.check_output([*bases[i], "search", QUERIES[j], "--lexical"],
                                              env=ENV, timeout=20)
                end = clock()
                assert signature(json.loads(buf)) == expected[j], (LABELS[i], QUERIES[j])
                cold[i].append((start, end))
        for i, times in enumerate(cold):
            summary = summarize(times)
            # The other binary ran in between. Do not charge its wall time.
            summary["qps"] = round(len(times) * 1e9 / sum(b - a for a, b in times), 2)
            emit("process_cold", build=LABELS[i], os_cache="uncontrolled",
                 scope="CLI launch to exit, including result serialization", **summary)

        benchmark = ["bench", "--iterations", "800"]
        for q in QUERIES:
            benchmark.extend(["--query", q])
        rows = [[], []]
        for run in range(4):
            for i in (run % 2, 1 - run % 2):
                rows[i].append(call(bases[i], *benchmark))
        for i, runs in enumerate(rows):
            emit("in_process_warm", build=LABELS[i], rounds=4, queries_per_round=800,
                 **{k: round(statistics.median(r[k] for r in runs), 2)
                    for k in ("queries_per_second", "p50_us", "p95_us", "p99_us")})
    finally:
        if pinned:
            os.sched_setaffinity(0, pinned)


@contextmanager
def serve(base):
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    command = [*base, "serve", "--bind", f"{HOST}:{port}",
               "--workers", str(WORKERS), "--query-cache-mib", "0"]
    proc = subprocess.Popen(command, env=ENV)
    try:
        for _ in range(200):
            assert proc.poll() is None, "server exited during startup"
            try:
                with closing(http.client.HTTPConnection(HOST, port, timeout=2)) as conn:
                    conn.request("GET", "/health")
                    reply = conn.getresponse()
                    assert reply.status == 200 and json.loads(reply.read())["ok"]
                break
            except OSError:
                time.sleep(0.05)
        else:
            raise TimeoutError("service startup")
        yield port
        assert proc.poll() is None, "server exited before shutdown"
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=10)


def workload(port, base, label, expected, extra=None):
    ready = threading.Barrier(CLIENTS + 1, timeout=30)

    def client(index):
        with closing(http.client.HTTPConnection(HOST, port, timeout=20)) as conn:
            conn.connect()
            initial = conn.sock
            timings = []
            # Prime each persistent connection before opening the timed window.
            trials = 128 if extra is None else 256
            for n in range(-len(QUERIES), trials):
                j = (index + n) % len(QUERIES)
                if n == 0:
                    ready.wait()
                start = clock()
                conn.request("POST", "/api/search", BODIES[j], {"Content-Type": "application/json"})
                response = conn.getresponse()
                data = response.read()
                end = clock()
                assert response.status == 200 and conn.sock is initial
                page = json.loads(data)
                assert page["cached"] is False and page["query"] == QUERIES[j]
                assert len(page["results"]) == min(10, page["candidates"])
                # During concurrent commits, requests can see different generations.
                # Compare ordered results only at matching, stable checkpoints.
                if extra is None or n < 0:
                    assert signature(page) == expected[j], (label, QUERIES[j])
                if n >= 0:
                    timings.append((start, end))
            return timings

    with ThreadPoolExecutor(max_workers=CLIENTS) as pool:
        futures = [pool.submit(client, i) for i in range(CLIENTS)]
        ready.wait()
        if extra is not None:
            start = clock()
            report = call(base, "import", extra)
            end = clock()
            assert report["indexed"] == ADDED, report
        intervals = [interval for f in futures for interval in f.result()]

    common = dict(build=label, clients=CLIENTS, workers=WORKERS, response_cache_mib=0)
    if extra is None:
        emit("http_stable", **common, **summarize(intervals))
    else:
        overlap = [(a, b) for a, b in intervals if start <= a and b <= end]
        assert overlap, "no completed HTTP searches overlapped the importer"
        emit("http_during_import", **common, **summarize(overlap),
             added=ADDED, import_ms=round((end - start) / 1e6, 2),
             total_http_requests=len(intervals),
             scope="requests wholly inside the concurrent import process lifetime")
        emit("http_mixed_total", **common, **summarize(intervals))


def main():
    if not __debug__:
        raise RuntimeError("run without -O so benchmark assertions are enabled")
    binaries = [Path(p).resolve(strict=True) for p in sys.argv[1:]]
    if len(binaries) != 2:
        raise SystemExit("usage: service.py BASELINE CANDIDATE")
    versions = [subprocess.check_output([p, "--version"], env=ENV, text=True).strip()
                for p in binaries]
    cpus = sorted(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else []
    quota = Path("/sys/fs/cgroup/cpu.max")
    emit("setup", versions=versions, documents=N, added=ADDED, queries=QUERIES,
         direct_cpu=cpus[0] if cpus else None, http_cpus=cpus,
         cpu_max=quota.read_text().strip() if quota.is_file() else None)
    generator = Path(__file__).resolve().parents[1] / "tools" / "benchmark.py"
    docs = iter(runpy.run_path(str(generator))["documents"](N + ADDED))
    with tempfile.TemporaryDirectory(prefix="sift-service-") as tmp:
        root = Path(tmp)
        initial, extra = root / "initial.jsonl", root / "extra.jsonl"
        for path, count in ((initial, N), (extra, ADDED)):
            with path.open("w", encoding="utf-8") as file:
                for _ in range(count):
                    row = next(docs)
                    # Uniform future capture times keep the freshness factor
                    # constant across the two binaries and all repeated calls.
                    row["timestamp"] = 4_000_000_000
                    print(json.dumps(row, separators=(",", ":")), file=file)

        bases = [[binary, "--dir", root / label] for binary, label in zip(binaries, LABELS)]
        for base in bases:
            imported = call(base, "import", initial)
            assert imported["indexed"] == N, imported
            call(base, "pack")
            assert call(base, "check")["integrity"] == "ok"
            stats = call(base, "stats")
            assert stats["documents"] == N and stats["index"]["pending_documents"] == 0
        expected = stable(bases[0])
        assert expected == stable(bases[1]), "initial ranking drift"
        # A detached 0.7 copy must work before migration, after the first
        # 0.8 write and with both generations of segments after consolidation.
        upgrade = [binaries[1], "--dir", root / "upgrade"]
        shutil.copytree(bases[0][2], upgrade[2])
        assert stable(upgrade) == expected
        assert call(upgrade, "import", extra)["indexed"] == ADDED
        mixed = stable(upgrade)
        call(upgrade, "pack")
        assert call(upgrade, "check")["integrity"] == "ok"
        assert stable(upgrade) == mixed, "upgrade consolidation drift"
        direct(bases, expected)
        after = []
        for label, base in zip(LABELS, bases):
            with serve(base) as port:
                workload(port, base, label, expected)
                workload(port, base, label, expected, extra)
            assert call(base, "check")["integrity"] == "ok"
            assert call(base, "stats")["documents"] == N + ADDED
            after.append(stable(base))
        assert after[0] == after[1] == mixed, "post-import or 0.7 migration ranking drift"
        emit("parity", ordered_top10_before=len(expected), ordered_top10_after=len(after[0]),
             fields=["candidates", "has_more", "id", "url", "title", "snippet"])


if __name__ == "__main__":
    main()
