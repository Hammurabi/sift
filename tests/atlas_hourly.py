"""Exercise the actual foreground daemon and one-shot publisher without Internet access."""
from contextlib import closing
import fcntl
import json
import os
from pathlib import Path
import runpy
import sqlite3
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
SERVER = runpy.run_path(str(HERE / "runtime.py"))["server"]
JOB = HERE.parent / "tools" / "atlas_hourly.py"
ENV = {key: val for key, val in os.environ.items() if not key.startswith("SIFT_")}


def test(root, exe):
    live, atlas = root / "live", root / "atlas"
    live_args = [str(exe), "--dir", str(live)]
    opts = ["--balanced", "--atlas-feed", "--ram-mib", "28672", "--max-storage", "2TB",
            "--no-crawl", "--no-seed"]

    def sift(*args):
        return json.loads(subprocess.check_output([*live_args, *args], env=ENV, timeout=60))

    def publish(action="refresh", *args, fail=False, binary=exe):
        p = subprocess.run([sys.executable, "-I", JOB, action, "--root", root,
                            "--binary", binary, *args], env=ENV, capture_output=True, timeout=180)
        if fail:
            assert p.returncode > 0, (action, p.stdout)
            return
        assert p.returncode == 0, (action, p.stderr)
        return json.loads(p.stdout)

    def put(i, text, timestamp):
        path = root / "input.jsonl"
        path.write_text(json.dumps(dict(url=f"https://example.org/{i}", title=f"Page {i}",
                                        timestamp=timestamp, text=text, tier="compact",
                                        quality=.7, lang="en")) + "\n", encoding="utf-8")
        r = sift("import", path)
        assert r["indexed"] + r["updated"] == 1, r

    def urls(q):
        return [r["url"] for r in publish("search", "--query", q)["results"]]

    with SERVER(live_args, *opts, clean_stop=False) as get:
        assert get("/api/stats")["budget_bytes"] == 2_000_000_000_000
        assert publish()["documents"] == 0
    # Recovery after a forced process exit.
    assert sift("stats")["atlas_feed"]
    put(1, "violet English العربية", 100)
    with closing(sqlite3.connect(live / "sift.sqlite3")) as db:
        db.execute("UPDATE sqlite_sequence SET seq=4096 WHERE name='docs'")
        db.commit()
    put(2, "indigo mountain", 101)
    with SERVER(live_args, *opts, clean_stop=True) as get:
        report = publish()
        assert report["documents"] == 2 and report["shards"] == 2, report
        assert publish("verify")["integrity"] == "ok"
        before = (atlas / "current.json").read_bytes()
        first = json.loads(before)
        assert urls("violet") == urls("العربية") == ["https://example.org/1"]
        assert publish()["rebuilt_buckets"] == 0
        with (atlas / ".build").open("a+b") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            publish(fail=True)
        assert get("/health")["ok"]
    put(1, "amber in the evening", 200)
    before = (atlas / "current.json").read_bytes()
    publish(fail=True, binary=Path("/bin/false"))
    assert (atlas / "current.json").read_bytes() == before and urls("violet")
    report = publish()
    assert report["documents"] == 2 and report["rebuilt_buckets"] == 1, report
    second = json.loads((atlas / "current.json").read_bytes())
    assert first["buckets"]["1"] == second["buckets"]["1"]
    assert not urls("violet") and urls("amber") == ["https://example.org/1"]
    assert sift("remove", "https://example.org/2")["removed"]
    assert publish()["documents"] == 1
    assert not urls("indigo") and len(list((atlas / "objects").iterdir())) == 1
    # Reject a corrupt compressed record without publishing an empty replacement.
    before = (atlas / "current.json").read_bytes()
    with closing(sqlite3.connect(live / "sift.sqlite3")) as db:
        db.execute("UPDATE atlas_feed SET payload=x'abc0'")
        db.commit()
    publish(fail=True)
    assert (atlas / "current.json").read_bytes() == before
    assert publish("verify")["integrity"] == "ok"
    print("Verified live restart, hourly capture, UTF-8 search, incremental rebuild, deletion and failure isolation.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as d:
        test(Path(d), Path(sys.argv[1]).resolve())
