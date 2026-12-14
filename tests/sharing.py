"""Verify shared passages against the original, unsealed FTS5 index."""
from contextlib import closing
from math import isclose
from pathlib import Path
import random
import runpy
import shutil
import sqlite3
import tempfile


# Keep the CLI environment, query limits and integrity checks identical to
# packed.py. run_path also works with Python's isolated (-I) mode.
helpers = runpy.run_path(str(Path(__file__).with_name("packed.py")))
cli, ingest, hits, seal = (helpers[k] for k in ("cli", "ingest", "hits", "seal"))


def template():
    # A regional bulletin republishes an ordered catalogue of station IDs.
    # Distinct terms make the repeated material expensive as plain postings.
    stations = random.Random(712).sample(range(10_000, 100_000), 1024)
    words = ["tidewater", "registry", "lists", "the", "following", "stations"]
    words.extend(f"g{n}" for n in stations)
    words[510:514] = ["annual", "blue", "estuary", "survey"]
    words[760:764] = ["residual", "echo", "echo", "echo"]
    words.extend(["all", "readings", "independently", "verified"])
    return words


TEMPLATE = template()
# Longer than a shared chunk but below the public 2,048-byte query limit.
# Even a one-token edit in the middle must prevent a match.
BOUNDARY = '"' + " ".join(TEMPLATE[385:650]) + '"'


def bulletin(i):
    scope = "coastal" if i % 2 == 0 else "inland"
    category = "atlas" if i % 3 else "reports"
    shore = "upstream" if i % 4 else "downstream"
    section = "preliminary" if i % 5 else "final"
    # Move the common sequence to different offsets, edit a single word in
    # some copies and include it twice in a few documents.
    intro = f"Notice stationkey{i} " + "daily " * (i % 7) + shore
    body = " ".join(TEMPLATE)
    if i % 6 == 1:
        body = body.replace("blue estuary", "blue lagoon")
    if i % 8 == 0:
        body += "\n" + body
    return dict(url=f"https://district{i}.bulletins.example/{category}/{i}.html",
                title=f"Bulletin {scope} dispatch {i}", lang="en", tier="compact",
                description=f"District {i} summary",
                text=f"{intro}\n{body}\n{section} edition filing{i} endnote",
                timestamp=1_700_000_000, quality=0.3 + i / 200)


def snapshot(store):
    queries = (
        "tidewater", TEMPLATE[311], "stationkey0", "stationkey1", "restored",
        '"upstream tidewater registry"', '"independently verified final"',
        '"verified tidewater registry"', '"blue estuary survey"',
        '"blue lagoon survey"', '"echo echo echo"', "lagoo*",
        BOUNDARY,
        'intitle:coastal inurl:atlas "blue estuary" tier:compact',
        '("blue lagoon" OR "verified final") NOT intitle:coastal',
        'tidewater site:district9.bulletins.example',
        '"endnote bulletin"',
    )
    results = {}
    for query in queries:
        page = hits(store, query)
        rows = page["results"]
        scores = {r["url"]: r["score"] for r in rows}
        assert not page["has_more"] and len(scores) == len(rows) == page["candidates"], query
        for row in rows:
            number = Path(row["url"]).stem
            assert row["tier"] == "compact" and row["snippet"] == f"District {number} summary"
            assert row["title"].endswith(f"dispatch {number}")
        results[query] = scores
    assert not results['"endnote bulletin"'], "phrase escaped the body into the title"
    return results


def compare(store, expected):
    actual = snapshot(store)
    for query, scores in expected.items():
        assert actual[query].keys() == scores.keys(), (query, actual[query].keys() ^ scores.keys())
        # Repeated appearances must affect term frequency even though their
        # postings are shared. Allow for small differences in freshness time.
        if query in ("tidewater", TEMPLATE[311], '"echo echo echo"', '"blue estuary survey"'):
            for url, score in scores.items():
                assert isclose(actual[query][url], score, rel_tol=1e-6), (query, url, score, actual[query][url])


def main(root):
    store, reference, damaged = (root / d for d in ("data", "fts", "damaged"))
    docs = [bulletin(i) for i in range(64)]
    alias = dict(docs[7], url="https://mirror.example/copy", title="Mirror copy")
    counts = ingest(store, *docs, alias)
    assert (counts["indexed"], counts["duplicate"]) == (64, 1), counts
    assert cli(store, "stats")["index"]["pending_documents"] == len(docs)
    expected = snapshot(store)
    assert len(expected["tidewater"]) == 64
    assert len(expected['"upstream tidewater registry"']) == 48
    assert len(expected['"independently verified final"']) == 13
    assert len(expected['"verified tidewater registry"']) == 8
    assert len(expected['"blue lagoon survey"']) == 11
    assert len(expected['"blue estuary survey"']) == 53
    assert expected[BOUNDARY].keys() == expected['"blue estuary survey"'].keys()
    assert all(matches for q, matches in expected.items() if q not in ("restored", '"endnote bulletin"'))
    seal(store)
    compare(store, expected)

    # Corruption must not silently turn shared terms into false negatives.
    shutil.copytree(store, damaged)
    with closing(sqlite3.connect(damaged / "sift.sqlite3")) as db:
        assert db.execute("DELETE FROM packed_shared").rowcount == 1
        db.commit()
    cli(damaged, "check", reject=True)

    # Retire the first document, replace the second with unrelated prose,
    # and add one template-bearing record in the writable tail.
    replacement = dict(docs[1], text="A restored habitat", timestamp=1_800_000_000)
    assert cli(store, "remove", docs[0]["url"])["removed"]
    report = ingest(store, replacement, bulletin(64), docs[0])
    assert (report["updated"], report["indexed"], report["blocked"]) == (1, 1, 1)
    assert cli(store, "check")["integrity"] == "ok"
    # Rebuild the oracle from live documents only. FTS5 contentless deletes
    # can leave the old document lengths in SQLite's internal BM25 average.
    assert ingest(reference, *docs[2:], replacement, bulletin(64))["indexed"] == 64
    mixed = snapshot(reference)
    assert not mixed["stationkey0"] and not mixed["stationkey1"]
    assert list(mixed["restored"]) == [docs[1]["url"]]
    assert len(mixed["tidewater"]) == 63
    compare(store, mixed)
    seal(store)
    compare(store, mixed)
    print("Shared-passage checks passed for exact positions, edits, removals and corruption")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sift-sharing-") as temp:
        main(Path(temp))
