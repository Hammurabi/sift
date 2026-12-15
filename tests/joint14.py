"""Cross-process regression tests for joint postings and supplemental evidence."""
import json
import math
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile


CHAMPIONS = {"SIFT_CHAMPIONS": "1"}
PROOFS = CHAMPIONS | {"SIFT_PROOFS": "1"}


def corpus():
    # The mixed alphanumeric words consume the impact budget before any
    # queried word. The Unicode prefix makes byte and character offsets differ.
    filler = [f"v{n}" for n in range(100)]
    for i in range(64):
        terms = ["archive", f"page{i}", "مدونة", *filler, "café"]
        if i < 6:
            terms += ["violet"] * 6
        elif i < 12:
            terms += ["indigo"] * 6
        elif i < 16:
            terms += ["violet", "indigo"] * (3 if i == 12 else 1)
        if i in (0, 1, 4, 8, 10, 12, 17, 21, 30, 31, 34, 41):
            terms.append("slate")
        if 19 <= i <= 25:
            terms.append("مطر")
        if 23 <= i <= 28:
            terms.append("غيوم")
        if 30 <= i <= 32:
            terms += ["نسيم"] + ["zephyr"] * (34 - i)
        if i == 33:
            terms.append("zephyrine")
        yield dict(url=f"https://fixture.example/doc{i}", title=f"Case {i}",
                   text=" ".join(terms), timestamp=1700000000, quality=0.5)


def urls(page):
    return [row["url"] for row in page["results"]]


