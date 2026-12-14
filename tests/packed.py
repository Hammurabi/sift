"""Differential CLI checks for the transition from FTS5 to packed postings."""
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from contextlib import closing


ENGINE = Path(sys.argv[1]).resolve(strict=True)
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
VECTOR = [1.0 if i % 3 else -0.5 for i in range(256)]


def cli(store, *args, data=None, reject=False):
    p = subprocess.run([ENGINE, "--dir", store, *args], input=data, capture_output=True,
                       timeout=60, env=ENV)
    if reject:
        assert p.returncode != 0 and json.loads(p.stderr)["error"], (args, p.stdout)
        return
    assert p.returncode == 0, (args, p.stderr)
    return json.loads(p.stdout)


def ingest(store, *rows):
    data = "".join(json.dumps(row) + "\n" for row in rows).encode()
    return cli(store, "import", "-", "--format", "jsonl", data=data)


def document(i):
    topic = ("radar", "climate", "seismic", "optics")[i % 4]
    lang, text = (("en", "café MAÑANA"), ("ar", "الطاقة الشمسية"), ("ja", "観測所 雪"))[i % 3]
    folder = "atlas" if i % 5 else "maps"
    body = f"catalog record {i} {text} " + "pulse " * (1 + i % 9)
    body += ("cloud", "cloudburst", "clouds", "cloudless")[i % 4]
    body += " north aurora" if i % 7 == 0 else " north polar aurora"
    body += " sidereal" if i % 11 == 0 else ""
    body += {1: " obsidian", 2: " xanthophyll", 3: " vermilion"}.get(i, "")
    return dict(url=f"https://d{i % 5}.science.example/{folder}/{i}.html",
                title=f"Frontpage {topic} report {i}" + (" obsidian" if i == 0 else ""),
                text=body + " tailpiece", tier="compact", description=f"Abstract {i}", lang=lang,
                timestamp=1_700_000_000 + i * 86400, quality=(i + 1) / 200,
                **({"embedding": VECTOR} if i == 0 else {}))


def hits(store, q, offset=0, vector=False):
    mode = ["--vector", json.dumps(VECTOR)] if vector else ["--lexical"]
    return cli(store, "search", q, "--offset", str(offset), "--limit", "75", *mode)


def urls(store, q):
    out = []
    while True:
        page = hits(store, q, len(out))
        out.extend(h["url"] for h in page["results"])
        assert len(out) == len(set(out)), ("pagination overlap", q)
        if not page["has_more"]:
            assert len(out) == page["candidates"], q
            return out
        assert page["results"], ("empty intermediate page", q)


def snapshot(store):
    queries = (
        'catalog', '"north aurora"', '"pulse pulse"', 'cloud*', 'intitle:"radar report"',
        'inurl:atlas', 'intitle:climate inurl:maps', '("north aurora" OR optics) -sidereal',
        'catalog NOT (radar OR seismic)', 'catalog site:d1.science.example lang:ar',
        'pulse tier:compact filetype:html after:2023-12-01 before:2024-01-01',
        'CAFE manana', '"الطاقة الشمسية"', '観測所', 'clouds OR cloudburst', 'cloud* -clouds',
    )
    result = {q: set(urls(store, q)) for q in queries}
    assert all(result.values()), [q for q, v in result.items() if not v]
    assert not urls(store, '"tailpiece frontpage"'), "phrase crossed a field boundary"
    assert all("aurora" not in h["snippet"] for h in hits(store, '"north aurora"')["results"])
    result["ordering"] = urls(store, "obsidian")
    result["suggest"] = cli(store, "suggest", "find clo")["suggestions"]
    assert "find cloudburst" in result["suggest"]
    hybrid = hits(store, "radar", vector=True)
    assert hybrid["semantic"]
    result["hybrid"] = {hit["url"] for hit in hybrid["results"]}
    return result


def seal(store):
    cli(store, "pack")
    assert cli(store, "check")["integrity"] == "ok"
    with closing(sqlite3.connect(store / "sift.sqlite3")) as db:
        # One row per pending document. Reading the ordinary shadow table
        # also works when Python's SQLite predates FTS5 contentless_delete.
        assert db.execute("SELECT count(*) FROM fts_docsize").fetchone()[0] == 0
        assert db.execute("SELECT count(*) FROM packed_blocks").fetchone()[0] > 0


def compare(store, expected):
    actual = snapshot(store)
    for q, rows in expected.items():
        assert actual[q] == rows, (q, actual[q], rows)


def main(root):
    store = root / "db"
    rows = [document(i) for i in range(144)]
    assert ingest(store, *rows)["indexed"] == len(rows)
    expected = snapshot(store)
    assert expected["ordering"] == [rows[0]["url"], rows[1]["url"]]
    assert len(expected["catalog"]) == len(rows)
    assert len(expected['"north aurora"']) == 21
    # Keep a small mutable FTS reference while testing mixed generations.
    reference = root / "reference"
    shutil.copytree(store, reference)
    # Simulate the pre-segment v2 directory with an existing FTS5 tail.
    # A read-only search must work before the first schema upgrade.
    legacy = root / "legacy"
    shutil.copytree(store, legacy)
    with closing(sqlite3.connect(legacy / "sift.sqlite3")) as db:
        db.executescript("""
            DROP TRIGGER packed_new;
            DROP TRIGGER packed_removed;
            DROP TABLE packed_routes;
            DROP TABLE packed_cost;
            DROP TABLE packed_shared;
            DROP TABLE packed_dead;
            DROP TABLE packed_blocks;
            DROP TABLE packed_maps;
            DROP TABLE packed_segments;
            DROP TABLE packed_state;
            PRAGMA user_version=2;
        """)
    assert urls(legacy, "obsidian") == expected["ordering"]
    assert cli(legacy, "bench", "--iterations", "1")["queries"]
    seal(legacy)
    assert urls(legacy, "obsidian") == expected["ordering"]
    seal(store)
    compare(store, expected)

    for path in (reference, store):
        removed = rows[2]["url"]
        assert cli(path, "remove", removed)["removed"]
        assert ingest(path, rows[2])["blocked"] == 1
        assert not urls(path, "xanthophyll")
        assert not cli(path, "suggest", "xanth")["suggestions"]
        assert cli(path, "unblock", removed)["unblocked"]
        assert ingest(path, rows[2])["indexed"] == 1
        updated = dict(rows[3], text="catalog azure cobalt", timestamp=1_800_000_000)
        alias = dict(rows[4], url="https://mirror.example/copy")
        counts = ingest(path, updated, alias, document(144))
        assert (counts["updated"], counts["duplicate"], counts["indexed"]) == (1, 1, 1)
        assert ingest(path, rows[3])["duplicate"] == 1
        assert not urls(path, "vermilion")
        assert urls(path, '"azure cobalt"') == [updated["url"]]
        assert cli(path, "stats")["documents"] == len(rows) + 1
        assert cli(path, "check")["integrity"] == "ok"

    mixed = snapshot(reference)
    compare(store, mixed)
    seal(store)
    compare(store, mixed)
    assert not urls(store, "vermilion")
    assert urls(store, '"azure cobalt"') == [rows[3]["url"]]
    bad = root / "corrupt"
    shutil.copytree(store, bad)
    with closing(sqlite3.connect(bad / "sift.sqlite3")) as db:
        assert db.execute("UPDATE packed_blocks SET data=zeroblob(length(data))").rowcount > 0
        db.commit()
    cli(bad, "check", reject=True)
    assert cli(store, "check")["integrity"] == "ok"
    print("Packed checks passed for full, mixed, repacked and corrupt stores")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-packed-") as temp:
        main(Path(temp))
