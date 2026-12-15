"""Offline cross-process edits during a busy publisher and a one-hour interval."""
from contextlib import ExitStack
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time


directory = Path(__file__).parent
live = runpy.run_path(str(directory / "live17.py"))
runtime = live["runtime"]
capture = runpy.run_path(str(directory / "ram_bootstrap.py"))["capture"]


def exercise(binary, root):
    store = root / "batch"
    base = [binary, "--dir", store, "--balanced", "--snapshot-swap", "--ram-mib", "512"]

    def put(path, body, year=2025, bootstrap=False):
        extra = ["--ram-bootstrap"] if bootstrap else []
        raw = subprocess.check_output(
            [*base, "--staged", *extra, "import", "-", "--format", "wet"],
            input=capture(path, body, year), timeout=30, env=runtime["ENV"])
        return json.loads(raw)

    assert put("one", "Old report\nOrchid fieldwork", bootstrap=True)["indexed"] == 1
    options = ["--no-crawl", "--no-seed", "--query-cache-mib", "0", "--snapshot-interval", "1h"]
    with runtime["server"](base, *options, clean_stop=True) as get:
        def hits(term):
            page = get("/api/search?lexical=true&q=" + term)
            assert page["engine"] == "atlas-balanced", page
            return sorted(hit["url"] for hit in page["results"])

        def settled(count):
            def ready(stats):
                atlas, reader = stats["atlas"], stats["atlas_reader"]
                return (not atlas["pending_ranges"] and reader["documents"] == count
                        and reader["publication"] == atlas["publication"])
            return runtime["wait_until"](get, ready, "automatic publication", 10)["atlas_reader"]

        before = settled(1)
        first = "https://example.test/one"
        assert hits("orchid") == [first]
        # An independent publisher can delay publication, but cannot delay
        # invalidation. The two commits must survive this contention together.
        with ExitStack() as locks:
            def acquire():
                try:
                    locks.enter_context(live["hold_publisher"](store))
                except (BlockingIOError, PermissionError, FileNotFoundError):
                    return False
                return True
            runtime["wait_until"](acquire, bool, "publisher lock", 5)
            assert put("one", "New report\nLupine fieldwork", 2026)["updated"] == 1
            assert hits("orchid") == []
            assert put("two", "Another report\nLupine surveys")["indexed"] == 1
            time.sleep(.25)  # Hold through the first batch deadline.
            assert hits("lupine") == []
        after = settled(2)
        assert after["publication"] == before["publication"] + 1
        assert hits("lupine") == [first, "https://example.test/two"]
        assert runtime["call"](base, "remove", first)["removed"]
        assert hits("lupine") == ["https://example.test/two"]
        assert settled(1)["publication"] > after["publication"]
    assert runtime["call"](base, "check")["draft_documents"] == 1


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(work))
    print("Verified background batching, withdrawal visibility and shutdown.")
