"""Linux collector integration test for pinned WAL, checkpoint and resumed publication.

    python3 -I tests/wal21.py ./target/release/sift

The external importer deliberately has no WAL threshold. Only the background
collector is constrained. All inputs are generated locally. A separate read-only
HTTP process observes the collector and runs searches throughout the pause.
"""
import argparse
from contextlib import closing, ExitStack
from hashlib import sha256
import json
from pathlib import Path
import random
import runpy
import sqlite3
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
live = runpy.run_path(str(HERE / "live17.py"))
runtime = live["runtime"]
capture = runpy.run_path(str(HERE / "ram_bootstrap.py"))["capture"]
LIMIT = 512 * 1024
COUNT = 512
ORIGIN = "https://example.test/"


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def exercise(binary, store, *, exact=False):
    base = [binary, "--dir", store, "--balanced", "--snapshot-swap", "--ram-mib", "256"]
    if exact:
        base.append("--exact-phrases")
    options = ["--collector-only", "--no-crawl", "--no-seed", "--max-wal-bytes", str(LIMIT),
               "--snapshot-interval", "1s", "--rank-interval-secs", "0", "--maintenance-interval-secs", "0"]
    database = store / "sift.sqlite3"
    journal = database.with_name("sift.sqlite3-wal")

    def wal():
        try:
            return journal.stat().st_size
        except FileNotFoundError:
            return 0

    def put(stream, first=False):
        command = [*base, *(["--ram-bootstrap", "--max-storage", "128MiB"] if first else []),
                   "--staged", "import", "-", "--format", "wet"]
        result = subprocess.run(command, input=stream, capture_output=True,
                                env=runtime["ENV"], timeout=45)
        require(not result.returncode, result.stderr)
        row = json.loads(result.stdout)
        require(row["stop"] == "complete" and not row["full"], row)
        return row

    def hits(term):
        reply = get("/api/search?lexical=true&q=" + term)
        require(reply["engine"] == "atlas-balanced", reply)
        return [r["url"] for r in reply["results"]]

    def wait(label, predicate, timeout=20):
        end = time.monotonic() + timeout
        while True:
            require(collector.poll() is None, ("collector exited", collector.returncode))
            stats = get()
            if predicate(stats):
                return stats
            if time.monotonic() >= end:
                status = stats.get("runtime") or {}
                raise AssertionError((label, wal(), status.get("integrity"),
                                      status.get("write_pacing"), stats.get("atlas")))
            time.sleep(.1)

    require(put(capture("old", "Field notes\nCorundum deposits"), first=True)["indexed"] == 1,
            "initial import failed")
    rng = random.Random(2101)
    words = "survey river station samples bridge mineral archive research coast flora mountain".split()
    captures = b"".join(capture(str(i), f"River survey {i}\n" +
                                ("selenographic " if i == 0 else "") +
                                " ".join(rng.choices(words, k=320))) for i in range(COUNT))
    result = dict(binary_sha256=sha256(binary.read_bytes()).hexdigest(), wal_pause_bytes=LIMIT)
    collector = subprocess.Popen([*base, *options], env=runtime["ENV"], stdout=subprocess.DEVNULL)
    try:
        with runtime["server"](base, "--emergency-read-only", "--query-cache-mib", "0") as get:
            initial = wait("initial publication", lambda s: (s.get("runtime") or {}).get("running")
                           and s["atlas_reader"]["documents"] == 1)
            first = initial["atlas"]["publication"]
            require(wal() < LIMIT and hits("corundum") == [ORIGIN + "old"], "unhealthy initial state")
            with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True,
                                         isolation_level=None)) as pin:
                require(pin.execute("PRAGMA journal_mode").fetchone()[0] == "wal", "WAL required")
                pin.execute("BEGIN")
                require(pin.execute("SELECT COUNT(*) FROM docs").fetchone()[0] == 0, "dirty draft")
                # Serialize only the initial write. Release the publisher
                # immediately at the threshold, before waiting for a heartbeat.
                # A reader pin alone must hold the automatic publisher back.
                with ExitStack() as locks:
                    def acquire():
                        try:
                            locks.enter_context(live["hold_publisher"](store))
                            return True
                        except (BlockingIOError, PermissionError, FileNotFoundError):
                            return False
                    runtime["wait_until"](acquire, bool, "publisher lock", 5)
                    require(put(captures)["indexed"] == COUNT, "incomplete draft")
                    result["wal_after_import"] = wal()
                    require(wal() >= LIMIT, ("insufficient WAL growth", wal()))
                unlocked = time.monotonic()

                def paused_before_publication(stats):
                    require(stats["atlas"]["publication"] == first,
                            ("published above WAL limit before watchdog pause", wal(), stats["atlas"]))
                    require(wal() >= LIMIT, "WAL truncated under pinned reader")
                    service = stats["runtime"]
                    return service["integrity"].get("wal_paused") and service["write_pacing"]["paused"]

                paused = wait("WAL pause", paused_before_publication, 12)
                result["pause_after_unlock_s"] = round(time.monotonic() - unlocked, 3)
                require(paused["atlas"]["pending_ranges"], "missing queued publication")
                require(pin.execute("SELECT COUNT(*) FROM docs").fetchone()[0] == 0, "reader moved")
                require(paused["documents"] == COUNT + 1, "writer not visible to fresh readers")
                peak = wal()
                # More than two complete 1 s retry intervals after unlocking.
                for _ in range(12):
                    require(hits("corundum") == [ORIGIN + "old"], "lost existing hit")
                    require(hits("selenographic") == [], "premature publication")
                    require(get()["atlas"]["publication"] == first and wal() >= LIMIT, "lost pause")
                    peak = max(peak, wal())
                    time.sleep(.2)
                result.update(peak_pinned_bytes=peak, paused_searches=24, pending=COUNT)
                pin.execute("ROLLBACK")
            # No manual checkpoint or refresh here. Only the collector can
            # reclaim the pinned log and finish the acknowledged pending work.
            start = time.monotonic()
            wait("automatic WAL truncation", lambda s: wal() < LIMIT)
            result.update(checkpoint_seconds=round(time.monotonic() - start, 3),
                          wal_after_checkpoint=wal())
            resumed = wait("automatic publication after reader release",
                           lambda s: not s["runtime"]["write_pacing"]["paused"]
                           and not s["runtime"]["integrity"]["wal_paused"]
                           and s["atlas"]["publication"] > first and not s["atlas"]["pending_ranges"]
                           and s["atlas_reader"]["documents"] == COUNT + 1, 36)
            require(hits("selenographic") == [ORIGIN + "0"], "acknowledged addition missing")
            result["publish_after_release_s"] = round(time.monotonic() - start, 3)
            require(put(capture("end", "Final report\nTurquoise observation"))["indexed"] == 1,
                    "subsequent edit failed")
            last = wait("next publication", lambda s: s["atlas_reader"]["documents"] == COUNT + 2
                        and s["atlas"]["publication"] > resumed["atlas"]["publication"])
            require(hits("turquoise") == [ORIGIN + "end"], "subsequent edit missing")
            result["generations"] = [s["atlas"]["publication"] for s in (initial, resumed, last)]
            require(runtime["call"](base, "stop")["stop_requested"], "stop refused")
            require(collector.wait(timeout=15) == 0, "collector shutdown failed")
    finally:
        if collector.poll() is None:
            collector.kill()
        collector.wait(timeout=10)
    checked = runtime["call"](base, "check")
    require(checked["integrity"] == "ok" and checked["draft_documents"] == COUNT + 2, checked)
    return dict(result, integrity="ok", documents=checked["draft_documents"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    require(sys.platform == "linux", "run this test on Linux")
    with tempfile.TemporaryDirectory(prefix="sift-wal21-") as work:
        print(json.dumps(exercise(args.binary.resolve(strict=True), Path(work).resolve() / "store")))
