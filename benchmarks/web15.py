"""One pinned Common Crawl WET object, six streaming builds and two controls.

Linux, Python 3.11+, GNU time. Concurrent import wall times include network
and pipe stalls. They cannot establish independent ingestion throughput.
Only aggregate results and hashes leave the temporary directory.
"""
import argparse
from contextlib import ExitStack
from hashlib import sha256
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parent))
import web13 as old
from web13 import (DEPTHS, DOCS_SHA256, ENV, EXPECTED, EXTRA, QUERIES, compare,
                   overlap, probes, rankings, survival)
from web14 import MORE, strict_probe

WEB = runpy.run_path(str(Path(__file__).with_name("web.py")))
IMPACT = ("--impact", "--target-page-bytes", "256", "--premium-percent", "0")
PLANS = {
    "full": ((), {}),
    "verbatim": ((), {}),
    "standard": ((*IMPACT, "--terms", "8192"), {}),
    "lean": ((*IMPACT, "--terms", "8192", "--field-terms", "64",
              "--supplement-bytes", "7700000", "--phrase-bytes", "720000",
              "--evidence-bytes", "900000"), {"SIFT_IMPACT_POSTINGS_BYTES": "32"}),
    "micro": ((*IMPACT, "--terms", "4096", "--global-vocab", "--field-terms", "64",
                "--phrase-bytes", "700000", "--evidence-bytes", "0", "--vacuum"),
               {"SIFT_IMPACT_POSTINGS_BYTES": "32"}),
    "deep": ((*IMPACT, "--terms", "8192", "--tail-terms", "57343", "--field-terms", "2048",
               "--supplement-bytes", "32000000", "--phrase-bytes", "3200000",
               "--evidence-bytes", "8000000", "--deep-evidence", "--vacuum"),
              {"SIFT_IMPACT_POSTINGS_BYTES": "32"}),
    "layered": ((*IMPACT, "--terms", "8192", "--tail-terms", "57343", "--field-terms", "2048",
                  "--supplement-bytes", "36000000", "--phrase-bytes", "3200000",
                  "--evidence-bytes", "10000000", "--deep-evidence", "--layered-evidence",
                  "--script-tail", "131072", "--vacuum"), {"SIFT_IMPACT_POSTINGS_BYTES": "32"}),
    "wide": ((*IMPACT, "--terms", "16384", "--supplement-bytes", "23000000",
              "--phrase-bytes", "1600000", "--evidence-bytes", "5500000"), {}),
}
ACTIVE = {"SIFT_CHAMPIONS": "1", "SIFT_PROOFS": "1"}
TIMER = ["/usr/bin/time", "-f", "%e %U %S %M %O", "-o"]


def require(ok, why):
    if not ok:
        raise RuntimeError(why)


def emit(label, data):
    print(label, json.dumps(data, allow_nan=False, separators=(",", ":")), flush=True)


def usage(path):
    wall, user, system, rss, blocks = path.read_text().split()
    return dict(wall_s=float(wall), cpu_s=float(user)+float(system),
                peak_rss_kib=int(rss), output_blocks=int(blocks),
                kernel_write_bytes=512*int(blocks))