def test(root, exe):
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}

    def call(store, *args, flags=None, fail=False):
        result = subprocess.run([exe, "--dir", root / store, *args], env=env | (flags or {}),
                                capture_output=True, encoding="utf8", timeout=90)
        if fail:
            assert result.returncode > 0 and "panicked" not in result.stderr, (args, result.stderr)
            return
        assert result.returncode == 0, (args, result.stderr)
        return json.loads(result.stdout)

    def search(query, flags=None, *, store="compact", strict=False, limit=64, offset=0):
        opts = ["--evidence-only"] if strict else []
        return call(store, "search", "--lexical", "--limit", str(limit), "--offset",
                    str(offset), *opts, "--", query, flags=flags)

    docs = list(corpus())
    source = root / "input.jsonl"
    source.write_text("".join(json.dumps(doc) + "\n" for doc in docs), encoding="utf8")
    call("teacher", "import", source, "--tier", "full")
    call("teacher", "pack")
    call("compact", "--impact", "--target-page-bytes", "256", "--premium-percent", "0",
         "import", source, flags={"SIFT_IMPACT_EXACT": "1", "SIFT_IMPACT_POSTINGS_BYTES": "32"})
    call("compact", "pack")

    either = "violet OR indigo"
    both = "violet AND indigo"
    winner = docs[12]["url"]
    for word in ("violet", "indigo"):
        top = urls(search(word, store="teacher", limit=3))
        assert len(top) == 3 and winner not in top, (word, top)
    expected = urls(search(either, store="teacher"))
    assert len(expected) == 16 and expected[0] == winner, expected
    assert not urls(search(either)) and not urls(search("zephyr"))

    build = ("champions", root / "teacher", "--terms", "512", "--keep", "3", "--reference-scores")
    call("compact", *build)
    assert winner not in urls(search(either, CHAMPIONS))
    assert not urls(search("violet -indigo", CHAMPIONS))

    call("compact", *build, "--joint-bytes", "500000", "--evidence-bytes", "400000")
    assert not urls(search(either))
    for query in (either, both, "indigo violet", "violet -indigo", "-violet indigo",
                  "violet NOT slate", "violet -indigo -slate", "مطر OR غيوم", "مطر AND غيوم"):
        full = search(query, store="teacher")
        compact = search(query, CHAMPIONS)
        assert urls(full) and urls(compact) == urls(full), (query, urls(compact), urls(full))
        for left, right in zip(compact["results"], full["results"]):
            # Freshness depends on the wall clock in each process.
            assert math.isclose(left["score"], right["score"], rel_tol=1e-7), (query, left, right)

    for offset in (0, 5, 10, 15, 20):
        page = search(either, CHAMPIONS, limit=5, offset=offset)
        assert urls(page) == expected[offset:offset + 5], (offset, urls(page))
        assert page["has_more"] == (offset + 5 < len(expected))

    # Each expression would return a missing body term if expanded blindly.
    for query in ("intitle:violet", "inurl:indigo", "violet*", '"violet indigo"',
                  '"violet"', "violet site:fixture.example", "violet -unseen"):
        assert not urls(search(query)) and not urls(search(query, CHAMPIONS)), query
    filtered = "archive site:fixture.example"
    assert len(urls(search(filtered))) == len(docs)
    assert urls(search(filtered, CHAMPIONS)) == urls(search(filtered))

    for flags in (None, CHAMPIONS, {"SIFT_PROOFS": "1"}):
        assert not urls(search("zephyr", flags, strict=True))
    teacher = search("zephyr", store="teacher", strict=True)
    strict = search("zephyr", PROOFS, strict=True)
    originals = {d["url"]: d["text"].encode() for d in docs}
    assert len(urls(teacher)) == 3 and urls(strict) == urls(teacher), urls(strict)
    for row, original in zip(strict["results"], teacher["results"]):
        proof = row["evidence"]
        assert proof["body_digest"] == original["evidence"]["body_digest"]
        assert proof["match_field"] == "body" and proof["spans_cover_query"]
        assert any("zephyr" in span["text"].split() for span in proof["spans"])
        for span in proof["spans"]:
            start, end = span["start_byte"], span["end_byte"]
            body = originals[row["url"]]
            assert 0 <= start < end <= len(body) and body[start:end] == span["text"].encode()
    for offset in range(3):
        page = search("zephyr", PROOFS, strict=True, limit=1, offset=offset)
        assert urls(page) == urls(teacher)[offset:offset + 1]
        assert page["has_more"] == (offset < 2)
    for query in ('"zephyr"', "zephyr*", "intitle:zephyr", "zephyr site:fixture.example"):
        assert not urls(search(query, PROOFS, strict=True)), query

    # A generation mismatch must disable both supplements while rows still exist.
    db = sqlite3.connect(root / "compact" / "sift.sqlite3")
    try:
        version = db.execute("SELECT visible FROM sift_mutation WHERE id=1").fetchone()[0]
        with db:
            db.execute("UPDATE sift_mutation SET visible=? WHERE id=1", (~version,))
        assert not urls(search(either, CHAMPIONS))
        assert not urls(search("zephyr", PROOFS, strict=True))
        with db:
            db.execute("UPDATE sift_mutation SET visible=? WHERE id=1", (version,))
    finally:
        db.close()
    assert urls(search(either, CHAMPIONS)) == expected

    # Truncate each supplement independently in a disposable, offline copy.
    def damage(store, prefix):
        shutil.copytree(root / "compact", root / store)
        db = sqlite3.connect(root / store / "sift.sqlite3")
        try:
            with db:
                changed = db.execute("UPDATE packed_champions SET payload=substr(payload,1,1) "
                                     "WHERE substr(term,1,1)=?", (prefix,))
                assert changed.rowcount > 0
        finally:
            db.close()

    damage("damaged", "$")
    assert not urls(search(either, store="damaged"))
    for query in (either, "violet -indigo"):
        call("damaged", "search", "--lexical", "--", query, flags=CHAMPIONS, fail=True)
    damage("badproof", "!")
    assert urls(search("zephyr", CHAMPIONS, store="badproof")) == urls(teacher)
    call("badproof", "search", "--lexical", "--evidence-only", "--", "zephyr",
         flags=PROOFS, fail=True)

    # Compile a position-sensitive view after testing the default fallback.
    built = call("compact", *build, "--joint-bytes", "500000", "--phrase-bytes", "150000",
                 "--evidence-bytes", "400000")
    assert built["phrases"]["pairs"] > 0
    assert built["phrases"]["payload_bytes"] <= 150000
    for q in ('"violet indigo"', '"indigo indigo"', '"مطر غيوم"', '"نسيم zephyr"'):
        page = search(q, CHAMPIONS)
        expected_phrase = search(q, store="teacher")
        assert urls(page) and urls(page) == urls(expected_phrase), (q, urls(page), urls(expected_phrase))
        for left, right in zip(page["results"], expected_phrase["results"]):
            assert math.isclose(left["score"], right["score"], rel_tol=1e-7)
    # Reversed order occurs in a single document and cannot be inferred
    # from the cached forward pair, even though AND has multiple hits.
    assert len(urls(search('"indigo violet"', store="teacher"))) == 1
    assert not urls(search('"indigo violet"', CHAMPIONS))
    assert not urls(search('intitle:"violet indigo"', CHAMPIONS))
    assert not urls(search('"violet indigo" site:fixture.example', CHAMPIONS))
    quoted = search('"نسيم zephyr"', PROOFS, strict=True)
    assert urls(quoted) == urls(search('"نسيم zephyr"', store="teacher", strict=True))
    for hit in quoted["results"]:
        assert hit["evidence"]["exact_phrase_verified"]
        assert hit["evidence"]["source"] == "reference_passage"
    damage("badphrase", "^")
    call("badphrase", "search", "--lexical", "--", '"violet indigo"', flags=CHAMPIONS, fail=True)

    call("compact", "remove", winner)
    assert not urls(search(either, CHAMPIONS))
    assert not urls(search('"violet indigo"', CHAMPIONS))
    assert not urls(search("zephyr", PROOFS, strict=True))
    call("compact", *build, fail=True)
    assert call("compact", "check")["integrity"] == "ok"
    print("Joint ranking, exclusions, Unicode evidence, pagination and invalidation passed.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        test(Path(tmp), Path(sys.argv[1]).resolve())
