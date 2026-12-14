"""Black-box local UI, search API and concurrent update test. No Internet access."""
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


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    root = Path(__file__).resolve().parents[1]
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    with tempfile.TemporaryDirectory() as data:
        base = [binary, "--dir", data]

        def run(*args):
            return json.loads(subprocess.check_output([*base, *args], env=env))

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

        @contextmanager
        def listener(*args):
            proc = subprocess.Popen([*base, *args], env=env)
            try:
                for _ in range(150):
                    if proc.poll() is not None:
                        raise RuntimeError(f"server stopped early ({proc.returncode}): {args}")
                    try:
                        if request("/health")["ok"]:
                            break
                    except OSError:
                        time.sleep(0.05)
                else:
                    raise RuntimeError("server did not become ready")
                yield
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.wait(timeout=10)

        assert run("import", root / "examples" / "pages.jsonl")["indexed"] == 6
        port = free_port()
        with listener("serve", "--bind", f"127.0.0.1:{port}"):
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

        # Use a loopback TCP connection throughout. The HTTP authority
        # represents the client-facing host and port of a Docker mapping.
        auto = ("--no-seed", "--no-crawl")
        wildcard = f"0.0.0.0:{free_port()}"
        for args in [
            ("serve", "--bind", wildcard),
            (*auto, "--bind", wildcard, "--allow-host", "192.168.1.20:8787"),
            ("serve", "--lan", "--bind", wildcard),
            *[("serve", "--lan", "--bind", wildcard, "--allow-host", bad)
              for bad in ("8.8.8.8:8787", "0.0.0.0:8787", "untrusted.example:8787")],
        ]:
            result = subprocess.run([*base, *args], env=env, capture_output=True, timeout=10)
            assert result.returncode != 0, (args, result.stdout)

        host = "192.168.1.20:18787"
        lan = ("--lan", "--allow-host", host)
        for options in [(*lan, "serve"), ("serve", *lan), (*auto, *lan)]:
            port = free_port()
            while port == 18787:
                port = free_port()
            with listener(*options, "--bind", f"0.0.0.0:{port}"):
                assert b"SIFT" in request("/", Host=host)
                assert request("/api/search", {"q": "solar"}, Host=host,
                               Origin=f"http://{host}")["results"]
                request("/health", status=403, Host="192.168.1.21:18787")
                request("/health", status=403, Host=f"192.168.1.20:{port}")
                request("/health", status=403, Host="untrusted.example")
                request("/health", status=403, Host=host, Origin="https://untrusted.example")
                request("/health", status=403, Host=host, Origin=f"http://127.0.0.1:{port}")
                request("/health", status=403, Host=host, **{"Sec-Fetch-Site": "cross-site"})
                request("/admin", status=404, Host=host)
        print("LAN opt-in, published port, Host and same-origin checks passed")


if __name__ == "__main__":
    main()
