"""Bounded live smoke test. Never follow links from the archive sample."""
import contextlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

engine = Path(sys.argv[1]).resolve(strict=True)
env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}


@contextlib.contextmanager
def service(root, *flags):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = "127.0.0.1:" + str(sock.getsockname()[1])
    base = [engine, "--dir", root]
    p = subprocess.Popen([*base, "--bind", addr, *flags], env=env)

    def get(path="/api/stats"):
        if p.poll() is not None:
            raise RuntimeError(f"service exited with status {p.returncode}")
        with urllib.request.urlopen("http://" + addr + path, timeout=10) as response:
            return json.load(response)

    try:
        for _ in range(100):
            try:
                if (get().get("runtime") or {}).get("running"):
                    break
            except OSError:
                pass
            time.sleep(0.1)
        else:
            raise AssertionError("service unavailable")
        yield get
        subprocess.check_call([*base, "stop"], timeout=20, env=env)
        assert p.wait(timeout=20) == 0
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
    files = [f.name for f in root.iterdir()]
    assert all(name.startswith("sift.sqlite3") or name == "engine.sift.lock"
               for name in files), files
    subprocess.check_call([*base, "check"], timeout=60, env=env)


def archive(root):
    flags = ["--no-crawl", "--seed-source", "both", "--seed-workers", "3", "--cci-urls", "8"]
    with service(root, *flags, "--cci-files", "2", "--seed-files", "1") as get:
        start = time.monotonic()
        polls = peak = 0
        previous = None
        while True:
            stats = get()
            boot = stats["runtime"]["bootstrap"]
            assert stats["runtime"]["crawl"]["jobs"] == 0
            peak = max(peak, boot["active"])
            assert boot["active"] <= 3
            polls += 1
            if previous != boot or polls % 30 == 0:
                print("Archive", boot, "indexed", stats["documents"], flush=True)
                previous = boot
            if boot["state"] == "complete":
                break
            assert time.monotonic() - start < 270, stats
            assert get("/health")["ok"]
            time.sleep(1)
        assert boot["completed"] == boot["total"] == 3
        assert 0 < boot["urls"] <= 16 and stats["queue"] > 0
        assert stats["documents"] > 0 and boot["documents"] >= stats["documents"]
        print("Automatic bootstrap", stats["documents"], "retained documents,",
              stats["queue"], "queued URLs,", polls, "polls, peak workers", peak)
    with service(root, *flags, "--cci-files", "3", "--seed-files", "2") as get:
        for _ in range(12):
            after = get()
            resumed = after["runtime"]["bootstrap"]
            if resumed["state"] == "complete":
                break
            time.sleep(1)
        assert resumed["state"] == "complete" and resumed["total"] == 3
        assert resumed["completed"] == 3 and resumed["active"] == 0
        assert after["documents"] == stats["documents"]
        assert after["queue"] == stats["queue"]
        print("Resume skipped completed objects. Only database and lock files retained.")


def live(root):
    with service(root, "--no-seed", "--crawl-workers", "2", "--max-depth", "0",
                 "--max-queue", "1", "--start-url", "https://example.org/") as get:
        for _ in range(65):
            stats = get()
            if stats["documents"] and stats["runtime"]["crawl"]["indexed"]:
                break
            time.sleep(1)
        assert stats["documents"] == 1, stats
        assert get("/api/search?q=example")["results"]
        assert stats["queue"] == 1 and stats["runtime"]["crawl"]["next_due"]
        print("Live crawl, retrieval and scheduled revisit", stats["runtime"]["crawl"])


with tempfile.TemporaryDirectory() as temp:
    {"archive": archive, "live": live}[sys.argv[2]](Path(temp) / "store")
