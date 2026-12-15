"""Exercise a real SIFT 0.6 → 0.10 upgrade, interrupted writes and safe retries."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile


ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
COMMON = " ".join(f"station{j}" for j in range(400))
QUERIES = (
    "survey", '"station176 station177"', '"الطاقة الشمسية"', "東京",
    '"cafe manana"', 'inurl:atlas intitle:report', "station39* -entry4",
    "entry0", "entry1", '"replacement edition"', "entry50",
)


def page(i):
    lang, phrase = (("ar", "الطاقة الشمسية"), ("ja", "東京 研究"), ("es", "café mañana"))[i % 3]
    return dict(url=f"https://city{i}.example/atlas/{i}", title=f"Report {i} {phrase}",
                description=f"Edition {i} {phrase}", tier=("compact", "full", "passage")[i % 3],
                text=f"Survey entry{i} {COMMON} {phrase} final edition {i}",
                lang=lang, timestamp=1_700_000_000 + i)


def cli(binary, store, *args, rows=None, reject=None):
    data = None if rows is None else "".join(json.dumps(row) + "\n" for row in rows).encode()
    p = subprocess.run([binary, "--dir", store, *args], input=data, env=ENV,
                       capture_output=True, timeout=60)
    if reject is not None:
        assert p.returncode != 0 and reject in json.loads(p.stderr)["error"], (args, p.stderr)
        return
    assert p.returncode == 0, (args, p.stderr)
    return json.loads(p.stdout)


def snapshot(binary, store):
    # Score boosts can change with time. Compare exact source identities and
    # retained text independently of the result order.
    results = {}
    for q in QUERIES:
        response = cli(binary, store, "search", q, "--lexical", "--limit", "100")
        entries = {hit["id"]: (hit["url"], hit["title"], hit["tier"], hit["snippet"])
                   for hit in response["results"]}
        assert not response["has_more"] and len(entries) == response["candidates"], q
        results[q] = entries
    results["suggestions"] = cli(binary, store, "suggest", "entry")["suggestions"]
    return results


def version(store):
    with closing(sqlite3.connect(store / "sift.sqlite3")) as db:
        return db.execute("PRAGMA user_version").fetchone()[0]


def directory(store):
    with closing(sqlite3.connect(store / "sift.sqlite3")) as db:
        return list(db.execute("SELECT seg,lo,hi,slots,tokens,blocks,bytes FROM packed_segments ORDER BY seg"))


def finished(old, new, store, expected):
    assert version(store) == 7
    assert cli(new, store, "check")["integrity"] == "ok"
    stats = cli(new, store, "stats")
    idx = stats["index"]
    assert idx["format"] == "positional-v3" and idx["segments"] > 0
    assert idx["legacy_segments"] == idx["pending_documents"] == idx["stale_documents"] == 0
    assert stats["documents"] == idx["packed_documents"] == len(expected["survey"])
    assert snapshot(new, store) == expected
    before = directory(store)
    again = cli(new, store, "pack")
    assert again["sealed"] == again["rewrites"] == 0 and again["after"] == idx, again
    cli(old, store, "search", "survey", reject="expected a SIFT data directory")
    cli(old, store, "init", reject="newer SIFT schema")
    assert version(store) == 7 and directory(store) == before
    assert cli(new, store, "check")["integrity"] == "ok"


def main(old, new, root):
    clean, mixed = root / "clean", root / "mixed"
    docs = [page(i) for i in range(48)]
    assert cli(old, clean, "import", "-", "--format", "jsonl", rows=docs)["indexed"] == 48
    assert cli(old, clean, "pack")["sealed"] == 48
    assert version(clean) == 3 and len(directory(clean)) == 1
    shutil.copytree(clean, mixed)

    # A single clean segment needs upgrading even without a neighbour or tail.
    expected = snapshot(old, clean)
    assert len(expected["survey"]) == len(expected['"station176 station177"']) == 48
    assert all(len(expected[q]) == 16 for q in ('"الطاقة الشمسية"', "東京", '"cafe manana"'))
    assert snapshot(new, clean) == expected and version(clean) == 3
    report = cli(new, clean, "pack")
    assert report["sealed"] == 0 and report["rewrites"] == 1, report
    finished(old, new, clean, expected)

    assert cli(old, mixed, "remove", docs[0]["url"])["removed"]
    replacement = dict(docs[1], text="Survey replacement edition", timestamp=1_800_000_000)
    changes = [replacement, *map(page, range(48, 52))]
    result = cli(old, mixed, "import", "-", "--format", "jsonl", rows=changes)
    assert (result["updated"], result["indexed"]) == (1, 4)
    expected = snapshot(old, mixed)
    assert not expected["entry0"] and not expected["entry1"]
    assert len(expected["survey"]) == 51 and len(expected["entry50"]) == 1
    assert len(expected['"replacement edition"']) == 1
    assert snapshot(new, mixed) == expected and version(mixed) == 3
    initial = cli(new, mixed, "stats")["index"]
    assert (initial["packed_documents"], initial["pending_documents"], initial["stale_documents"]) == (46, 5, 2)

    # Fail the first new segment before publication. Schema setup commits
    # separately, but the legacy postings and all pending records must survive.
    before = directory(mixed)
    with closing(sqlite3.connect(mixed / "sift.sqlite3")) as db:
        db.executescript("""
            CREATE TRIGGER fail_seal BEFORE INSERT ON packed_blocks
            BEGIN SELECT raise(ABORT, 'injected seal rollback'); END;
        """)
    cli(new, mixed, "pack", reject="injected seal rollback")
    assert version(mixed) == 7 and directory(mixed) == before
    assert cli(new, mixed, "stats")["index"]["pending_documents"] == 5
    assert cli(new, mixed, "check")["integrity"] == "ok"
    assert snapshot(new, mixed) == expected

    # Allow the tail to commit but fail while retiring the legacy segment.
    # This must roll back its replacement, including counters and shared data.
    with closing(sqlite3.connect(mixed / "sift.sqlite3")) as db:
        db.executescript("""
            DROP TRIGGER fail_seal;
            CREATE TRIGGER fail_rewrite BEFORE DELETE ON packed_segments
            BEGIN SELECT raise(ABORT, 'injected rewrite rollback'); END;
        """)
    cli(new, mixed, "pack", reject="injected rewrite rollback")
    idx = cli(new, mixed, "stats")["index"]
    assert (idx["segments"], idx["legacy_segments"], idx["pending_documents"], idx["stale_documents"]) == (2, 1, 0, 2)
    assert directory(mixed)[:1] == before
    assert cli(new, mixed, "check")["integrity"] == "ok"
    assert snapshot(new, mixed) == expected
    with closing(sqlite3.connect(mixed / "sift.sqlite3")) as db:
        db.executescript("DROP TRIGGER fail_rewrite")
    retry = cli(new, mixed, "pack")
    assert retry["sealed"] == 0 and retry["rewrites"] > 0, retry
    finished(old, new, mixed, expected)
    assert cli(new, mixed, "import", "-", "--format", "jsonl", rows=[docs[0]])["blocked"] == 1
    print("Migration passed for 0.6 sealed and mixed indexes, rollback, resume and downgrade refusal")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="sift-migrate-") as tmp:
        main(args.baseline.resolve(strict=True), args.candidate.resolve(strict=True), Path(tmp))
