"""Compare host writes across two SIFT builds on identical generated input.

Linux only. Pin a single CPU. Each CLI command is a separate process, including
database open and close, so its I/O includes journal, checkpoint and main-file
traffic. The fixture generator, parity queries and validation probes are outside
the counters. Linux process accounting does not measure SSD NAND writes, firmware
write amplification, device longevity, or writes from other processes.
"""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import runpy
import sqlite3
import subprocess
import sys
import tempfile
import time


DOCUMENTS = 10000
STRIDE = 20
LABELS = ("baseline", "candidate")


def emit(label, **fields):
    print(label, json.dumps(fields, sort_keys=True), flush=True)


def fixtures(root):
    """10,000 linked pages, a byte-identical replay and 500 changed captures."""
    generator = Path(__file__).resolve().parents[1] / "tools" / "benchmark.py"
    docs = list(runpy.run_path(str(generator))["documents"](DOCUMENTS))
    source, changes = root / "initial.jsonl", root / "changed.jsonl"
    with source.open("w", encoding="utf8", newline="\n") as initial, \
            changes.open("w", encoding="utf8", newline="\n") as revised:
        for i, doc in enumerate(docs):
            # A ring guarantees at least one resolved edge per source. The
            # second edge goes to a small set of popular targets.
            doc["links"] = [docs[(i + 1) % DOCUMENTS]["url"], docs[i % 83]["url"]]
            print(json.dumps(doc, separators=(",", ":")), file=initial)
            if i % STRIDE == 0:
                doc["text"] += " revisionsignal"
                doc["timestamp"] += 86400
                print(json.dumps(doc, separators=(",", ":")), file=revised)
    return source, changes


def io_run(command, env):
    """Collect /proc accounting after process exit, before reaping the PID."""
    with subprocess.Popen(command, env=env, stdout=subprocess.PIPE) as child:
        # Drain the single JSON reply first so a full pipe cannot block exit.
        output = child.stdout.read()
        os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOWAIT)
        counters = {}
        try:
            for line in Path(f"/proc/{child.pid}/io").read_text().splitlines():
                key, value = line.split(":")
                counters[key] = int(value)
        except OSError:
            # Some sandboxed runners hide /proc. Linux charges ru_oublock
            # in 512-byte units. It is also available on normal runners.
            pass
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        if child.returncode:
            raise subprocess.CalledProcessError(child.returncode, command, output)
    return json.loads(output), {
        "write_bytes": counters.get("write_bytes", usage.ru_oublock * 512),
        "cancelled_write_bytes": counters.get("cancelled_write_bytes"),
        "wchar": counters.get("wchar"),
        "write_syscalls": counters.get("syscw"),
        "oublock_bytes": usage.ru_oublock * 512,
        "max_rss_kib": usage.ru_maxrss,
        "accounting": "proc" if "write_bytes" in counters else "wait4",
    }


def snapshot(store):
    path = (store / "sift.sqlite3").as_uri() + "?mode=ro"
    digest = hashlib.sha256()
    scores = []
    with closing(sqlite3.connect(path, uri=True)) as db:
        for idx, url, body_hash, stamp, rank in db.execute(
                "SELECT d.id,d.url,hex(d.digest),d.timestamp,r.pagerank "
                "FROM docs d JOIN ranks r ON r.id=d.id ORDER BY d.id"):
            digest.update(json.dumps([idx, url, body_hash, stamp]).encode() + b"\n")
            scores.append(rank)
    if len(scores) != DOCUMENTS:
        raise AssertionError("incorrect live document or graph count")
    return digest.hexdigest(), scores


