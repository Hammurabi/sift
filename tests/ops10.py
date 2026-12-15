"""Offline checks for restart accounting, live snapshots and emergency access."""
import json
import runpy
import subprocess
import sys
import tempfile
import threading
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


support = runpy.run_path(str(Path(__file__).with_name("runtime.py")))
call, server, wait_until = (support[k] for k in ("call", "server", "wait_until"))
QUIET = ["--no-seed", "--no-crawl", "--rank-interval-secs", "0",
         "--maintenance-interval-secs", "0"]
FEDERATE = Path(__file__).resolve().parents[1] / "tools" / "federate.py"


def federation():
    # Two successful nodes, a stalled peer and a redirect. Both good nodes
    # must be active together before either sends its response.
    barrier = threading.Barrier(2, timeout=3)
    release = threading.Event()
    records = {}

    class Node(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            name = self.server.label
            records[name] = (self.path, self.headers.get("Authorization"),
                             json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            if name == "slow":
                release.wait(10)
                return
            if name == "redirect":
                self.send_response(307)
                self.send_header("Location", self.server.target)
                self.end_headers()
                return
            barrier.wait()
            same = "https://common.example/a"
            urls = ([same, same, "https://a.example/"] if name == "a"
                    else ["https://b.example/", "https://COMMON.example:443/a#part"])
            data = json.dumps({"results": [{"url": url} for url in urls]}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    args = [sys.executable, "-I", str(FEDERATE), "--timeout", "1", "storage"]
    env = dict(support["ENV"], SIFT_NODE_A_KEY="alpha-test", SIFT_NODE_B_KEY="beta-test")
    with ExitStack() as stack:
        for name in ("a", "b", "slow", "redirect"):
            http = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Node))
            http.label = name
            endpoint = f"http://127.0.0.1:{http.server_port}"
            if name == "a":
                target = endpoint + "/api/search"
            http.target = target
            args.extend(["--node", f"{name}={endpoint}"])
            threading.Thread(target=http.serve_forever, args=(0.05,), daemon=True).start()
            stack.callback(http.shutdown)
        stack.callback(release.set)
        proc = subprocess.run(args, env=env, capture_output=True, timeout=5)
        assert proc.returncode == 0, proc.stderr
        assert b"alpha-test" not in proc.stdout + proc.stderr
        data = json.loads(proc.stdout)
        assert data["partial"] and data["responded"] == ["a", "b"], data
        assert data["errors"]["redirect"] == "HTTP 307" and "slow" in data["errors"]
        rows = data["results"]
        assert len(rows) == 3 and rows[0]["ranks"] == {"a": 1, "b": 2}, rows
        assert rows[1]["url"] == "https://b.example/" and rows[0]["source"] == "a"
        assert records["a"][1] == "Bearer alpha-test" and records["b"][1] == "Bearer beta-test"
        assert records["redirect"][1] is None and records["a"][2]["q"] == "storage"
        failed = subprocess.run(args[:6] + args[-2:], env=env, capture_output=True, timeout=5)
        assert failed.returncode == 1 and json.loads(failed.stdout)["responded"] == []


def ready(get):
    return wait_until(get, lambda s: (s.get("runtime") or {}).get("running"),
                      "automatic service")["runtime"]


def exercise(binary, root):
    base = [binary, "--dir", root / "source"]
    clone = [binary, "--dir", root / "copy with spaces"]
    call(base, "init", "--budget-bytes", str(support["BUDGET"]))
    assert call(base, "import", support["GRAPH"])["indexed"] == 4
    options = [*QUIET, "--wal-mib-per-hour", "1", "--integrity-interval-secs", "1"]
    with server(base, *options, "--start-url", "https://example.org/", clean_stop=True) as get:
        first = ready(get)
        assert first["integrity"]["ok"] and first["integrity"]["sampled"] == 4, first
        assert first["write_pacing"]["lifetime_wal_page_bytes"] > 0, first
        assert first["write_pacing"]["wal_bytes_per_input_byte"] is None
        saved = call(base, "backup", clone[2])
        assert saved["complete"] and saved["bytes"] > 0 and saved["quick_check"] == "ok"
        assert not call(clone, "stats")["runtime"]["running"]
        wait_until(get, lambda s: s["runtime"]["integrity"]["checked_at"]
                   > first["integrity"]["checked_at"], "scheduled sample")
    previous = call(base, "stats")["runtime"]["write_pacing"]
    with server(base, *options, "--emergency-free-bytes", "128MiB", clean_stop=True) as get:
        current = ready(get)["write_pacing"]
        assert current["paused"] and current["reserve_hit"], current
        assert current["lifetime_wal_page_bytes"] == (
            previous["lifetime_wal_page_bytes"] + current["wal_page_bytes"])
        assert len(get("/api/search?q=storage")["results"]) == 4
    stopped = call(base, "stats")["runtime"]
    with server(base, "--emergency-read-only") as get:
        assert get()["runtime"] == stopped
        assert len(get("/api/search?q=storage")["results"]) == 4
    assert call(base, "stats")["runtime"] == stopped
    assert call(base, "remove", "https://energy.example/storage")["blocked"]
    assert call(base, "stats")["documents"] == 3
    collision = subprocess.run([*base, "backup", clone[2]], env=support["ENV"],
                               capture_output=True, timeout=30)
    assert collision.returncode != 0
    assert call(clone, "stats")["documents"] == 4
    assert call(clone, "check")["integrity"] == "ok"


if __name__ == "__main__":
    federation()
    with tempfile.TemporaryDirectory() as directory:
        exercise(sys.argv[1], Path(directory))
    print("snapshot, write history, integrity sampling and emergency access passed")
