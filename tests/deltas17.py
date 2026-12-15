"""Verify same-range delta publication, withdrawals, ordering and compaction."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


ORIGIN = "https://delta.example/items/"
STAMP = 1_700_000_000
BASE = 128


def row(n, term="onyx", stamp=STAMP):
    color = "loud" if n in (1, BASE + 1) else "quiet"
    return dict(url=ORIGIN + str(n), title="Field report", lang="en",
                text=f"{term} spring {color} sample{n}", quality=.75, timestamp=stamp)


def exercise(binary, root):
    store = root / "balanced"
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}

    def call(*args):
        run = subprocess.run([binary, "--dir", store, *args], env=env,
                             capture_output=True, timeout=60)
        assert run.returncode == 0, (args, run.stderr.decode("utf-8", "replace"))
        return json.loads(run.stdout)

    def put(rows, updated=0):
        source = root / "records.jsonl"
        source.write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")
        report = call("import", source)
        assert report["updated"] == updated, report
        assert report["indexed"] == len(rows) - updated, report

    def files():
        return {p: p.read_bytes() for p in (store / "atlas-live").rglob("atlas.sft")}

    def refresh(documents, compiled=None, compact=False):
        extra = ["--compact-atlas"] if compact else []
        report = call("--snapshot-workers", "2", *extra, "atlas", "refresh")
        assert report["documents"] == documents, report
        if compiled is not None:
            assert report["compiled_documents"] == compiled, report
        if compact:
            assert report["compacted_buckets"] == 1, report
        active = files()
        assert len(active) == report["files"], report
        assert sum(map(len, active.values())) == report["bytes"], report
        assert call("stats")["atlas"]["pending_ranges"] == 0
        return report

    def hits(q, *options):
        result = call("search", "--lexical", *options, "--", q)
        assert result.get("engine") == "atlas-balanced", result
        assert len({h["url"] for h in result["results"]}) == len(result["results"]), result
        return result["results"]

    def names(q):
        return {h["url"] for h in hits(q)}

    call("--balanced", "init")
    put([row(i, "onyx" if i < 5 else "basalt") for i in range(BASE)])
    refresh(BASE, BASE)
    original = files()
    assert len(original) == 1
    before = hits("onyx")
    assert [h["url"] for h in before] == [ORIGIN + str(i) for i in range(5)]

    # Tied documents in separate files must still sort by global document ID.
    put([row(i) for i in range(BASE, BASE + 3)])
    refresh(BASE + 3, 3)
    published = files()
    assert len(published) > len(original)
    assert all(published.get(p) == data for p, data in original.items())
    tied = hits("onyx")
    assert len(tied) == 8 and len({h["score"] for h in tied}) == 1, tied
    assert [h["url"] for h in tied] == [
        ORIGIN + str(i) for i in (*range(5), BASE, BASE + 1, BASE + 2)]
    assert names("onyx -loud") == {ORIGIN + str(i) for i in (0, 2, 3, 4, BASE, BASE + 2)}

    # Metadata-only edits can keep an ID while changing the visible timestamp.
    put([row(2, stamp=STAMP + 100)], updated=1)
    assert refresh(BASE + 3)["compiled_documents"] <= 1
    [changed] = hits("sample2")
    assert changed["id"] == before[2]["id"] and changed["timestamp"] == STAMP + 100

    # A body edit supersedes one hit. A pure removal should need no postings.
    put([row(1, "quartz", STAMP + 100)], updated=1)
    refresh(BASE + 3, 1)
    assert names("quartz") == {ORIGIN + "1"}
    assert ORIGIN + "1" not in names("onyx")
    assert call("remove", ORIGIN + "3")["removed"]
    refresh(BASE + 2, 0)
    assert ORIGIN + "3" not in names("onyx")
    assert not call("search", "sample3")["results"]

    # Compare complete ordered hit identities before and after the merge.
    for i in range(BASE + 3, BASE + 6):
        put([row(i)])
        refresh(i, 1)
    expected = {ORIGIN + str(i) for i in (0, 2, 4, *range(BASE, BASE + 6))}
    assert names("onyx") == expected
    assert names("onyx -loud") == expected - {ORIGIN + str(BASE + 1)}

    def rankings():
        return {q: [(h["id"], h["url"], h["timestamp"]) for h in hits(q)]
                for q in ("onyx", "onyx -loud", "quartz OR onyx", "quartz AND loud")}

    saved = rankings()
    count = BASE + 5
    assert len(files()) > 1
    refresh(count, compact=True)
    assert len(files()) == 1 and rankings() == saved
    assert refresh(count, 0)["rebuilt_buckets"] == 0

    # Missing immutable runs must be repairable from the canonical source.
    [remaining] = files()
    remaining.unlink()
    refresh(count, count)
    assert rankings() == saved and not call("search", "sample3")["results"]

    # Keep one range dirty on every pass. There is no idle refresh and no
    # --compact-atlas here. Distinct existing URLs leave all prior deltas
    # live, so pruning empty runs alone cannot satisfy the layer bound.
    merges = []
    for step in range(1, 13):
        number = 10 + step
        term = f"garnet{step}"
        put([row(number, term, STAMP + step)], updated=1)
        report = refresh(count)
        assert report["rebuilt_buckets"] == 1 and report["files"] <= 10, report
        if report["compacted_buckets"]:
            assert report["compiled_documents"] == count and report["files"] == 1, report
            merges.append(step)
        else:
            assert report["compiled_documents"] == 1, report
        assert names(term) == {ORIGIN + str(number)}
    assert merges == [10], merges
    assert names("garnet1") == {ORIGIN + "11"}
    assert names("garnet10") == {ORIGIN + "20"}
    assert rankings() == saved and not call("search", "sample3")["results"]
    assert call("check")["integrity"] == "ok"


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-deltas-") as directory:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(directory))
    print("Verified incremental updates, deletion masks, ties, compaction and repair.")
