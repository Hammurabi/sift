"""Read-only research API and multi-worker cache tests. No external services."""
import http.client
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import urlencode, urlparse

HOST = "127.0.0.1"
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}


@contextmanager
def listener(base, **settings):
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    process = subprocess.Popen([*base, "serve", "--bind", f"{HOST}:{port}", "--workers", "4"],
                               env={**ENV, **settings})

    def request(path, body=None, status=200, **headers):
        conn = http.client.HTTPConnection(HOST, port, timeout=10)
        try:
            if body is None:
                conn.request("GET", path, headers=headers)
            else:
                headers["Content-Type"] = "application/json"
                conn.request("POST", path, json.dumps(body), headers)
            reply = conn.getresponse()
            data = json.load(reply)
            assert reply.status == status, (reply.status, path, data)
            return data
        finally:
            conn.close()

    try:
        for _ in range(150):
            if process.poll() is not None:
                raise RuntimeError(f"server stopped ({process.returncode})")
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
        if process.poll() is None:
            process.kill()
        process.wait(timeout=10)


def exercise(binary, folder):
    base = [binary, "--dir", folder]

    def run(*args, data=None):
        return json.loads(subprocess.check_output([*base, *args], input=data,
                                                  env=ENV, timeout=30))

    run("init", "--compact-urls")
    examples = Path(__file__).resolve().parents[1] / "examples" / "pages.jsonl"
    assert run("import", examples)["indexed"] == 6
    updates = [
        ("alpha", "Solar research", "Solar power systems improve with more efficient panels."),
        ("beta", "Wind route", "Wind farms made more electricity this month."),
        ("gamma", "Storage economics", "An evening train connects the market and the harbor."),
    ]
    payload = "".join(json.dumps({
        "url": f"https://{name}.example/news/now", "title": "Equinox " + title,
        "text": text, "lang": "en", "tier": "full", "timestamp": int(time.time()) + i,
    }) + "\n" for i, (name, title, text) in enumerate(updates, start=5))
    assert run("import", "-", "--format", "jsonl", data=payload.encode())["indexed"] == 3
    run("pack")
    with listener(base) as api:
        # Identical misses across separate client connections should fill once.
        with ThreadPoolExecutor(max_workers=8) as workers:
            pages = list(workers.map(lambda _: api("/api/search?q=solar"), range(16)))
        assert sum(not p["cached"] for p in pages) == 1, pages
        cache = api("/api/metrics")["query_cache"]
        assert cache["hits"] == 15 and cache["misses"] == 1, cache

        def document(**kwargs):
            return api("/api/document?" + urlencode(kwargs))

        url = "https://energy.example/solar/storage"
        doc = document(url=url + "#title")
        assert doc["url"] == url and "rooftop" in doc["text"], doc
        assert document(digest=doc["body_digest"]) == doc
        assert document(url="https://research.example/index")["summary_only"]
        for path in ["/api/document", "/api/document?url=file:///tmp/x",
                     "/api/document?digest=bad", "/api/document?url=x&url=y",
                     "/api/document?url=https://unindexed.invalid/",
                     "/api/changes?after_id=-1", "/api/trending?limit=200"]:
            assert api(path, status=400)["error"], path
        assert api("/api/context", status=405)["error"]

        result = api("/api/context", {"q": "solar", "max_tokens": 1024})
        assert 0 < result["tokens"] <= 1024 and len(result["sources"]) == 2, result
        hosts = set()
        for source in result["sources"]:
            hosts.add(urlparse(source["url"]).hostname)
            assert f'[{source["citation"]}] {source["url"]}' in result["context"]
            proof = source["evidence"]
            raw = document(digest=proof["body_digest"])["text"].encode()
            for span in proof["spans"]:
                assert raw[span["start_byte"]:span["end_byte"]].decode() == span["text"]
                assert span["text"] in result["context"]
        assert len(hosts) == 2
        tiny = api("/api/context", {"q": "solar", "max_tokens": 1})
        assert tiny["tokens"] == 0 and tiny["sources"] == [] and tiny["context"] == ""
        assert not api("/api/context", {"q": "deduplicate"})["sources"]  # Compact only
        research = api("/api/research", {"queries": ["rooftop", "sunset"]})
        assert any(row["query_ids"] == [0, 1] for row in research["sources"]), research
        evidence = api("/api/verify", {"q": "rooftop", "counter_query": "wind"})
        assert evidence["matches"]["results"] and evidence["comparison"]["results"]
        assert evidence["mode"] == "textual_evidence_only"
        similar = api("/api/similar", {"digest": doc["body_digest"]})
        assert similar["results"] and all(r["url"] != url for r in similar["results"]), similar
        explain = api("/api/explain", {"q": "rooftop"})
        assert explain["ranking"]["url"] == url and explain["ranking"]["factors"]
        batch = api("/api/batch", {"queries": [{"q": "solar"}, {"q": "wind"}]})
        assert [p["query"] for p in batch["responses"]] == ["solar", "wind"]
        assert api("/api/news?q=wind")["results"][0]["url"].startswith("https://beta.")
        news = api("/api/news")["results"]
        assert len(news) == 3 and news[0]["sort_time"] == news[0]["timestamp"]
        trends = api("/api/trending")
        assert any(t["term"] == "equinox" for t in trends["results"]), trends
        ids = []
        cursor = 0
        for _ in range(6):
            page = api(f"/api/changes?limit=2&after_id={cursor}")
            ids.extend(r["id"] for r in page["results"])
            cursor = page["next_after_id"]
            if not page["has_more"]:
                break
        assert len(ids) == 9 and ids == sorted(set(ids)), ids
        assert api(f"/api/changes?after_id={cursor}")["results"] == []
        for route, body in [
            ("research", {"queries": []}), ("research", {"queries": ["x"] * 7}),
            ("batch", {"queries": [{"q": "a", "limit": 60}] * 2}),
            ("batch", {"queries": [{"q": "x"}] * 9}),
            ("context", {"q": "solar", "max_tokens": 0}),
            ("context", {"q": "solar", "max_sources": 21}),
            ("verify", {"q": "wind", "counter_query": 42}),
            ("similar", {"url": url, "digest": doc["body_digest"]}),
        ]:
            assert api("/api/" + route, body, status=400)["error"]
    with listener(base, SIFT_API_KEY="test-only", SIFT_API_RPM="1") as api:
        assert api("/api/stats", status=401)["error"]
        assert api("/api/search?q=wind", status=401, Authorization="Bearer fake")["error"]
        assert api("/api/metrics", Authorization="Bearer test-only")["unauthorized"] == 2
        assert api("/api/news", status=429, Authorization="Bearer test-only")["error"]
        assert api("/health")["ok"]
    print("Research API, citation spans, shared result cache and access checks passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-api-") as data:
        exercise(Path(sys.argv[1]).resolve(strict=True), data)