def stream(launchers, stores, limit, env, *, import_options):
    # Use web.py's exact archive and backoff. Close every stdin before waiting
    # so all compilers are free to finish. A report may exceed the capacity
    # of a pipe, so each process writes only its JSON summary to a file.
    with ExitStack() as stack:
        jobs = []
        conn, response = WEB["open_object"]()
        stack.callback(conn.close)
        stack.callback(response.close)
        remaining = int(response.getheader("Content-Length", "0"))
        require(0 < remaining <= WEB["BUDGET"], "unexpected WET size")
        for launcher, store, flags in zip(launchers, stores, import_options, strict=True):
            action = "compile" if flags else "import"
            out = stack.enter_context((store.parent/f"result-{store.name}.json").open("w+b"))
            cmd = [*TIMER, store.parent/f"io-{store.name}", launcher, "--dir", store,
                   action, "-", "--format", "wet", "--tier", "auto", "--limit", str(limit), *flags]
            proc = stack.enter_context(subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=out,
                                                        env=env | {"LC_ALL": "C"}))
            jobs.append((store.name, proc, out))
        while remaining:
            block = response.read(min(65536, remaining))
            if not block:
                raise EOFError("short Common Crawl response")
            remaining -= len(block)
            for name, proc, _ in jobs:
                try:
                    proc.stdin.write(block)
                except BrokenPipeError as error:
                    raise RuntimeError(f"{name} stopped before the end of the archive") from error
        response.close()
        for _, proc, _ in jobs:
            proc.stdin.close()
        reports = []
        for name, proc, out in jobs:
            try:
                status = proc.wait(timeout=900)
            except subprocess.TimeoutExpired:
                proc.kill()
                raise
            require(status == 0, f"{name} importer returned {status}")
            out.seek(0)
            report = json.load(out)
            report["sources"] = [WEB["OBJECT"]]
            require(report["stop"] == "complete", f"{name} did not consume all records")
            if name not in ("full", "verbatim"):
                compiler = report.get("compiler")
                require(isinstance(compiler, dict) and compiler["documents"] == report["indexed"]
                        and compiler["payload_bytes"] <= compiler["budget_bytes"]
                        and compiler["reference_store"] is False, f"{name} invalid compiler report")
            reports.append(report)
            emit("BUILD15", {"name": name, "indexed": report["indexed"],
                             "usage": usage(stores[0].parent/f"io-{name}")})
        return reports


def ingest(root, binary, stores):
    # Retain historical launcher behavior (including --staged, --tier full
    # for the verbatim control), exact record counts and residual-file checks.
    plans, previous = old.PLANS, old.shared["stream"]
    try:
        old.PLANS, old.shared["stream"] = PLANS, stream
        return old.ingest(root, binary, stores)
    finally:
        old.PLANS, old.shared["stream"] = plans, previous


def build_metrics(root, binary, store):
    name = store.name
    report = json.loads((root/f"result-{name}.json").read_bytes())
    build = usage(root/f"io-{name}")
    if name in ("full", "verbatim"):
        timer = root/f"pack-{name}"
        subprocess.run([*TIMER, timer, binary, "--dir", store, "pack"], check=True,
                       stdout=subprocess.DEVNULL, env=ENV | {"LC_ALL": "C"}, timeout=600)
        pack = usage(timer)
        for key in build:
            build[key] = max(build[key], pack[key]) if key == "peak_rss_kib" else build[key]+pack[key]
    return report.get("compiler"), build


def measure(binary, store, hits, extra, strict, more):
    name = store.name
    compiled = name not in ("full", "verbatim")
    compiler, build = build_metrics(store.parent, binary, store)
    env = ENV | ACTIVE if compiled else ENV

    def call(*args, settings=None):
        data = subprocess.check_output([binary, "--dir", store, *args], timeout=600,
                                       env=env if settings is None else settings)
        return json.loads(data)

    require(call("check")["integrity"] == "ok", f"failed integrity for {name}")
    info = compare["inspect"](store, call("stats"))
    require(info["docs_sha256"] == DOCS_SHA256 and info["documents"] == EXPECTED["indexed"]
            and not info["index"]["pending_documents"], f"corpus or pack drift in {name}")
    row = {k: info[k] for k in ("documents", "index_bytes", "used_bytes", "bytes_per_document",
                                 "file_bytes", "directory_bytes", "docs_sha256")}
    current = hits[name] = rankings(call)
    full = hits["full"]
    require(all(len(set(top)) == 10 for top in full["lexical"]), "incomplete reference top ten")
    row.update(flags=PLANS[name][0], writer_env=PLANS[name][1], compiler=compiler, build=build,
               probe_overlap=probes(call, extra), strict_probe=strict_probe(call, strict),
               overlap={k: overlap(full[k], v) for k, v in current.items()},
               **survival(call, full["lexical"], current["lexical"]))
    row["strict_shared"] = [len(set(a) & set(b)) for a, b in
                            zip(full["strict"], current["strict"], strict=True)]
    row["new_queries"] = {}
    for family, qs in MORE.items():
        top = [[h["url"] for h in call("search", q, "--lexical")["results"]] for q in qs]
        row["new_queries"][family] = overlap(more.setdefault(family, top), top)
    if compiled:
        # A compiler run is never repeated with the queries supplied.
        # Disabling the ranking supplement also disables reference passages.
        plain = rankings(lambda *args: call(*args, settings=ENV))
        off = rankings(lambda *args: call(*args, settings=ENV | {"SIFT_CHAMPIONS": "0",
                                                                "SIFT_PROOFS": "1"}))
        require(off == plain, f"opt-out changed results for {name}")
        row["opt_out"] = {k: overlap(full[k], v) for k, v in plain.items()}
    return row


