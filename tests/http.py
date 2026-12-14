"""Black-box local UI, search API and concurrent update test. No Internet access."""
import http.client
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    root = Path(__file__).resolve().parents[1]
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    with tempfile.TemporaryDirectory() as data:
        base = [binary, "--dir", data]

        def run(*args):
            return json.loads(subprocess.check_output([*base, *args], env=env))

        assert run("import", root / "examples" / "pages.jsonl")["indexed"] == 6
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        proc = subprocess.Popen([*base, "serve", "--bind", f"127.0.0.1:{port}"], env=env)

        def request(path, body=None, status=200, **headers):
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            try:
                if body is not None:
                    headers["Content-Type"] = "application/json"
                    conn.request("POST", path, json.dumps(body), headers)
                else:
                    conn.request("GET", path, headers=headers)
                response = conn.getresponse()
                raw = response.read()
                assert response.status == status, (response.status, path, raw[:400])
                assert "Content-Security-Policy" in response.headers
                mime = "text/html" if path == "/" and status == 200 else "application/json"
                assert response.headers.get_content_type() == mime
                return raw if path == "/" and status == 200 else json.loads(raw)
            finally:
                conn.close()

        try:
            for _ in range(100):
                if proc.poll() is not None:
                    raise RuntimeError("server stopped early")
                try:
                    if request("/health")["ok"]:
                        break
                except OSError:
                    time.sleep(0.05)
            else:
                raise RuntimeError("server did not become ready")
            assert b"SIFT" in request("/")
            assert request("/api/stats")["documents"] == 6
            assert request("/api/search?q=solar&limit=1")["has_more"]
            explored = request("/api/search?q=solar&explore=true")
            assert explored["explore"] and "pagerank" in explored["results"][0]
            assert 0 <= explored["results"][0]["seo"] <= 1
            assert request("/api/search", {"q":"solar","explore":True})["explore"]
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            try:
                begin = time.perf_counter()
                for _ in range(64):
                    conn.request("POST", "/api/search", json.dumps({"q":"solar"}),
                                 {"Content-Type":"application/json"})
                    response = conn.getresponse()
                    assert response.status == 200 and len(json.load(response)["results"]) >= 2
                print("Repeated HTTP mean ms", round((time.perf_counter()-begin)*1000/64,3))
            finally:
                conn.close()
            assert request("/api/search", {"q": "الطاقة", "lang": "ar"})["results"][0]["lang"] == "ar"
            assert "solar" in request("/api/suggest?q=sol")["suggestions"]
            request("/api/search?q=solar", status=403, Host="untrusted.example")
            request("/api/search?q=solar", status=403, Origin="https://untrusted.example")
            request("/api/search?q=solar&limit=400", status=400)
            request("/admin", status=404)
            assert run("remove", "https://energy.example/solar/storage")["removed"]
            assert len(request("/api/search?q=solar&lang=en")["results"]) == 1
            assert request("/api/stats")["documents"] == 5
            print("HTTP smoke checks passed")
        finally:
            proc.terminate()
            proc.wait(timeout=10)


if __name__ == "__main__":
    main()
