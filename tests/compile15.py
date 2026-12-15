"""Cross-process checks of streaming compilation without a reference index."""
from contextlib import closing
import gzip
import json
import math
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


ACTIVE = {"SIFT_CHAMPIONS": "1"}
PROOFS = ACTIVE | {"SIFT_PROOFS": "1"}
SPARSE = {"SIFT_IMPACT_EXACT": "1", "SIFT_IMPACT_POSTINGS_BYTES": "32"}
COMPILE = ("--impact", "--target-page-bytes", "256", "--premium-percent", "0", "compile")


def corpus():
    # Keep query words past the ordinary sparse prefix. Arabic and the accented
    # character make byte and character offsets diverge before the target.
    prefix = ["أرشيف", "café", *(f"v{n}" for n in range(100))]
    for i in range(48):
        tokens = [*prefix, f"page{i}"]
        if i < 10:
            tokens += ["violet"] * (1 + i % 4)
        if 7 <= i < 19:
            tokens += ["indigo"] * (1 + i % 3)
        if i % 5 == 0:
            tokens += ["quartz"]
        if 20 <= i < 26:
            tokens += ["violet", "indigo", "slate"] * (1 + i % 2)
        if 26 <= i < 30:
            # Same words, different adjacency.
            tokens += ["slate", "indigo", "violet"]
        if 30 <= i < 34:
            tokens += ["غيث", "ندى", "diamond"] + ["diamond"] * (i % 3)
        if 38 <= i < 40:
            tokens += ["غيث", "shale"]
        if 44 <= i < 48:
            tokens += ["ندى", "shale"]
        title = "Violet review" if 34 <= i < 38 else "Report"
        directory = "indigo" if 40 <= i < 44 else "page"
        yield dict(url=f"https://fixture.example/{directory}/{i}", title=f"{title} {i}",
                   lang="ar" if 30 <= i < 34 else "en", text=" ".join(tokens),
                   quality=0.5, timestamp=1700000000)


def urls(page):
    return [hit["url"] for hit in page["results"]]


def wet_record(doc):
    body = doc["text"].encode("utf-8")
    fields = ["WARC/1.0", "WARC-Type: conversion", "WARC-Target-URI: " + doc["url"],
              "WARC-Date: 2023-11-14T22:13:20Z", "Content-Type: text/plain",
              f"Content-Length: {len(body)}", "", ""]
    return "\r\n".join(fields).encode("ascii") + body + b"\r\n\r\n"


