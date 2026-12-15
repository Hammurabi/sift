"""Offline scale and update test for continuous Balanced.

python3 -I benchmarks/million17.py ./target/release/sift --output million17.json
Use --pages 4096 for a smoke run. Only the default or larger run can claim
million-page coverage. All database and HTTP traffic stays on this host.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import random
import runpy
import sqlite3
import subprocess
import tempfile
import time
from contextlib import closing
from urllib.parse import urlencode

RUNTIME = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tests" / "runtime.py"))
ENV = RUNTIME["ENV"]
RAM = 4096
ENGINE = "atlas-balanced"
ORIGIN = "https://scale.example.test/notes/"
TOPICS = ("astronomy botany climate design economics farming geology history "
          "islands journalism kinetics literature music navigation optics physics "
          "quantum robotics software travel urbanism volcanoes weather zoology "
          "architecture chemistry oceans education networks planets energy library").split()
WORDS = [f"word{i}" for i in range(2048)]
LANG = (("ar", "العراق بغداد"), ("fr", "rivière oiseaux"), ("zh", "上海 音乐"))
ADDS = ((1, "yellowtulip"), (1000, "redpoppy"), (10000, "purplelotus"))
PROBES = ["steadycompass", "astronomy", "networks -cobalt", "climate OR energy",
          "العراق", "fringestone", "optics cobalt", "word123", "fernquartz"]


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def emit(label, value):
    print(label, json.dumps(value, ensure_ascii=False, allow_nan=False), flush=True)


def profile(samples):
    ordered = sorted(samples)
    return dict(n=len(samples), max_ms=ordered[-1], **{
        f"p{p}_ms": ordered[math.ceil(p * len(samples) / 100) - 1] for p in (50, 95, 99)
    })


def batch(path, indices, special, seed, edited=False):
    """Generate short random pages, keeping query ground truth independent of scores."""
    rng = random.Random(seed)
    digest = hashlib.sha256()
    start = time.monotonic()
    with path.open("wb") as stream:
        for i in indices:
            topic = TOPICS[i % len(TOPICS)]
            modifier = "cobalt" if i % 7 == 0 else "granite"
            lang, native = LANG[(i // 101) % 3] if i % 101 == 0 else ("en", "")
            terms = " ".join(rng.choices(WORDS, k=33 + i % 9))
            text = f"{topic} {modifier} volume{i % 257} {native} {terms} {special.get(i, '')}"
            row = dict(url=ORIGIN + str(i), title=f"{topic.title()} field report {i % 997}",
                       text=text.strip(), lang=lang, quality=0.5 + (i % 31) / 100,
                       timestamp=1700000000 + int(edited))
            data = (json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n").encode()
            stream.write(data)
            digest.update(data)
    return dict(records=len(indices), sha256=digest.hexdigest(), bytes=path.stat().st_size,
                generation_s=time.monotonic() - start)


def sizes(store, documents):
    files = [p for p in store.rglob("*") if p.is_file()]
    total = sum(p.stat().st_size for p in files)
    atlas = sum(p.stat().st_size for p in files if p.name == "atlas.sft")
    return dict(files=len(files), directory_bytes=total, directory_bytes_per_page=total/documents,
                snapshot_bytes=atlas, snapshot_bytes_per_page=atlas/documents)


def search(get, q):
    path = "/api/search?" + urlencode(dict(q=q, limit=10, lexical="true"))
    before = time.monotonic_ns()
    page = get(path)
    elapsed = (time.monotonic_ns() - before) / 1e6
    require(page.get("engine") == ENGINE and page.get("cached") is False,
            f"unexpected reader for {q!r}: engine={page.get('engine')} cached={page.get('cached')}")
    ids = []
    for hit in page["results"]:
        require(hit["url"].startswith(ORIGIN), "unknown result origin")
        ids.append(int(hit["url"][len(ORIGIN):]))
    require(ids and len(ids) == len(set(ids)) <= 10, f"invalid results for {q}: {ids}")
    return ids, elapsed


def verify(get, query, expected):
    ids, elapsed = search(get, query)
    require(sorted(ids) == sorted(expected), f"wrong URLs for {query}: {ids} vs {expected}")
    return elapsed


def ready(get, count):
    deadline = time.monotonic() + 180
    while True:
        stats = get()
        if (stats["atlas"]["pending_ranges"] == 0 and
                stats["atlas_reader"]["publication"] == stats["atlas"]["publication"] > 0):
            break
        require(time.monotonic() < deadline, "reader did not load all published ranges")
        time.sleep(0.005)
    require(stats["documents"] == stats["atlas_reader"]["documents"] == count,
            "reader document total differs from import")
    require(stats["budget_bytes"] == 3_000_000_000_000, "storage setting changed")
    return stats["atlas_reader"]


def probes(get, pages):
    ordered = {}
    timings = []
    for iteration in range(5):  # First pass warms each query.
        for q in PROBES:
            ids, ms = search(get, q)
            if iteration:
                timings.append(ms)
            if q in ordered:
                require(ids == ordered[q], f"unstable ranking for {q}")
                continue
            ordered[q] = ids
            exact = {"steadycompass": [0], "fringestone": [pages - 1], "fernquartz": [1, 2]}
            if q in exact:
                require(sorted(ids) == exact[q], f"missing rare results for {q}")
                continue
            require(len(ids) == 10, f"short result list for {q}")
            for i in ids:
                topic = TOPICS[i % len(TOPICS)]
                valid = {"astronomy": topic == "astronomy",
                         "networks -cobalt": topic == "networks" and i % 7 != 0,
                         "climate OR energy": topic in ("climate", "energy"),
                         "العراق": i % 303 == 0,
                         "optics cobalt": topic == "optics" and i % 7 == 0,
                         "word123": True}
                require(0 <= i < pages and valid[q], f"incorrect hit {i} for {q}")
    return ordered, profile(timings)


def measure(binary, pages, workers, root):
    store = root / "collection"
    source = root / "batch.jsonl"
    base = [binary, "--dir", store]
    plan = [*base, "--ram-mib", str(RAM)]
    refresh = [*plan, "--snapshot-workers", str(workers), "--snapshot-timeout", "4m",
               "atlas", "refresh"]
    report = dict(pages=pages, ram_mib=RAM, workers=workers, revision=os.getenv("GITHUB_SHA"),
                  binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                  corpus="generated-scale-17", readers={}, updates={})

    def call(command, timeout=1500):
        before = time.monotonic()
        result = subprocess.check_output(command, env=ENV, timeout=timeout)
        return json.loads(result), time.monotonic() - before

    def ingest(indices, special, seed, edited=False, initial=False):
        data = batch(source, indices, special, seed, edited)
        flags = ["--max-storage", "3TB"] if initial else []
        if initial:
            emit("GENERATED17", data)
        result, elapsed = call([*plan, "--balanced", *flags, "import", source, "--tier", "auto",
                                "--limit", str(len(indices) + 1)])
        require(result["stop"] == "complete" and result["submitted"] == len(indices)
                and result["updated" if edited else "indexed"] == len(indices), result)
        return dict(**data, import_s=elapsed, direct_pack=result["direct_pack"])

    def publish(count, compiled, get=None):
        samples = []
        start = time.monotonic()
        if get is None:
            publication, elapsed = call(refresh)
        else:
            # One serial client with bounded rate. Prevent a reader loop from
            # monopolizing the host or starving the compiler on small runners.
            proc = subprocess.Popen(refresh, env=ENV, stdout=subprocess.PIPE)
            try:
                while proc.poll() is None:
                    require(time.monotonic() - start < 600, "publication stalled")
                    samples.append(verify(get, "steadycompass", [0]))
                    try:
                        proc.wait(timeout=0.025)
                    except subprocess.TimeoutExpired:
                        pass
                elapsed = time.monotonic() - start
                output = proc.communicate(timeout=10)[0]
                require(proc.returncode == 0, f"publisher exited with {proc.returncode}")
                publication = json.loads(output)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=10)
                proc.stdout.close()
        require(publication["documents"] == count, publication)
        require(publication["compiled_documents"] == compiled, publication)
        result = dict(refresh_s=elapsed, publication=publication)
        if get is not None:
            result["reader"] = ready(get, count)
            result["refresh_and_swap_s"] = time.monotonic() - start
            result["http_during_refresh"] = profile(samples) if samples else dict(n=0)
        return result

    report["input"] = ingest(range(pages), {0: "steadycompass", 1: "fernquartz",
        2: "fernquartz", 3: "willowmaple", 4: "willowmaple", pages-1: "fringestone"},
        seed=17, initial=True)
    emit("INGEST17", report["input"])
    report["initial"] = publish(pages, pages)
    report["initial"].update(sizes(store, pages))
    report["ingest_and_publish_s"] = report["input"]["import_s"] + report["initial"]["refresh_s"]
    emit("INITIAL17", report["initial"])
    with closing(sqlite3.connect((store/"sift.sqlite3").as_uri()+"?mode=ro", uri=True)) as db:
        require(db.execute("SELECT COUNT(*) FROM docs").fetchone()[0] == pages,
                "unexpected number of stored pages")
    report["idle"] = publish(pages, 0)
    require(report["idle"]["publication"]["rebuilt_buckets"] == 0, "unnecessary rebuild")

    def serve(ram):
        return RUNTIME["server"]([*base, "--ram-mib", str(ram), "--balanced"],
                                 "serve", "--query-cache-mib", "0")

    def probe_reader(get, ram, started):
        status = ready(get, pages)
        elapsed = time.monotonic() - started
        hits, latency = probes(get, pages)
        row = dict(status=status, load_and_listen_s=elapsed, warm_http=latency)
        report["readers"][str(ram)] = row
        emit("READER17", dict(ram_mib=ram, **row))
        return status, hits

    started = time.monotonic()
    with serve(32) as get:
        low, reference = probe_reader(get, 32, started)
        if pages >= 1_000_000:
            require(low["disk"], "small RAM plan failed to exercise disk-backed search")
    report["top_tens"] = reference
    if pages == 1_000_000:
        started = time.monotonic()
        with serve(8192) as get:
            hot, ordered = probe_reader(get, 8192, started)
            require(not hot["disk"] and ordered == reference,
                    "resident reader did not reproduce disk top tens")
    total = pages
    started = time.monotonic()
    with serve(RAM) as get:
        high, actual = probe_reader(get, RAM, started)
        require(reference == actual, "ordered top tens differ between readers")
        for stage, (n, marker) in enumerate(ADDS):
            row = ingest(range(total, total+n), {total+n-1: marker}, 100+stage)
            total += n
            row.update(publish(total, n, get))
            verify(get, marker, [total-1])
            report["updates"][f"append_{n}"] = row
            emit("APPEND17", row)

        # Guarantee one sampled old term has a remaining twin. Searching it
        # can then distinguish genuine Atlas deletion from mutable fallback.
        changed = [1] + random.Random(120).sample(range(5, pages-1), 999)
        row = ingest(changed, {1: "goldenacorn", changed[-1]: "copperlily"}, 211, edited=True)
        row.update(publish(total, 1000, get))
        verify(get, "fernquartz", [2])
        verify(get, "goldenacorn", [1])
        verify(get, "copperlily", [changed[-1]])
        report["updates"]["replace_1000"] = row
        emit("REPLACE17", row)

        removal, duration = call([*plan, "remove", ORIGIN + "3"])
        require(removal["removed"], removal)
        total -= 1
        row = dict(remove_s=duration, **publish(total, 0, get))
        verify(get, "willowmaple", [4])
        report["updates"]["remove"] = row
        emit("REMOVE17", row)

    require(sum(s["http_during_refresh"]["n"] for s in report["updates"].values()) > 0,
            "no concurrent HTTP requests ran")
    if high["disk"]:
        # Exercise the resident path explicitly on hosts where the default
        # budget chose the disk path. Compare the same post-edit generation.
        ordered = []
        for ram in (32, 8192):
            with serve(ram) as get:
                status = ready(get, total)
                require(status["disk"] == (ram == 32), "could not exercise both reader modes")
                ordered.append([search(get, q)[0] for q in PROBES])
                report.setdefault("post_update_readers", {})[str(ram)] = status
        require(ordered[0] == ordered[1], "post-update rankings differ")
    report["final"] = dict(documents=total, **sizes(store, total))
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--pages", type=int, default=1_000_000)
    parser.add_argument("--workers", type=int, default=3)
    args = parser.parse_args()
    require(args.pages >= 4096 and args.workers > 0, "use at least 4096 pages and one worker")
    with tempfile.TemporaryDirectory(prefix="sift-scale-") as directory:
        report = measure(args.binary.resolve(strict=True), args.pages, args.workers, Path(directory))
    if args.output:
        args.output.write_text(json.dumps(report, indent=2, allow_nan=False)+"\n", encoding="utf-8")
    emit("MILLION17", {k: v for k, v in report.items() if k != "top_tens"})


if __name__ == "__main__":
    main()