def exercise(label, binary, store, source, changes, env):
    base = [binary, "--dir", store]
    if label == "candidate":
        base.extend(["--ram-mb", "1024"])

    def probe(*args):
        return json.loads(subprocess.check_output([*base, *args], env=env))

    ledger = {}

    def measure(phase, *args):
        start = time.monotonic()
        result, usage = io_run([*base, *args], env)
        elapsed = time.monotonic() - start
        stats = probe("stats")
        if stats["documents"] != DOCUMENTS:
            raise AssertionError(f"document count changed at {phase}")
        ledger[phase] = usage["write_bytes"]
        details = {k: result[k] for k in ("indexed", "updated", "edges", "scratch",
                   "rewrites", "sealed") if k in result}
        emit("WEAR", build=label, phase=phase, seconds=elapsed,
             live_bytes=stats["database_used_bytes"], allocated_bytes=stats["bytes"],
             **usage, **details)
        return result

    if measure("ingest", "import", source)["indexed"] != DOCUMENTS:
        raise AssertionError("initial fixture failed")
    first = measure("pack", "pack")
    if first["after"]["pending_documents"] != 0:
        raise AssertionError("failed to seal all input")
    identity = snapshot(store)
    second = measure("repeat_pack", "pack")
    if second["sealed"] or second["rewrites"]:
        raise AssertionError("repeated pack rewrote an already consolidated segment")
    replay = measure("identical", "import", source)
    if replay["submitted"] != DOCUMENTS or replay["indexed"] or snapshot(store) != identity:
        raise AssertionError("unchanged replay replaced stored documents")
    for n in range(5):
        measure(f"maintain_{n + 1}", "maintain")
    if snapshot(store) != identity:
        raise AssertionError("maintenance changed the corpus")
    rank = measure("rank", "rank")
    if rank["edges"] < DOCUMENTS:
        raise AssertionError("fixture lost expected PageRank edges")
    ranked = snapshot(store)
    again = measure("repeat_rank", "rank")
    if snapshot(store) != ranked or again.get("updated", 0):
        raise AssertionError("unchanged graph republished scores")
    revision = measure("change_5pct", "import", changes)
    if revision["updated"] != DOCUMENTS // STRIDE:
        raise AssertionError("missing changed captures")
    measure("repack_changes", "pack")
    if probe("check")["integrity"] != "ok":
        raise AssertionError("store integrity check failed")
    if probe("search", "revisionsignal", "--lexical")["candidates"] != DOCUMENTS // STRIDE:
        raise AssertionError("changed text was not searchable")
    final = snapshot(store)
    if final[0] == identity[0]:
        raise AssertionError("expected document replacements")
    live = probe("stats")["database_used_bytes"]
    total = sum(ledger.values())
    emit("WEAR_TOTAL", build=label, documents=DOCUMENTS, write_bytes=total,
         live_bytes=live, writes_per_live_byte=total / live, final_sha256=final[0],
         writes_per_original_document=total / DOCUMENTS)
    return ledger, final, ranked


def main():
    if not sys.platform.startswith("linux"):
        raise SystemExit("Linux process accounting is required")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    binaries = [p.resolve(strict=True) for p in (args.baseline, args.candidate)]
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    versions = [subprocess.check_output([p, "--version"], env=env, text=True).strip()
                for p in binaries]
    with tempfile.TemporaryDirectory(prefix="sift-writes-") as temp:
        root = Path(temp).resolve()
        source, changes = fixtures(root)
        emit("WEAR_INPUT", versions=versions, logical_cpu=cpu, source_bytes=source.stat().st_size,
             update_bytes=changes.stat().st_size, documents=DOCUMENTS, updates=DOCUMENTS // STRIDE)
        old, new = [exercise(label, binary, root / label, source, changes, env)
                    for label, binary in zip(LABELS, binaries)]
        for (sha_a, pr_a), (sha_b, pr_b) in zip(old[1:], new[1:]):
            if sha_a != sha_b or max(abs(a - b) for a, b in zip(pr_a, pr_b)) > 1e-10:
                raise AssertionError("document or graph divergence")
        a, b = map(lambda data: sum(data[0].values()), (old, new))
        if not a or not b:
            raise AssertionError("missing kernel write accounting, use a disk-backed temporary volume")
        emit("WEAR_DELTA", baseline_bytes=a, candidate_bytes=b,
             savings_pct=100 * (1 - b / a), identical_corpus=True,
             phase_bytes_saved={k: old[0][k] - new[0][k] for k in old[0]})
        if b >= a:
            raise AssertionError("candidate failed to reduce total kernel-accounted writes")


if __name__ == "__main__":
    main()
