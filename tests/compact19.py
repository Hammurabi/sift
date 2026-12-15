"""Offline regression for sealed Balanced ranges, edits, merges and backup."""
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


COUNT = 4500
STAMP = 1_700_000_000
ORIGIN = "https://survey.example/volume/"
SAMPLES = {1, 127, 128, 4095, 4096, COUNT - 1}


def report(number, revision=False):
    # Keep the query probe out of the URL, title and opening passage. Its
    # posting must survive compaction even if the display excerpt omits it.
    stations = ("north", "south", "upstream", "downstream", "estuary", "coastal")
    observations = []
    for week in range(1, 17):
        station = stations[(number + week) % len(stations)]
        temperature = 10 + (number + week * 7) % 17
        depth = 20 + (11 * number + 3 * week) % 80
        observations.append(
            f"Week {week}. At the {station} station, researchers recorded a temperature "
            f"of {temperature} degrees and collected sediment from a depth of {depth} centimeters. "
            "They compared the sample with archived material from the previous season. "
            "The laboratory repeated conductivity measurements after calibration and "
            "recorded the results alongside rainfall and stream velocity.")
    mineral = "corundum" if revision else "quartzite" if number in SAMPLES else "granite"
    observations.append(f"The geologist identified {mineral} in specimen {number}.")
    return dict(url=ORIGIN + str(number), title=f"Watershed survey {number}",
                text="\n".join(observations), lang="en", quality=.8,
                timestamp=STAMP + int(revision))


def exercise(binary, root):
    live, backup = root / "live", root / "backup"
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}

    def call(*args, store=live, fail=False):
        run = subprocess.run([binary, "--dir", store, *args], env=env,
                             capture_output=True, timeout=180)
        if fail:
            assert run.returncode > 0 and b"panicked" not in run.stderr, (args, run.stderr)
            return
        assert run.returncode == 0, (args, run.stderr)
        return json.loads(run.stdout)

    def put(rows):
        source = root / "reports.jsonl"
        with source.open("w", encoding="utf-8") as out:
            for row in rows:
                print(json.dumps(row), file=out)
        return call("import", source)

    def refresh(count, *options, store=live):
        result = call("--snapshot-workers", "1", "--snapshot-timeout", "120s",
                      *options, "atlas", "refresh", store=store)
        assert result["documents"] == count, result
        assert call("stats", store=store)["atlas"]["pending_ranges"] == 0
        return result

    def files(store):
        return {p.relative_to(store): p.read_bytes()
                for p in (store / "atlas-live").rglob("atlas.sft")}

    def hits(query, store=live):
        page = call("search", "--lexical", "--", query, store=store)
        assert page.get("engine") == "atlas-balanced", page
        assert page["partial"] and page["warnings"], page
        return [(h["id"], h["url"], h["timestamp"]) for h in page["results"]]

    def expect(query, numbers, store=live):
        found = [url for _, url, _ in hits(query, store)]
        assert sorted(found) == sorted(ORIGIN + str(i) for i in numbers), (query, found)

    standard = root / "standard"
    call("--balanced", "init", store=standard)
    call("--balanced", "--experimental-projection", "init", store=standard, fail=True)
    with closing(sqlite3.connect(standard / "sift.sqlite3")) as db:
        assert db.execute("SELECT version FROM atlas_feed_meta").fetchone() == (2,)
        assert not db.execute("SELECT 1 FROM sqlite_schema WHERE name='atlas_sealed'").fetchone()
    call("--balanced", "--experimental-projection", "init")
    assert put(report(i) for i in range(COUNT))["indexed"] == COUNT
    with closing(sqlite3.connect(live / "sift.sqlite3")) as db:
        sizes = [size for (size,) in db.execute(
            "SELECT sum(size) FROM docs GROUP BY (id-1)/4096")]
        assert len(sizes) == 2 and sum(sizes) >= 8 << 20 and max(sizes) < 24 << 20, sizes
    first = refresh(COUNT)
    assert first["files"] == 2, first
    with closing(sqlite3.connect(live / "sift.sqlite3")) as db:
        assert list(db.execute("SELECT bucket FROM atlas_sealed ORDER BY bucket")) == [(0,), (1,)]
        assert db.execute("SELECT count(*) FROM atlas_leaves").fetchone()[0] > 0
        assert db.execute("SELECT count(*) FROM docs WHERE body=x'ee'").fetchone() == (COUNT,)
        assert not db.execute("SELECT 1 FROM atlas_books").fetchone()
    expect("quartzite", SAMPLES)
    assert call("check")["integrity"] == "ok"

    original = files(live)
    copy = call("backup", backup)
    assert copy["complete"] and copy["atlas_bytes"] == sum(map(len, original.values())), copy
    assert files(backup) == original
    assert call("check", store=backup)["integrity"] == "ok"
    assert refresh(COUNT, store=backup)["compiled_documents"] == 0
    assert hits("quartzite", backup) == hits("quartzite")

    # Withdraw one URL from the first range and replace another in the second.
    assert call("remove", ORIGIN + "127")["removed"]
    assert refresh(COUNT - 1)["compiled_documents"] == 0
    expect("quartzite", SAMPLES - {127})
    assert put([report(4096, revision=True)])["updated"] == 1
    assert refresh(COUNT - 1)["compiled_documents"] == 1
    expect("quartzite", SAMPLES - {127, 4096})
    expect("corundum", {4096})
    assert hits("corundum")[0][2] == STAMP + 1
    before = {q: hits(q) for q in ("corundum", "quartzite", "quartzite OR corundum", "rainfall")}
    # A backup taken with published deltas must retain the base, its
    # withdrawals and the replacement file even after the live merge.
    delta = root / "delta"
    assert call("backup", delta)["complete"]
    assert files(delta) == files(live)
    merged = refresh(COUNT - 1, "--compact-atlas")
    assert merged["compacted_buckets"] > 0 and merged["files"] == 2, merged
    for query, ranking in before.items():
        assert hits(query) == hits(query, delta) == ranking, query
    assert call("check", store=delta)["integrity"] == "ok"
    assert refresh(COUNT - 1)["rebuilt_buckets"] == 0
    assert call("check")["integrity"] == "ok"

    # The independent copy retains both original captures. Lost primary
    # files must fail closed instead of silently publishing a partial copy.
    expect("quartzite", SAMPLES, backup)
    (backup / next(iter(original))).unlink()
    call("check", store=backup, fail=True)
    call("atlas", "refresh", store=backup, fail=True)
    call("search", "--lexical", "quartzite", store=backup, fail=True)
    incomplete = root / "incomplete"
    call("backup", incomplete, store=backup, fail=True)
    assert not (incomplete / "sift.sqlite3").exists()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-compact-") as directory:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(directory))
    print("Verified sealed ranges, primary backups, withdrawals, recrawl and compaction.")