def tensor_trial(root, binary, stores):
    guard = subprocess.run([binary, "--dir", root/"guard", "tensor", "build", stores["full"],
                            "--factor-trial"], env=ENV, capture_output=True, timeout=300)
    require(guard.returncode and b"incomplete source text" in guard.stderr,
            "tensor must reject a source missing complete bodies")
    parts = []
    count, size = EXPECTED["indexed"], 4096
    for start in range(0, count, size):
        path = root/f"tensor-{start}"
        timer = root/f"tensor-usage-{start}"
        args = [binary, "--dir", path, "tensor"]
        part = json.loads(subprocess.check_output(
            [*TIMER, timer, *args, "build", stores["verbatim"], "--source-offset", str(start),
             "--source-count", str(size), "--steps", "1800", "--bits", "255", "--factor-trial"],
            env=ENV | {"LC_ALL": "C"}, timeout=900))
        require(part["verified_bodies"] == min(size, count-start), "tensor row count mismatch")
        actual = (path/"tensor.sft").stat().st_size
        require(actual == part["bytes"] == min(part["factor_trial_bytes"], part["legacy_bytes"])
                and part["factor_selected"] == (part["factor_trial_bytes"] < part["legacy_bytes"])
                and part["factor_saved_bytes"] == part["legacy_bytes"]-actual,
                "tensor candidate selection or serialized byte count mismatch")
        check = json.loads(subprocess.check_output([*args, "check"], env=ENV, timeout=600))
        require(check["integrity"] == "ok" and check["snapshot"] == part["snapshot"],
                "reopened tensor snapshot differs")
        part.update(source_offset=start, build=usage(timer))
        parts.append(part)
        emit("PART15", part)
    totals = {k: sum(p[k] for p in parts) for k in
              ("bytes", "legacy_bytes", "factor_trial_bytes", "factor_saved_bytes", "verified_bodies")}
    return dict(parts=parts, **totals, bytes_per_document=totals["bytes"]/count,
                resident_score_bytes=sum(p["snapshot"]["resident_score_bytes"] for p in parts))


def trial(root, binary):
    stores = {name: root/name for name in PLANS}
    archive, seconds = ingest(root, binary, stores)
    runs, hits, extra, strict, more = {}, {}, {}, {}, {}
    for name, store in stores.items():
        row = runs[name] = measure(binary, store, hits, extra, strict, more)
        emit("ROW15", {"name": name, **row})
    tensor = tensor_trial(root, binary, stores)
    return dict(archive=archive, fanout_seconds=seconds, ingest=EXPECTED, docs_sha256=DOCS_SHA256,
                binary_sha256=sha256(binary.read_bytes()).hexdigest(), queries=QUERIES,
                probes=EXTRA, new_queries=MORE, depths=DEPTHS, runs=runs, tensor=tensor)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    with TemporaryDirectory() as tmp:
        report = trial(Path(tmp).resolve(), args.binary.resolve(strict=True))
    emit("WET15", dict(cpu=cpu, **report))


if __name__ == "__main__":
    main()
