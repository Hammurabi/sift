"""Offline CLI and loopback tests. Run with python -I tests/sites.py PATH_TO_SIFT."""
import json
import runpy
import subprocess
import sys
import tempfile
from pathlib import Path
from urllib.parse import urlencode

# Share the runtime harness without relying on PYTHONPATH in isolated mode.
runtime = runpy.run_path(str(Path(__file__).with_name("runtime.py")))
call, server, wait_until = (runtime[key] for key in ("call", "server", "wait_until"))
STARTER = Path(__file__).resolve().parents[1] / "seeds" / "starter.txt"


def starter_sites(binary, root):
    base = [binary, "--dir", root / "starter"]
    sites = [s for line in STARTER.read_text(encoding="utf-8").splitlines()
             if (s := line.strip()) and not s.startswith("#")]
    assert sites and len(set(sites)) == len(sites)
    first = call(base, "seeds", "--starter-sites")
    assert first["new"] == first["queued"] == len(sites), first
    second = call(base, "seeds", STARTER, "--starter-sites")
    assert second["new"] == second["queued"] == second["waiting"] == 0, second
    assert call(base, "stats")["queue"] == len(sites)

    bad = root / "bad sites.txt"
    bad.write_text("new.example\nhttp://127.0.0.1/\n", encoding="utf-8")
    result = subprocess.run([*base, "seeds", bad], env=runtime["ENV"],
                            capture_output=True, timeout=10)
    assert result.returncode != 0 and b"line 2" in result.stderr, result
    assert call(base, "seeds")["registered"] == len(sites), "partial list committed"


def restart(binary, root):
    base = [binary, "--dir", root / "paused"]
    sites = root / "my sites.txt"
    sites.write_bytes(b"\xef\xbb\xbf# custom sites\r\n\r\none.example\r\n"
                      b"  https://ONE.example/#top  \r\ntwo.example\r\n")
    start = "https://start.example/"
    options = ["--no-crawl", "--no-seed", "--start-url", start, "--seed-list", sites,
               "--rank-interval-secs", "0", "--maintenance-interval-secs", "0",
               "--ssd-tbw", "1200", "--ssd-target-years", "10", "--ssd-written-tb", "200",
               "--ssd-write-budget-gb-day", "100", "--direct-pack"]

    def check(get, registered, waiting, queued):
        stats = wait_until(get, lambda s: (s.get("runtime") or {}).get("running"),
                           "paused crawler")
        assert stats["runtime"]["crawl"]["state"] == "paused", stats
        assert stats["runtime"]["bootstrap"]["state"] == "disabled", stats
        pacing = stats["runtime"]["write_pacing"]
        assert pacing["target_gb_day"] == 100 and pacing["wal_mib_per_hour"] == 1986, pacing
        assert stats["site_seeds"] == {"registered": registered, "waiting": waiting}, stats
        assert stats["queue"] == queued and stats["documents"] == 0, stats

    with server(base, *options, "--max-queue", "2") as get:
        check(get, 3, 1, 2)
    # Simulate retirement after a crash through public operations. Undo the
    # block so that only persisted seed history prevents replay on restart.
    for url in (start, "https://one.example/"):
        assert call(base, "remove", url)["blocked"]
        assert call(base, "unblock", url)["unblocked"]
    assert call(base, "stats")["queue"] == 0
    with sites.open("a", encoding="utf-8") as f:
        f.write("three.example\n")
    with server(base, *options, "--max-queue", "5", clean_stop=True) as get:
        check(get, 4, 0, 2)
    for url in ("https://two.example/", "https://three.example/"):
        call(base, "remove", url)
    assert call(base, "stats")["queue"] == 0
    assert call(base, "check")["integrity"] == "ok"


def search(binary, root):
    base = [binary, "--dir", root / "search"]
    data = root / "stories.jsonl"
    news = "https://news.example.org/one"
    paper = "https://arxiv.org/abs/one"
    tech = "https://example.org/tech/one"
    other = "https://other.example/reuters.com/story"
    body = "بغداد ٢٠٢٦ local solar grid report"
    docs = [
        dict(url=news, title="Forecast", text=body, tier="full"),
        dict(url=paper, title="Journal", text="Review of solar grid metrics", tier="compact"),
        dict(url=tech, title="Guide to solar grid", text="Baghdad field notes", tier="full"),
        dict(url=other, title="List", text="An unrelated solar summary", tier="passage"),
    ]
    data.write_text("".join(json.dumps(row) + "\n" for row in docs), encoding="utf-8")
    assert call(base, "import", data)["indexed"] == len(docs)

    def verify(query):
        def urls(*args, **opts):
            return {row["url"] for row in query(*args, **opts)}

        assert urls("solar", category="news,tech") == {news, tech}
        assert urls("solar", category="research") == {paper}
        assert urls("solar category:science,publication") == {paper}
        assert urls("solar") == {news, paper, tech, other}
        assert urls("baghdad") == {tech}
        assert urls("baghdad", arabic=True) == {news, tech}
        assert urls("بَغْدَاد 2026", arabic=True) == {news}
        phrase = '"solar grid"'
        rows = query(phrase, evidence=True)
        fields = {row["url"]: row["evidence"]["match_field"] for row in rows}
        assert fields == {news: "body", paper: "summary", tech: "title"}, fields
        strict = query(phrase, evidence_only=True)
        assert [row["url"] for row in strict] == [news], strict
        proof = strict[0]["evidence"]
        assert proof["spans_cover_query"] and proof["exact_phrase_verified"], proof
        assert len(bytes.fromhex(proof["body_digest"])) == 32 and proof["spans"], proof
        for span in proof["spans"]:
            raw = body.encode()[span["start_byte"]:span["end_byte"]]
            assert raw.decode() == span["text"], span
        assert all("evidence" not in row for row in query(phrase))

    def cli(q, **options):
        args = ["search", q, "--lexical"]
        for flag, value in options.items():
            args.append("--" + flag.replace("_", "-"))
            if value is not True:
                args.append(value)
        return call(base, *args)["results"]

    verify(cli)
    # Verify the same results on a second store with all three storage
    # options enabled. Explicit tiers must win over the display policy.
    plain = base
    base = [binary, "--dir", root / "compressed"]
    assert call(base, "init", "--compact-urls")["compact_urls"]
    direct = call(base, "--display-budget-bytes", "128", "import", data, "--direct-pack")
    assert direct["direct_pack"] and direct["indexed"] == len(docs), direct
    verify(cli)
    assert call(base, "check")["integrity"] == "ok"
    base = plain
    call(base, "pack")
    with server(base, "serve", "--workers", "1") as get:
        def http(q, **options):
            params = {k: "true" if v is True else v for k, v in options.items()}
            return get("/api/search?" + urlencode(dict(q=q, lexical="true", **params)))["results"]

        verify(http)
        assert get()["queue"] == 0
    assert call(base, "check")["integrity"] == "ok"


if __name__ == "__main__":
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="sift-sites-") as temp:
        for test in (starter_sites, restart, search):
            test(binary, Path(temp))
    print("Website seeds, restart, categories, Arabic and evidence checks passed")
