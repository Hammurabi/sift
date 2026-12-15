"""Offline regression for live Atlas snapshots, edits, swaps and backups."""
from contextlib import closing
from hashlib import sha256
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
    # Keep the probe out of the URL, title and opening passage. Its posting
    # must survive compaction when the original capture has been retired.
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
                text="\n".join(observations), lang="en", quality=.65,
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
        stats = call("stats", store=store)
        assert stats["atlas"]["pending_ranges"] == 0 and stats["documents"] == count, stats
        return result

    def verified(store, count):
        state = call("check", store=store)
        assert state["integrity"] == "ok" and state["draft_documents"] == count, state
        assert state["draft_files"] == len(files(store)), state
        with closing(sqlite3.connect(store / "sift.sqlite3")) as db:
            for table in ("docs", "atlas_books", "atlas_feed"):
                assert not db.execute(f"SELECT 1 FROM {table} LIMIT 1").fetchone(), table
        return state["draft_identity"]

    def files(store):
        return {p.relative_to(store): p.read_bytes()
                for p in (store / "atlas-live").rglob("atlas.sft")}

    def hits(query, store=live):
        page = call("search", "--lexical", "--", query, store=store)
        assert page.get("engine") == "atlas-balanced", page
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
    call("--balanced", "--snapshot-swap", "--max-storage", "3TB", "init")
    slots = call("stats")["atlas"]
    assert slots["dynamic_budget"] and slots["draft_reserved_bytes"] == 0, slots
    assert 1_500_000_000_000 < slots["active_slot_bytes"] < 3_000_000_000_000, slots
    assert slots["draft_slot_bytes"] == 3_000_000_000_000, slots
    assert put(report(i) for i in range(COUNT))["indexed"] == COUNT
    staged = sha256()
    with closing(sqlite3.connect(live / "sift.sqlite3")) as db:
        assert db.execute("SELECT version FROM atlas_feed_meta").fetchone() == (4,)
        prefixes = {}
        if db.execute("SELECT 1 FROM sqlite_schema WHERE name='url_prefixes'").fetchone():
            prefixes = dict(db.execute("SELECT id,prefix FROM url_prefixes"))
        for doc, url, digest in db.execute("SELECT id,url,digest FROM docs ORDER BY id"):
            if url.startswith("@"):
                key, suffix = url[1:].split("/", 1)
                url = prefixes[int(key)] + suffix
            staged.update(doc.to_bytes(8, "little"))
            staged.update(url.encode("utf-8") + b"\0" + digest)
    first = refresh(COUNT)
    assert first["files"] == 1 and first["compiled_documents"] == COUNT, first
    assert verified(live, COUNT) == staged.hexdigest()
    expect("quartzite", SAMPLES)

    original = files(live)
    after = call("stats")["atlas"]
    assert after["draft_slot_bytes"] == slots["draft_slot_bytes"] - sum(map(len, original.values()))
    assert len(original) == 1 and next(iter(original.values())).startswith(b"SIFT-ATLAS")
    # Simulate an interrupted publisher whose stage is absent from the
    # backup. The private copy must not inherit that unused reservation.
    with closing(sqlite3.connect(live / "sift.sqlite3")) as db:
        db.execute("UPDATE draft_space SET reserved=8192")
        db.commit()
    copy = call("backup", backup)
    assert call("stats", store=backup)["atlas"]["draft_reserved_bytes"] == 0
    assert call("stats")["atlas"]["draft_reserved_bytes"] == 8192
    assert refresh(COUNT)["rebuilt_buckets"] == 0
    assert call("stats")["atlas"]["draft_reserved_bytes"] == 0
    assert copy["complete"] and copy["atlas_bytes"] == sum(map(len, original.values())), copy
    assert files(backup) == original
    assert verified(backup, COUNT) == staged.hexdigest()
    assert refresh(COUNT, store=backup)["compiled_documents"] == 0
    assert hits("quartzite", backup) == hits("quartzite")

    # The original file is immutable. A withdrawal must take effect even
    # before publication, and a recrawl should add just one new file.
    assert call("remove", ORIGIN + "127")["removed"]
    expect("quartzite", SAMPLES - {127})
    assert refresh(COUNT - 1)["compiled_documents"] == 0
    expect("quartzite", SAMPLES - {127})
    assert put([report(4096, revision=True)])["updated"] == 1
    expect("quartzite", SAMPLES - {127, 4096})
    assert refresh(COUNT - 1)["compiled_documents"] == 1
    active = files(live)
    assert len(active) == 2 and all(active[p] == data for p, data in original.items())
    identity = verified(live, COUNT - 1)
    assert identity != staged.hexdigest()
    expect("quartzite", SAMPLES - {127, 4096})
    expect("corundum", {4096})
    assert hits("corundum")[0][2] == STAMP + 1
    before = {q: hits(q) for q in ("corundum", "quartzite", "quartzite OR corundum", "rainfall")}
    # A backup taken with published deltas must retain the base, its
    # withdrawals and the replacement file even after the live merge.
    delta = root / "delta"
    assert call("backup", delta)["complete"]
    assert files(delta) == active
    assert verified(delta, COUNT - 1) == identity
    merged = refresh(COUNT - 1, "--compact-atlas")
    assert merged["compacted_buckets"] > 0 and merged["files"] == 1, merged
    assert not files(live).keys() & active.keys()
    assert verified(live, COUNT - 1) == identity
    with closing(sqlite3.connect(live / "sift.sqlite3")) as db:
        assert not db.execute("SELECT id FROM draft_dead LIMIT 1").fetchone()
        assert db.execute("SELECT reserved FROM draft_space").fetchone() == (0,)
    for query, ranking in before.items():
        assert hits(query) == hits(query, delta) == ranking, query
    assert verified(delta, COUNT - 1) == identity
    assert refresh(COUNT - 1)["rebuilt_buckets"] == 0
    assert call("check")["integrity"] == "ok"

    # The independent copy retains both original captures. Neither a
    # same-length corruption nor a missing primary can enter a backup.
    expect("quartzite", SAMPLES, backup)
    primary = backup / next(iter(original))
    with primary.open("r+b") as output:
        output.seek(-1, os.SEEK_END)
        byte = output.read(1)[0]
        output.seek(-1, os.SEEK_END)
        output.write(bytes([byte ^ 1]))
    call("check", store=backup, fail=True)
    corrupt = root / "corrupt"
    call("backup", corrupt, store=backup, fail=True)
    assert not (corrupt / "sift.sqlite3").exists()
    primary.unlink()
    call("check", store=backup, fail=True)
    call("atlas", "refresh", store=backup, fail=True)
    call("search", "--lexical", "quartzite", store=backup, fail=True)
    incomplete = root / "incomplete"
    call("backup", incomplete, store=backup, fail=True)
    assert not (incomplete / "sift.sqlite3").exists()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-compact-") as directory:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(directory))
    print("Verified primary snapshots, backups, withdrawals, recrawl and generation swaps.")
    # Run both fresh-WET entry points under the same cross-platform CI step.
    for script in ("ram_bootstrap.py", "rolling19.py"):
        subprocess.run([sys.executable, "-I", Path(__file__).with_name(script),
                        Path(sys.argv[1]).resolve(strict=True)], check=True)
