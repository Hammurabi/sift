"""Public CLI integration and optional 0.10 -> 0.11 upgrade check."""
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory


def exercise(path, binary, old):
    def call(*args, data=None, exe=binary, reject=False):
        p = subprocess.run([exe, "--dir", path, *args], input=data, capture_output=True, timeout=90,
                           env={k:v for k,v in os.environ.items() if not k.startswith("SIFT_")})
        if reject:
            assert p.returncode != 0, args
            return
        assert p.returncode == 0, (args, p.stderr)
        return json.loads(p.stdout)

    lines = [dict(url=f"https://local.example/{i}", text=f"research topic number {i} " +
                  ("biology " if i%2 else "climate ") * 3, timestamp=1790000000)
             for i in range(1600)]
    data = "".join(json.dumps(x)+"\n" for x in lines).encode()
    writer = old or binary
    call("--balanced", "--discovery", "init", reject=True)
    call("--target-page-bytes", "896", "init", reject=True)
    call("--staged", "import", "-", "--direct-pack", data=data, reject=True)
    assert not (path/"sift.sqlite3").exists()
    loaded = call("import", "-", data=data, exe=writer)
    assert loaded["indexed"] == len(lines) and not loaded["direct_pack"]
    call("pack", exe=writer)

    def urls(exe=writer, *flags):
        rows = call(*flags, "search", "biology OR climate", "--lexical", exe=exe)["results"]
        return [r["url"] for r in rows]

    original = urls()
    assert len(original) == 10 and urls(binary) == original
    call("init")
    if old:
        call("init", exe=old, reject=True)
    with closing(sqlite3.connect(path/"sift.sqlite3")) as db:
        assert db.execute("pragma user_version").fetchone()[0] == 9
        sql = "SELECT id FROM docs WHERE substr(digest,1,8)=substr(?1,1,8) AND digest=?1"
        plan = db.execute("EXPLAIN QUERY PLAN "+sql, (bytes(32),)).fetchone()[-1]
        assert "SEARCH" in plan and "INDEX" in plan, plan
        if not old:
            assert "digest_candidates" in plan
            db.execute("UPDATE docs SET digest=? WHERE id=1", (bytes(32),))
            db.execute("UPDATE docs SET digest=? WHERE id=2", (bytes(8)+bytes([1])*24,))
            try:
                db.execute("UPDATE docs SET digest=? WHERE id=2", (bytes(32),))
            except sqlite3.IntegrityError:
                pass
            else:
                raise AssertionError("missed exact duplicate")
            db.rollback()

    snapshot = call("map-segments")
    assert snapshot["bytes"] > 0
    for flags in [(), ("--mmap-segments",), ("--no-segment-cache",),
                  ("--mmap-segments","--no-segment-cache")]:
        assert urls(binary, *flags) == original
    call("remove", original[0])
    assert original[0] not in urls(binary,"--mmap-segments")
    call("pack")
    assert urls(binary) == urls(binary, "--mmap-segments")
    call("map-segments")
    assert call("check")["integrity"] == "ok"
    assert call("--learn-misses", "stats")["documents"] == len(lines)-1
    print("RELEASE11", "upgrade" if old else "new", snapshot["lists"], "mapped lists", plan)


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        exercise(Path(tmp)/"fresh", sys.argv[1], None)
        if len(sys.argv)>2:
            exercise(Path(tmp)/"upgrade", sys.argv[1], sys.argv[2])
