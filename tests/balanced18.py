"""Offline regression for the searchable document books in fresh Balanced stores."""
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


def exercise(binary, root):
    live, backup = root / "live", root / "backup"
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    origin = "https://books.example/"

    def call(*args, store=live, records=(), fail=False):
        data = "".join(json.dumps(r, ensure_ascii=False) + "\n" for r in records)
        p = subprocess.run([binary, "--dir", store, *args], input=data.encode(),
                           env=env, capture_output=True, timeout=60)
        if fail:
            assert p.returncode > 0 and b"panicked" not in p.stderr, (args, p.stdout, p.stderr)
            return
        assert p.returncode == 0, (args, p.stderr)
        return json.loads(p.stdout)

    def row(name, body, stamp=100):
        return dict(url=origin + name, title="Field notes", text=body,
                    lang="en", timestamp=stamp, quality=.8)

    def expect(query, *names, store=live):
        hits = call("search", "--lexical", "--", query, store=store)["results"]
        assert sorted(h["url"] for h in hits) == sorted(origin + n for n in names), hits

    def books(store, count):
        with closing(sqlite3.connect(store / "sift.sqlite3")) as db:
            for table in ("fts_docsize", "fts_idx", "packed_segments", "packed_blocks"):
                assert not db.execute(f"SELECT 1 FROM {table} LIMIT 1").fetchone(), table
            frames = dict(db.execute("SELECT id,data FROM atlas_books"))
            pointers = list(db.execute("SELECT body FROM docs"))
            assert len(pointers) == count and all(len(data) > 16 for data in frames.values())
            assert all(len(p) == 9 and p[0] == 0xed for p, in pointers)
            assert {int.from_bytes(p[1:], "little") for p, in pointers} == set(frames)
            # A shared capture leaves only the identity tag in the feed.
            assert db.execute("SELECT count(*) FROM atlas_feed WHERE length(payload)=13").fetchone() == (count,)
            return frames

    call("--balanced", "init")
    # The first version of /a is still staged when the second arrives.
    report = call("import", "--direct-pack", "-", records=[
        row("a", "obsolete entry"), row("b", "sentinel café العربية"),
        row("c", "withdrawn entry"), row("a", "revised 東京", 101)])
    assert (report["indexed"], report["updated"]) == (3, 1), report
    original = books(live, 3)
    assert len(original) == 1
    expect("obsolete")
    expect("東京", "a")
    expect('"sentinel café العربية"', "b")
    assert call("check")["integrity"] == "ok"
    assert call("atlas", "refresh")["documents"] == 3
    assert call("remove", origin + "c")["removed"]
    assert books(live, 2) != original
    expect("withdrawn")
    expect("sentinel", "b")

    # Same whitespace-normalized digest, different original bytes. The feed
    # checksum and the book must agree after this ordinary writer reopens.
    assert call("import", "-", records=[row("b", "sentinel  café\nالعربية", 102)])["updated"] == 1
    assert call("check")["integrity"] == "ok"
    assert call("atlas", "refresh")["documents"] == 2
    assert call("backup", backup)["complete"]
    frames = books(live, 2)
    assert books(backup, 2) == frames
    assert call("check", store=backup)["integrity"] == "ok"
    expect('"sentinel café العربية"', "b", store=backup)
    expect("withdrawn OR obsolete", store=backup)

    # No published runs in the portable copy. A damaged canonical frame
    # must neither produce partial hits nor become a published range.
    with closing(sqlite3.connect(backup / "sift.sqlite3")) as db:
        pointer, = db.execute("SELECT body FROM docs WHERE url=?", (origin + "b",)).fetchone()
        key = int.from_bytes(pointer[1:], "little")
        damaged = bytearray(frames[key])
        damaged[-1] ^= 1
        db.execute("UPDATE atlas_books SET data=? WHERE id=?", (damaged, key))
        db.commit()
        for args in [("check",), ("search", "--lexical", "sentinel"), ("atlas", "refresh")]:
            call(*args, store=backup, fail=True)
        assert not db.execute("SELECT 1 FROM atlas_publications").fetchone()
        db.execute("UPDATE atlas_books SET data=? WHERE id=?", (frames[key], key))
        db.commit()
    assert call("atlas", "refresh", store=backup)["documents"] == 2
    assert call("check", store=backup)["integrity"] == "ok"
    expect("sentinel", "b", store=backup)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-books-") as directory:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(directory))
    print("Verified searchable books, replacement, withdrawal, backup and corruption handling.")
