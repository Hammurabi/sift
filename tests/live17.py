"""Offline end-to-end checks for the native Balanced crawler and publisher."""
from contextlib import closing, contextmanager
from pathlib import Path
import json
import runpy
import sqlite3
import subprocess
import sys
import tempfile


runtime = runpy.run_path(str(Path(__file__).with_name("runtime.py")))
server, wait_until = runtime["server"], runtime["wait_until"]
ENGINE = "atlas-balanced"
ORIGIN = "https://fixture.example/"
BUDGET = 3_000_000_000_000


@contextmanager
def hold_publisher(directory):
    # Match std::fs::File::try_lock. Closing the handle releases either lock.
    with (directory / "atlas-live" / "publish.lock").open("r+b") as lock:
        if sys.platform == "win32":
            import msvcrt
            msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def exercise(binary, root):
    directory = root / "balanced collection"
    base = [binary, "--dir", directory]
    database = directory / "sift.sqlite3"

    def call(*args, fail=False, store=directory, timeout=60):
        run = subprocess.run([binary, "--dir", store, *args], env=runtime["ENV"],
                             capture_output=True, timeout=timeout)
        error = run.stderr.decode("utf-8", "replace")
        if fail:
            assert run.returncode > 0 and "panicked" not in error, (args, run.stdout, error)
            return error
        assert run.returncode == 0, (args, error)
        return json.loads(run.stdout)

    def put(number, body, timestamp):
        path = root / "input.jsonl"
        row = dict(url=ORIGIN + str(number), title=f"Report {number}", text=body,
                   lang="en", quality=.75, timestamp=timestamp)
        path.write_text(json.dumps(row, ensure_ascii=False) + "\n", encoding="utf-8")
        # A separate ordinary writer must discover the persistent feed itself.
        report = call("import", path)
        assert report["indexed"] + report["updated"] == 1, report
        with closing(sqlite3.connect(database)) as db:
            return db.execute("SELECT id FROM docs WHERE url=?", (row["url"],)).fetchone()[0]

    def publications():
        with closing(sqlite3.connect(database)) as db:
            return dict(db.execute("SELECT bucket,manifest FROM atlas_publications"))

    def snapshots():
        return {p: p.read_bytes() for p in (directory / "atlas-live").rglob("atlas.sft")}

    def refresh(count, expected):
        report = call("atlas", "refresh")
        assert report["rebuilt_buckets"] == count and report["documents"] == expected, report
        files = snapshots()
        assert report["files"] == len(files), report
        assert report["bytes"] == sum(map(len, files.values())), report
        with closing(sqlite3.connect(database)) as db:
            assert db.execute("SELECT bytes FROM atlas_clock").fetchone()[0] == report["bytes"]

    def expect(page, *ids):
        assert page.get("engine") == ENGINE, page
        assert sorted(row["id"] for row in page["results"]) == sorted(ids), page

    info = call("--balanced", "--max-storage", "3TB", "init")
    assert info["atlas_feed"] and info["budget_bytes"] == BUDGET, info
    before = put(1, "violet crystal العربية", 100)
    # Allocate two distinct buckets without fabricating thousands of pages.
    with closing(sqlite3.connect(database)) as db:
        db.execute("UPDATE sqlite_sequence SET seq=4096 WHERE name='docs'")
        db.commit()
    after = put(2, "indigo crystal", 101)
    assert (before, after) == (1, 4097)
    refresh(2, 2)
    expect(call("search", "crystal"), before, after)
    expect(call("search", "العربية"), before)
    first = publications()
    assert set(first) == {0, 1}
    with hold_publisher(directory):
        error = call("atlas", "refresh", fail=True, timeout=10)
        assert "already running" in error, error
        expect(call("search", "crystal"), before, after)
    assert publications() == first
    assert put(2, "indigo crystal", 101) == after
    refresh(0, 2)
    assert publications() == first

    # A portable backup has the authoritative rows and feed, with no dangling
    # manifest entries or bytes charged for the source directory's files.
    restored = root / "restored collection"
    assert call("backup", restored)["complete"]
    assert not (restored / "atlas-live").exists()
    with closing(sqlite3.connect(restored / "sift.sqlite3")) as db:
        assert not db.execute("SELECT 1 FROM atlas_publications").fetchall()
        assert db.execute("SELECT bytes FROM atlas_clock").fetchone()[0] == 0
        assert db.execute("SELECT count(*) FROM atlas_feed").fetchone()[0] == 2
    assert call("check", store=restored)["integrity"] == "ok"
    fallback = call("search", "crystal", store=restored)
    assert fallback.get("engine") != ENGINE
    assert sorted(row["id"] for row in fallback["results"]) == [before, after], fallback
    rebuilt = call("atlas", "refresh", store=restored)
    assert rebuilt["rebuilt_buckets"] == 2 and rebuilt["documents"] == 2, rebuilt
    assert call("check", store=restored)["integrity"] == "ok"
    expect(call("search", "crystal", store=restored), before, after)
    assert publications() == first

    # Bodies can receive new IDs on replacement. Atlas must never expose a
    # segment-local ordinal or return a superseded copy during compilation.
    updated = put(2, "amber crystal", 201)
    assert not call("search", "indigo")["results"]
    refresh(1, 2)
    second = publications()
    assert second[0] == first[0] and second[1] != first[1]
    expect(call("search", "amber"), updated)
    assert call("remove", ORIGIN + "2")["removed"]
    assert not call("search", "amber")["results"]
    refresh(1, 1)
    expect(call("search", "crystal"), before)

    # The source token and file length agree with the publication, but one
    # payload bit is wrong. Repair exactly that bucket from its stored source.
    [(file, intact)] = snapshots().items()
    damaged = bytearray(intact)
    damaged[len(damaged) // 2] ^= 1
    file.write_bytes(damaged)
    fallback = call("search", "crystal")
    assert fallback.get("engine") != ENGINE and fallback["results"][0]["id"] == before, fallback
    refresh(1, 1)
    expect(call("search", "crystal"), before)
    refresh(0, 1)

    # A worker failing on malformed compressed input must leave the published
    # manifest and bytes intact. Repair the input, then retry normally.
    saved = publications(), snapshots()
    with closing(sqlite3.connect(database)) as db:
        payload = db.execute("SELECT payload FROM atlas_feed WHERE id=?", (before,)).fetchone()[0]
        db.execute("UPDATE atlas_feed SET payload=x'abc0' WHERE id=?", (before,))
        db.commit()
    call("atlas", "refresh", fail=True)
    assert (publications(), snapshots()) == saved
    with closing(sqlite3.connect(database)) as db:
        db.execute("UPDATE atlas_feed SET payload=? WHERE id=?", (payload, before))
        db.commit()
    refresh(1, 1)

    options = ["--balanced", "--no-crawl", "--no-seed", "--snapshot-interval", "2s",
               "--snapshot-timeout", "60", "--query-cache-mib", "0"]

    def published(get, word, *ids):
        path = f"/api/search?q={word}"
        page = wait_until(lambda: get(path),
                          lambda p: p.get("engine") == ENGINE and
                          sorted(h["id"] for h in p["results"]) == sorted(ids),
                          f"HTTP publication of {word}")
        expect(page, *ids)

    with server(base, *options) as get:
        assert get()["budget_bytes"] == BUDGET
        published(get, "violet", before)
        new = put(3, "yellow crystal", 301)
        # Poll the actual HTTP search route across the automatic swap. Each
        # request has a bounded timeout even if the worker has stalled.
        published(get, "crystal", before, new)
        published(get, "yellow", new)
        assert get("/health")["ok"]
    # server() killed the first process without a stop request.
    with server(base, *options, clean_stop=True) as get:
        assert get()["budget_bytes"] == BUDGET
        published(get, "yellow", new)
        assert call("remove", ORIGIN + "3")["removed"]
        assert not get("/api/search?q=yellow")["results"]
        published(get, "crystal", before)
        assert get("/health")["ok"]
    assert call("check")["integrity"] == "ok"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-live-") as temp:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(temp))
    print("Verified 3 TB configuration, incremental Atlas, backup, repair, locks and live HTTP search.")
