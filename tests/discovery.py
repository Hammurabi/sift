"""CLI checks for an opt-in discovery writer and both posting readers."""
from contextlib import closing
import json
from pathlib import Path
import runpy
import sqlite3
import tempfile


helpers = runpy.run_path(str(Path(__file__).with_name("packed.py")))
cli, seal = helpers["cli"], helpers["seal"]
OPTIONS = ("--discovery", "--target-page-bytes", "640", "--premium-percent", "3",
           "--token-compression")


def ingest(root, docs, options=OPTIONS):
    raw = "".join(json.dumps(doc, ensure_ascii=False) + "\n" for doc in docs)
    return cli(root, "import", "-", "--format", "jsonl", *options, data=raw.encode())


def identity(root):
    with closing(sqlite3.connect(root / "sift.sqlite3")) as db:
        return {url: (uid, digest, kind) for url, uid, digest, kind in db.execute(
            "SELECT url,id,lower(hex(digest)),discovery FROM docs")}


def search(root, q, strict=False):
    flag = "--evidence-only" if strict else "--evidence"
    return cli(root, "search", q, "--lexical", flag)["results"]


def exercise(root):
    a = dict(url="https://origin.example/hiddenpath", title="Particle physics",
             text="neutrino " + "of " * 500 + "AX-7942 2026",
             quality=0.54, timestamp=1794240000)
    b = dict(url="https://target.example/method", title="Ocean observatory", lang="ar",
             text="مختبر البحر والقياسات العلمية عام ٢٠٢٦",
             quality=0.55, timestamp=1794240000)
    a["links"] = [b["url"]]
    pinned = dict(url="https://pinned.example/unabridged", title="Explicit",
                  text="unabridged " + "secret " * 500 + "paper", tier="full",
                  timestamp=1794240000)
    records = [a, b, pinned]
    assert ingest(root, records)["indexed"] == 3
    original = identity(root)
    assert [original[d["url"]][2] for d in records] == [1, 1, 0]
    assert cli(root, "stats")["density"]["discovery_documents"] == 2
    assert cli(root, "rank")["edges"] == 1
    source = cli(root, "inspect", a["url"])
    target = cli(root, "inspect", b["url"])
    assert source["seo"] > 0 and target["pagerank"] > source["pagerank"]
    for phase in ("pending", "packed"):
        if phase == "packed":
            seal(root)
        # Both features remain searchable. The intervening source words
        # cannot be silently collapsed into a phrase.
        assert search(root, "neutrino 7942")[0]["url"] == a["url"]
        assert search(root, "2026")[0]["url"] == a["url"]
        assert not search(root, '"neutrino AX"')
        assert not search(root, "inurl:hiddenpath")
        assert search(root, "inurl:origin")[0]["url"] == a["url"]
        assert search(root, 'intitle:"Particle physics"')[0]["url"] == a["url"]
        assert not search(root, "intitle:Particle", True)
        assert search(root, '"secret paper"')[0]["url"] == pinned["url"]
        hit = search(root, '"مختبر البحر"', True)[0]
        proof = hit["evidence"]
        assert proof["spans_cover_query"] and proof["exact_phrase_verified"]
        assert proof["body_digest"].lower() == original[b["url"]][1]
        assert hit["url"] == b["url"] and hit["title"] == b["title"]
        assert hit["snippet"] and "\uf8ff" not in hit["snippet"]
        assert proof["spans"] and all(s["text"] in b["text"] for s in proof["spans"])

    ingest(root, [dict(d, timestamp=d["timestamp"] + 1) for d in records])
    assert identity(root) == original
    # The same source under ordinary mode restores every posting, and its
    # digest must not depend on retained text or tokenizer configuration.
    a["timestamp"] += 2
    ingest(root, [a], ())
    assert identity(root)[a["url"]][1:] == (original[a["url"]][1], 0)
    assert search(root, "inurl:hiddenpath")[0]["url"] == a["url"]
    a.update(text="replacement laboratory telemetry", timestamp=a["timestamp"] + 1)
    ingest(root, [a])
    assert not search(root, "7942") and search(root, "telemetry", True)
    assert cli(root, "remove", a["url"])["removed"]
    assert cli(root, "stats")["density"]["discovery_documents"] == 1
    seal(root)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        exercise(Path(temp) / "store")
    print("Discovery search, evidence, rank, policy changes and removals passed")
