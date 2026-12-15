"""Paired delta test against the earlier 0.17a publisher on a fixed local collection.

Run with two release executables, previous first. This comparison uses temporary
files only and makes no HTTP requests. Each update starts at the same base.
"""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import random
import shutil
import sqlite3
import subprocess
from tempfile import TemporaryDirectory
import time
from contextlib import closing

PAGES = 43_520
WORDS = [f"word{i}" for i in range(1024)]
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}


def generate(path, count, edit=False, initial=False):
    first = 0 if initial else PAGES
    rng = random.Random(93 if edit else 170 + first)
    ids = rng.sample(range(PAGES), count) if edit else range(first, first + count)
    with path.open("w", encoding="utf-8") as out:
        for i in ids:
            marker = ("changed" if edit else "item") + str(i)
            row = dict(url=f"https://example.test/items/{i}", title=f"Report {i}",
                       text=f"stellar orbit field{i % 17} {marker} " + " ".join(rng.sample(WORDS, 32)),
                       lang="en", quality=.8, timestamp=(1800000000 if edit else 1700000000) + i)
            print(json.dumps(row), file=out)
    return marker, row["url"]


def run(binary, root, delta):
    source, base = root / "batch.jsonl", root / "base"

    def call(store, *args):
        start = time.monotonic()
        out = subprocess.check_output([binary, "--dir", store, "--ram-mib", "4096", *args],
                                      env=ENV, timeout=600)
        return json.loads(out), time.monotonic() - start

    def trial(store, count, edit=False, initial=False):
        marker, url = generate(source, count, edit, initial)
        ingest, seconds = call(store, "--balanced", "import", source, "--tier", "auto")
        assert ingest["updated" if edit else "indexed"] == count, ingest
        with closing(sqlite3.connect((store / "sift.sqlite3").as_uri() + "?mode=ro", uri=True)) as db:
            dirty = db.execute("SELECT COUNT(*) FROM atlas_pending").fetchone()[0]
            affected = db.execute("SELECT COUNT(*) FROM docs WHERE (id-1)/4096 IN "
                                  "(SELECT bucket FROM atlas_pending)").fetchone()[0]
        report, refresh = call(store, "atlas", "refresh")
        assert report["rebuilt_buckets"] == dirty
        assert report["documents"] == (PAGES if initial or edit else PAGES + count)
        if delta:
            assert report["compiled_documents"] == count, report
        assert call(store, "stats")[0]["atlas"]["pending_ranges"] == 0
        result, _ = call(store, "search", "--lexical", marker)
        assert result["engine"] == "atlas-balanced" and result["results"][0]["url"] == url
        return dict(changed=count, import_s=seconds, refresh_s=refresh, affected_rows=affected,
                    publication=report, input_sha256=sha256(source.read_bytes()).hexdigest())

    record = dict(binary_sha256=sha256(binary.read_bytes()).hexdigest(),
                  base=trial(base, PAGES, initial=True))
    for label, n, edit in [("append_1", 1, False), ("append_1000", 1000, False),
                           ("append_10000", 10000, False), ("replace_1000", 1000, True)]:
        trial_store = root / "trial"
        shutil.copytree(base, trial_store)
        record[label] = trial(trial_store, n, edit)
        print(label, record[label]["refresh_s"], flush=True)
        shutil.rmtree(trial_store)
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("previous", type=Path)
    parser.add_argument("current", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    opt = parser.parse_args()
    result = dict(pages=PAGES, ram_mib=4096)
    for name in ("previous", "current"):
        with TemporaryDirectory(prefix="sift-deltas-") as directory:
            result[name] = run(getattr(opt, name).resolve(strict=True), Path(directory), name == "current")
    for key in result["previous"]:
        if key != "binary_sha256":
            assert result["previous"][key]["input_sha256"] == result["current"][key]["input_sha256"]
    opt.output.write_text(json.dumps(result, indent=2, allow_nan=False) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
