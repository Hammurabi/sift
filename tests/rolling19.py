"""Cross-shard compaction, restart, backup and URL replacement regression."""
from pathlib import Path
from contextlib import closing
import json
import runpy
import sqlite3
import subprocess
import sys
import tempfile

capture = runpy.run_path(str(Path(__file__).with_name("ram_bootstrap.py")))["capture"]


def exercise(binary, root):
    live = root / "live"
    spare = root / "backup"
    def call(*args, store=live, data=b""):
        p = subprocess.run([binary, "--dir", store, "--ram-mib", "512", *args],
                           input=data, capture_output=True, timeout=180)
        assert not p.returncode, (args, p.stderr)
        return json.loads(p.stdout)

    def paths():
        return {p.relative_to(live): p.stat().st_size for p in live.rglob("atlas.sft")}

    def query(term, store=live):
        answer = call("search", "--lexical", "--", term, store=store)
        assert answer["engine"] == "atlas-balanced", answer
        return [r["url"] for r in answer["results"]]

    def url(i):
        return "https://example.test/" + str(i)

    n = 9000
    anchors = {1, 2999, 3005, 6000, 7350}
    def body(i):
        marker = "skyline laboratory" if i in anchors else "local observatory"
        return f"Record {i} on station data\n{marker} surveyed the valley at elevation {i+2}."
    initial = b"".join(capture(str(i), body(i)) for i in range(n))
    imported = call("--balanced", "--snapshot-swap", "--ram-bootstrap", "--staged",
                    "import", "-", "--format", "wet", data=initial)
    assert imported["indexed"] == n and imported["bootstrap"]["report"]["files"] == 3
    previous = paths()
    assert len(previous) == 3 and call("check")["rolling"]
    assert set(query('"skyline laboratory"')) == set(map(url, anchors))
    assert call("remove", url(1))["removed"]
    assert call("remove", url(7350))["removed"]
    # Replace another URL in a dirty range. Both untouched and modified
    # URLs must remain searchable across multiple sequential commits.
    edit = capture("6000", "Mountain research\nA unique azimuthal instrument.", 2026)
    assert call("import", "-", "--format", "wet", data=edit)["updated"] == 1
    assert call("atlas", "refresh")["compiled_documents"] == 1
    tests = ["skyline", '"skyline laboratory"', "azimuthal", "station -laboratory"]
    before = [query(q) for q in tests]
    assert set(before[0]) == {url(2999), url(3005)}
    assert before[2] == [url(6000)]
    ident = call("check")["draft_identity"]
    assert call("backup", spare)["complete"]
    old = paths()
    merged = call("--compact-atlas", "atlas", "refresh")
    assert merged["compacted_buckets"] == 2, merged
    assert merged["compiled_documents"] == 0
    assert merged["publication_peak_bytes"] >= merged["max_snapshot_overlap_bytes"] > sum(old.values())
    assert len(paths()) == 3 and len(paths().keys() & previous.keys()) == 1
    assert call("check")["draft_identity"] == ident == call("check", store=spare)["draft_identity"]
    assert [query(q) for q in tests] == [query(q, spare) for q in tests] == before
    assert call("--compact-atlas", "atlas", "refresh")["compacted_buckets"] == 0
    with closing(sqlite3.connect(live/"sift.sqlite3")) as db:
        assert db.execute("SELECT COUNT(*) FROM draft_dead").fetchone()[0] == 0
        assert db.execute("SELECT reserved FROM draft_space").fetchone()[0] == 0
    assert call("stats")["documents"] == n-2


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(work))
    print("Verified multi-range rolling publication, untouched files, backup and restart.")
