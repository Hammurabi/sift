"""Offline process-level checks for the persistent service. Run with python -I."""
import http.client
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path


HOST = "127.0.0.1"
BUDGET = 128 * 1024 * 1024
GRAPH = Path(__file__).resolve().parents[1] / "docs" / "graph.jsonl"
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
BACKGROUND = [
    "--no-seed", "--crawl-workers", "3", "--seed-workers", "2",
    "--rank-interval-secs", "2", "--maintenance-interval-secs", "2",
]


def free_port():
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        return sock.getsockname()[1]


def call(base, *args):
    return json.loads(subprocess.check_output([*base, *args], env=ENV, timeout=30))


def wait_until(read, ready, label, seconds=30):
    deadline = time.monotonic() + seconds
    while True:
        current = read()
        if ready(current):
            return current
        if time.monotonic() >= deadline:
            raise AssertionError(f"timed out waiting for {label}: {current}")
        time.sleep(0.15)


@contextmanager
def server(base, *options, clean_stop=False):
    port = free_port()
    command = [*base, *options, "--bind", f"{HOST}:{port}"]
    proc = subprocess.Popen(command, env=ENV)

    def get(path="/api/stats", *, post=None):
        if proc.poll() is not None:
            raise AssertionError(f"service exited early ({proc.returncode})")
        conn = http.client.HTTPConnection(HOST, port, timeout=5)
        try:
            if post is None:
                conn.request("GET", path)
            else:
                conn.request("POST", path, json.dumps(post), {"Content-Type": "application/json"})
            response = conn.getresponse()
            raw = response.read()
            assert response.status == 200, (path, response.status, raw[:400])
            return json.loads(raw)
        finally:
            conn.close()

    def healthy():
        try:
            return get("/health")["ok"]
        except OSError:
            return False

    try:
        wait_until(healthy, bool, "loopback listener")
        yield get
        if clean_stop:
            assert proc.poll() is None, "daemon exited before the stop request"
            response = call(base, "stop")
            assert response["stop_requested"] is True, response
            assert proc.wait(timeout=15) == 0, proc.returncode
            snapshot = call(base, "stats")["runtime"]
            assert snapshot["running"] is False, snapshot
    finally:
        # Force termination for the crash case, passive serve or failed tests.
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=10)


def runtime_ready(stats):
    runtime = stats.get("runtime") or {}
    return (runtime.get("running") and runtime.get("updated_at")
            and runtime["bootstrap"]["state"] == "disabled"
            and runtime["crawl"]["workers"] == 3)


def exercise(binary, root):
    base = [binary, "--dir", root / "runtime store"]
    with server(base, *BACKGROUND, "--max-storage", "128MiB") as get:
        initial = wait_until(get, runtime_ready, "background workers")
        assert initial["queue"] == initial["documents"] == 0, initial
        assert initial["budget_bytes"] == BUDGET, initial
        heartbeat = initial["runtime"]["updated_at"]

        # The second listener has a different port. Rejection must be based
        # on the store, not on a conflict over the HTTP address.
        second = subprocess.run(
            [*base, *BACKGROUND, "--bind", f"{HOST}:{free_port()}"],
            env=ENV, capture_output=True, timeout=10,
        )
        assert second.returncode != 0, second.stdout
        assert get("/health")["ok"]

        # Use the ordinary external import process while the server is live.
        # A read may see either side of the single four-document transaction.
        assert not get("/api/search?q=storage")["results"]
        writer = subprocess.Popen([*base, "import", GRAPH], env=ENV, stdout=subprocess.PIPE)
        try:
            rows = get("/api/search?q=storage")["results"]
            assert len(rows) in (0, 4), rows
            output, _ = writer.communicate(timeout=30)
            assert writer.returncode == 0, writer.returncode
            assert json.loads(output)["indexed"] == 4, output
        finally:
            if writer.poll() is None:
                writer.kill()
                writer.wait(timeout=10)

        assert len(get("/api/search?q=storage")["results"]) == 4

        def periodic_work(stats):
            run = stats["runtime"]
            return (runtime_ready(stats) and run["updated_at"] > heartbeat
                    and run["last_rank"] and run["last_maintain"])

        active = wait_until(get, periodic_work, "heartbeat, PageRank and maintenance")
        assert active["queue"] == active["runtime"]["crawl"]["jobs"] == 0, active
        # A timestamp alone cannot establish that the graph was ranked.
        wait_until(
            lambda: call(base, "inspect", "https://energy.example/storage"),
            lambda page: page["pagerank"] > 0,
            "computed authority",
        )

    # The first run was killed. A leftover lock file must not prevent recovery.
    with server(base, *BACKGROUND, clean_stop=True) as get:
        recovered = wait_until(get, runtime_ready, "restart after a forced exit")
        assert recovered["budget_bytes"] == BUDGET, recovered
        assert recovered["documents"] == 4 and recovered["queue"] == 0, recovered
        rows = get("/api/search?q=storage")["results"]
        assert len(rows) == 4 and any(row["pagerank"] > 0 for row in rows), rows

    # This time the prior service acknowledged a clean shutdown. A fresh
    # heartbeat proves the next instance did not inherit the old stop request.
    with server(base, *BACKGROUND, clean_stop=True) as get:
        restarted = wait_until(get, runtime_ready, "restart after stop")
        started = restarted["runtime"]["updated_at"]
        wait_until(get, lambda s: runtime_ready(s) and s["runtime"]["updated_at"] > started,
                   "heartbeat after a clean restart")
        assert len(get("/api/search?q=storage")["results"]) == 4
        assert get()["budget_bytes"] == BUDGET
    assert call(base, "check")["integrity"] == "ok"

    # Explicit serve must never launch autonomous collection.
    passive = [binary, "--dir", root / "serve only"]
    call(passive, "init")
    with server(passive, "serve") as get:
        for _ in range(3):
            current = get()
            assert not (current.get("runtime") or {}).get("running"), current
            assert current["documents"] == current["queue"] == 0, current
            time.sleep(0.2)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-runtime-") as temp:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(temp))
    print("Runtime checks passed: lock, heartbeat, live search, PageRank, maintenance,"
          " crash recovery, clean shutdown, restart and serve")