def test(root, exe):
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}

    def call(store, *args, flags=None, fail=False, stdin=None):
        p = subprocess.run([exe, "--dir", root / store, *args], input=stdin,
                           env=env | (flags or {}), capture_output=True, timeout=90)
        err = p.stderr.decode("utf-8", "replace")
        if fail:
            assert p.returncode > 0 and "panicked" not in err, (args, err)
            return
        assert p.returncode == 0, (args, err)
        return json.loads(p.stdout)

    def search(q, *, store="compiled", flags=ACTIVE, strict=False, limit=64, offset=0):
        opts = ["--evidence-only"] if strict else []
        return call(store, "search", "--lexical", "--limit", str(limit),
                    "--offset", str(offset), *opts, "--", q, flags=flags)

    docs = list(corpus())
    data = b"".join(json.dumps(d, ensure_ascii=False).encode("utf-8") + b"\n" for d in docs)
    path = root / "input.jsonl"
    path.write_bytes(data)
    args = (*COMPILE, path, "--tier", "auto", "--terms", "8192")
    # Compile before any complete index exists, then reopen in a fresh process.
    report = call("compiled", *args, flags=SPARSE)["compiler"]
    assert 0 < report["payload_bytes"] <= report["budget_bytes"], report
    assert report["documents"] == len(docs) and report["reference_store"] is False
    assert report["script_quotas"] and report["terms"] == report["selected"]
    assert report["payload_bytes"] == sum(report[k] for k in (
        "term_bytes", "phrase_bytes", "field_bytes", "metadata_bytes"
    )) + report["evidence"]["payload_bytes"]
    assert path.read_bytes() == data
    assert call("compiled", "check")["integrity"] == "ok"

    dbpath = root / "compiled" / "sift.sqlite3"
    with closing(sqlite3.connect(dbpath)) as db:
        keys = {r[0] for r in db.execute("SELECT term FROM packed_champions")}
        required = {"violet", "indigo", "slate", "diamond", "غيث", ":1violet", ":2indigo",
                    "^violet indigo", "^violet indigo slate"}
        assert required <= keys, required - keys

    call("compiled", *args, flags=SPARSE, fail=True)
    assert path.read_bytes() == data and dbpath.is_file()
    # Failure after ingest must not publish the staging directory.
    call("tiny", *args, "--supplement-bytes", "1", flags=SPARSE, fail=True)
    assert not (root / "tiny").exists() and not list(root.glob(".tiny.compile-*"))
    call("control", "import", path, "--tier", "full")
    call("control", "pack")

    either = "violet OR indigo"
    queries = [either, "indigo AND violet", "violet indigo", "-quartz violet", "indigo NOT slate",
               "(violet AND indigo) OR quartz", "(indigo OR quartz) AND violet",
               "violet OR (indigo -slate)", "intitle:violet", "inurl:indigo",
               '"violet indigo"', '"violet indigo slate"', '"slate indigo violet"',
               "غيث", "غيث AND ندى", "غيث OR ندى", "ندى -غيث", "diamond"]
    for q in queries:
        expected = search(q, store="control", flags={})
        actual = search(q)
        assert urls(actual) and urls(actual) == urls(expected), (q, urls(actual), urls(expected))
        for a, b in zip(actual["results"], expected["results"]):
            # Freshness depends on the wall clock in each process.
            assert math.isclose(a["score"], b["score"], rel_tol=1e-7), (q, a, b)
    assert len(urls(search('"violet indigo slate"'))) == 6
    assert len(urls(search("intitle:violet"))) == len(urls(search("inurl:indigo"))) == 4

    ordered = urls(search(either))
    for start in range(0, len(ordered) + 7, 7):
        page = search(either, limit=7, offset=start)
        assert urls(page) == ordered[start:start + 7]
        assert page["has_more"] == (start + 7 < len(ordered))

    original = {d["url"]: d["text"].encode("utf-8") for d in docs}
    verified = search("diamond", flags=PROOFS, strict=True)
    full = search("diamond", store="control", flags={}, strict=True)
    assert urls(verified) == urls(full) and len(urls(full)) == 4
    for hit, ref in zip(verified["results"], full["results"]):
        proof = hit["evidence"]
        assert proof["body_digest"] == ref["evidence"]["body_digest"]
        assert proof["spans_cover_query"] and proof["match_field"] == "body"
        assert any("diamond" in x["text"].split() for x in proof["spans"])
        for span in proof["spans"]:
            start, end = span["start_byte"], span["end_byte"]
            body = original[hit["url"]]
            assert 0 <= start < end <= len(body) and body[start:end] == span["text"].encode("utf-8")
    assert not urls(search("intitle:violet", flags=PROOFS, strict=True))

    mapping = root / "entities.json"
    mapping.write_text(json.dumps({"جوهرة": ["diamond"]}), encoding="utf-8")
    expand = ACTIVE | {"SIFT_EXPAND": "1", "SIFT_ENTITY_ALIASES": str(mapping)}
    for q in ("diamnod", "جوهرة"):
        assert not urls(search(q))
        assert set(urls(search(q, flags=expand))) == set(urls(full)), q
        # Quotes, wildcard prefixes and metadata filters keep literal spellings.
        for literal in (f'"{q}"', f"{q}*", f"{q} site:fixture.example"):
            assert not urls(search(literal, flags=expand)), literal
    assert set(urls(search("diamnod OR violet", flags=expand))) == set(urls(search("diamond OR violet")))

    # Recompile from a nonseekable stream with separate budgets switched off.
    cap = 131072
    lean = call("lean", *COMPILE, "-", "--format", "jsonl", "--tier", "auto",
                "--supplement-bytes", str(cap), "--phrase-bytes", "0", "--evidence-bytes", "0",
                "--global-vocab", stdin=data, flags=SPARSE)["compiler"]
    assert lean["budget_bytes"] == cap and 0 < lean["payload_bytes"] <= cap
    assert not lean["script_quotas"] and lean["phrase_bytes"] == lean["evidence"]["payload_bytes"] == 0
    assert urls(search(either, store="lean")) == ordered
    with closing(sqlite3.connect(root / "lean" / "sift.sqlite3")) as db:
        assert not db.execute("SELECT 1 FROM packed_champions WHERE substr(term,1,1) IN ('!', '^')").fetchone()

    deep = call("deep", *args, "--vacuum", "--deep-evidence", flags=SPARSE)["compiler"]
    assert deep["deep_evidence"] and deep["live_bytes"] > 0
    assert urls(search("diamond", store="deep", flags=PROOFS, strict=True)) == urls(full)
    layered = call("layered", *COMPILE, path, "--tier", "auto", "--terms", "1",
                   "--tail-terms", "5", "--script-tail", "512", "--deep-evidence",
                   "--layered-evidence", flags=SPARSE)["compiler"]
    assert layered["layered_evidence"] and layered["script_tail_candidates"] > 0
    assert urls(search("غيث", store="layered")) == urls(search("غيث", store="control", flags={}))
    call("unlayered", *args, "--layered-evidence", flags=SPARSE, fail=True)

    pooled = call("pooled", *COMPILE, path, "--tier", "auto", "--terms", "1",
                  "--tail-terms", "1024", "--evidence-bytes", "0", flags=SPARSE)["compiler"]
    assert pooled["terms"] == 1 and pooled["tail_terms"] > 96
    assert pooled["tail_postings"] > pooled["tail_terms"] and pooled["tail_bytes"] > 0
    assert pooled["payload_bytes"] <= pooled["budget_bytes"]
    for q in ["diamond", "غيث", "violet AND indigo", "غيث OR ندى", "violet -indigo", "v99"]:
        assert urls(search(q, store="pooled")) == urls(search(q, store="control", flags={})), q
    assert not urls(search("diamand", store="pooled"))
    with closing(sqlite3.connect(root / "pooled" / "sift.sqlite3")) as db, db:
        assert db.execute("UPDATE packed_champions SET payload=x'00' WHERE term GLOB '~*'").rowcount >= 2
    call("pooled", "search", "--lexical", "--", "diamond", flags=ACTIVE, fail=True)

    # A disposable, valid gzip WET fixture ensures this is the compiler's
    # rejection of deletion, independent of JSONL's own discard restriction.
    wet = root / "input.wet.gz"
    packed = gzip.compress(b"".join(wet_record(d) for d in docs))
    wet.write_bytes(packed)
    call("deny", *COMPILE, wet, "--format", "wet", "--discard-wet", fail=True)
    assert wet.read_bytes() == packed and not (root / "deny").exists()
    converted = call("converted", *COMPILE, wet, "--format", "wet", flags=SPARSE)
    assert converted["compiler"]["documents"] == len(docs) and wet.read_bytes() == packed
    assert set(urls(search("diamond", store="converted"))) == set(urls(full))

    # Offline corruption must produce an ordinary error in a new reader.
    with closing(sqlite3.connect(dbpath)) as db, db:
        changed = db.execute("UPDATE packed_champions SET payload=x'00' WHERE term='violet'")
        assert changed.rowcount == 1
    call("compiled", "search", "--lexical", "--", "violet", flags=ACTIVE, fail=True)
    print("Streaming compiler, exact scores, phrases, evidence, budget and corruption checks passed.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        test(Path(tmp), Path(sys.argv[1]).resolve())
