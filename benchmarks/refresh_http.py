"""Exercise the local HTTP reader during a real incremental publication.

Use python3 -I benchmarks/refresh_http.py ./target/release/sift. This test
uses generated documents, a temporary directory, loopback and no crawler.
Each request includes a new TCP connection and full JSON decoding.
"""
import json
import math
from pathlib import Path
import random
import runpy
import subprocess
import sys
import tempfile
import time

runtime = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tests" / "runtime.py"))
server, wait_until, env = runtime["server"], runtime["wait_until"], runtime["ENV"]
ENGINE = "atlas-balanced"


def measure(binary, root):
    base = [binary, "--dir", root / "index", "--ram-mib", "1024"]
    rng = random.Random(170)
    words = [f"word{i}" for i in range(5000)]

    def call(*args):
        return json.loads(subprocess.check_output([*base, *args], env=env, timeout=120))

    def append(start, count):
        batch = root / "batch.jsonl"
        with batch.open("w", encoding="utf-8") as out:
            for i in range(start, start + count):
                body = " ".join(rng.sample(words, 150))
                if i == 5119:
                    body += " aurorapublished"
                row = dict(url=f"https://example.test/items/{i}", title=f"Report {i}",
                           text=f"stellar orbit field{i % 17} {body}", lang="en",
                           quality=0.8, timestamp=1700000000 + i)
                print(json.dumps(row), file=out)
        result = call("--balanced", "import", batch)
        assert result["indexed"] == count, result

    append(0, 4096)
    initial = call("atlas", "refresh")
    assert initial["documents"] == 4096
    with server(base, "serve", "--query-cache-mib", "0") as get:
        wait_until(lambda: get("/api/search?q=stellar"),
                   lambda p: p.get("engine") == ENGINE, "initial publication")
        append(4096, 1024)
        assert get()["atlas"]["pending_ranges"] == 1
        series = []
        start = time.monotonic()
        child = subprocess.Popen([*base, "atlas", "refresh"], env=env, stdout=subprocess.PIPE)
        try:
            while child.poll() is None:
                if time.monotonic() - start > 120:
                    raise TimeoutError("incremental publication exceeded test deadline")
                query = f"/api/search?q=field{len(series) % 17}&limit=10&lexical=true"
                before = time.monotonic_ns()
                page = get(query)
                elapsed = (time.monotonic_ns() - before) / 1e6
                assert len(page["results"]) == 10 and page.get("engine") == ENGINE
                assert page.get("cached") is False
                series.append(elapsed)
            result = json.loads(child.communicate(timeout=5)[0])
            assert child.returncode == 0 and result["rebuilt_buckets"] == 1, result
            assert result["documents"] == 5120, result
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=5)
            child.stdout.close()
        publish_s = time.monotonic() - start
        current = wait_until(get, lambda s: s["atlas_reader"]["publication"] ==
                             s["atlas"]["publication"], "reader swap")
        assert current["atlas"]["pending_ranges"] == 0
        new = get("/api/search?q=aurorapublished")
        assert new.get("engine") == ENGINE and [h["id"] for h in new["results"]] == [5120], new
        series.sort()
        assert series
        print(json.dumps(dict(documents=result["documents"], during_publish=len(series),
                              publish_s=publish_s, max_ms=series[-1],
                              **{f"p{p}_ms": series[math.ceil(len(series) * p / 100) - 1]
                                 for p in (50, 95, 99)})))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        measure(Path(sys.argv[1]).resolve(strict=True), Path(temp))
