"""Offline recovery, identity and ID continuity checks for the WET RAM importer."""
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


def capture(path, text, year=2025):
    body = text.encode("utf-8")
    return (f"WARC/1.0\r\nWARC-Type: conversion\r\n"
            f"WARC-Target-URI: https://example.test/{path}\r\n"
            f"WARC-Date: {year}-05-01T10:20:30Z\r\n"
            f"Content-Length: {len(body)}\r\n\r\n").encode() + body + b"\r\n\r\n"


def exercise(binary, root):
    def call(store, *args, data=b"", fail=False):
        result = subprocess.run([binary, "--dir", root/store, *args], input=data,
                                capture_output=True, timeout=120)
        if fail:
            assert result.returncode > 0 and b"panicked" not in result.stderr, result
            return
        assert result.returncode == 0, (args, result.stderr)
        return json.loads(result.stdout)

    stream = b"".join([capture("north", "Survey station on the north bank"),
                       capture("clone", "Survey station  on the north bank"),
                       capture("south", "الساحل الجنوبي للمحطة"),
                       capture("north#ref", "Estuary observation channel", 2026),
                       capture("north", "Oldest capture, ignored", 2023)])
    wet = ("--balanced", "--snapshot-swap", "--staged", "import", "-", "--format", "wet")
    ram = ("--ram-bootstrap", *wet)
    # Import flags are all on the same side of the subcommand. Clap
    # checks dependencies in the scope where each option is supplied.
    # The entire failed import must disappear even after complete batches.
    batch = b"".join(capture(str(i), f"Private report {i}") for i in range(1600))
    call("ram", *ram, data=batch + b"malformed\r\n", fail=True)
    call("ram", *ram, "--limit", "1", data=stream, fail=True)
    assert call("ram", "stats")["documents"] == 0
    assert not list((root/"ram").rglob("atlas.sft"))
    baseline = call("normal", *wet, data=stream)
    call("normal", "atlas", "refresh")
    actual = call("ram", *ram, data=stream)
    for k in ("submitted", "indexed", "duplicate", "updated", "stop"):
        assert actual[k] == baseline[k], (k, actual, baseline)
    assert actual["bootstrap"]["report"]["compiled_documents"] == 2, actual
    identity = call("ram", "check")["draft_identity"]
    assert identity == call("normal", "check")["draft_identity"]
    call("ram", *ram, data=stream, fail=True)
    assert call("ram", "check")["draft_identity"] == identity
    with closing(sqlite3.connect(root/"ram"/"sift.sqlite3")) as db:
        seq = db.execute("SELECT seq FROM sqlite_sequence WHERE name='docs'").fetchone()[0]
        for table in ("docs", "atlas_books", "atlas_feed"):
            assert not db.execute(f"SELECT 1 FROM {table} LIMIT 1").fetchone()
    assert call("ram", *wet, data=capture("new", "Estuary observation channel"))["duplicate"] == 1
    assert call("ram", *wet, data=capture("north", "Corundum deposits", 2027))["updated"] == 1
    assert call("ram", "atlas", "refresh")["compiled_documents"] == 1
    results = call("ram", "search", "--lexical", "corundum")["results"]
    assert len(results) == 1 and results[0]["id"] > seq, results
    assert call("ram", "check")["draft_documents"] == 2


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(work))
    print("Verified atomic WET bootstrap, replay identity, duplicate filtering and ID continuity.")
