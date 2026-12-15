"""Exercise the HTTP query cache against a separate CLI writer, entirely offline."""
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
from urllib.parse import urlencode


HOST = "127.0.0.1"
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}


@contextmanager
def server(base, mib):
    # One worker makes immediate reuse deterministic even with worker-local caches.
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    proc = subprocess.Popen([*base, "serve", "--bind", f"{HOST}:{port}",
                             "--workers", "1", "--query-cache-mib", str(mib)], env=ENV)

    def request(path, body=None, status=200, **headers):
        if proc.poll() is not None:
            raise RuntimeError(f"server stopped early ({proc.returncode})")
        conn = http.client.HTTPConnection(HOST, port, timeout=5)
        try:
            if body is None:
                conn.request("GET", path, headers=headers)
            else:
                headers["Content-Type"] = "application/json"
                conn.request("POST", path, json.dumps(body), headers)
            response = conn.getresponse()
            raw = response.read()
            assert response.status == status, (path, body, response.status, raw[:400])
            return json.loads(raw)
        finally:
            conn.close()

    try:
        for _ in range(150):
            try:
                if request("/health")["ok"]:
                    break
            except OSError:
                pass
            time.sleep(0.05)
        else:
            raise RuntimeError("server did not become ready")
        yield request
    finally:
        if proc.poll() is None:
            proc.kill()
        proc.wait(timeout=10)


def exercise(binary, data):
    base = [binary, "--dir", data]

    def run(*args, payload=None):
        return json.loads(subprocess.check_output([*base, *args], input=payload,
                                                  env=ENV, timeout=30))

    examples = Path(__file__).resolve().parents[1] / "examples" / "pages.jsonl"
    assert run("import", examples)["indexed"] == 6
    path = "/api/search"
    solar = path + "?q=solar"

    with server(base, 1) as request:
        def stats():
            return request("/api/stats")["query_cache"]

        first = request(solar)
        assert first["cached"] is False and first["results"], first
        hit = request(path, {"offset": 0, "q": "solar", "lang": "", "site": "",
                             "lexical": False, "explore": False, "vector": None})
        assert hit["cached"] is True and hit["results"] == first["results"], hit
        initial = stats()
        assert initial["hits"] == initial["misses"] == initial["entries"] == 1, initial
        assert 0 < initial["bytes"] <= initial["limit_bytes"] == 1024 * 1024, initial

        # Queue-only commits cannot change visible results. The later removal must.
        seeds = run("seeds", "--starter-sites", "--max-queue", "3")
        assert seeds["queued"] == 3 and seeds["waiting"] > 0
        assert request(solar)["cached"] is True
        assert stats()["invalidations"] == initial["invalidations"]

        for option in [{"lang": "en"}, {"site": "research.example"}, {"limit": 1},
                       {"category": "research"}, {"arabic": True},
                       {"evidence": True}, {"evidence_only": True},
                       {"offset": 1}, {"explore": True}, {"lexical": True}]:
            cold = request(path, {"q": "solar", **option})
            warm = request(solar + "&" + urlencode(option).lower())
            assert cold["cached"] is False and warm["cached"] is True, option
            assert warm["results"] == cold["results"], option

        before = stats()
        for _ in range(2):
            assert request(path, {"q": "solar", "limit": 101}, status=400)["error"]
            assert request(path + "?q=%22unterminated", status=400)["error"]
        after = stats()
        assert (after["entries"], after["hits"]) == (before["entries"], before["hits"])

        # An explicit bypass must neither read an existing answer nor warm a cold one.
        for url in [solar, path + "?q=catalog"]:
            assert request(url, **{"Cache-Control": "no-store"})["cached"] is False
        assert stats()["bypasses"] >= after["bypasses"] + 2
        assert request(path + "?q=catalog")["cached"] is False

        target = "https://energy.example/solar/storage"
        assert target in {r["url"] for r in request(solar)["results"]}
        assert run("remove", target)["removed"]
        changed = request(solar)
        assert changed["cached"] is False and changed["results"], changed
        assert target not in {r["url"] for r in changed["results"]}
        removed = stats()
        assert removed["invalidations"] > initial["invalidations"], removed

        # Negative results must also disappear as soon as another writer commits.
        missing = path + "?q=lithology"
        assert request(missing)["results"] == []
        assert request(missing)["cached"] is True
        doc = {"url": "https://research.example/geology", "text": "Lithology field manual."}
        payload = (json.dumps(doc) + "\n").encode()
        assert run("import", "-", "--format", "jsonl", payload=payload)["indexed"] == 1
        found = request(missing)
        assert found["cached"] is False and found["results"][0]["url"] == doc["url"], found
        assert stats()["invalidations"] > removed["invalidations"]

    with server(base, 0) as request:
        for _ in range(2):
            page = request(solar)
            assert page["cached"] is False and page["results"], page
        disabled = request("/api/stats")["query_cache"]
        assert disabled["hits"] == disabled["bytes"] == disabled["entries"] == 0, disabled
        assert disabled["limit_bytes"] == 0
    print("Cache checks passed for request identity, bypass, removals, imports and disabled mode")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-cache-") as folder:
        exercise(Path(sys.argv[1]).resolve(strict=True), folder)
