"""End-to-end graph, ranking, pipe and cleanup checks using the release CLI."""
import gzip
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

engine = Path(sys.argv[1]).resolve(strict=True)
project = Path(__file__).resolve().parents[1]
env = {k:v for k,v in os.environ.items() if not k.startswith("SIFT_")}
with tempfile.TemporaryDirectory() as temp:
    root = Path(temp)
    store = root / "db"

    def call(*args, data=None):
        return json.loads(subprocess.check_output(
            [engine,"--dir",store,*args],input=data,env=env,timeout=60))

    sample = project / "docs" / "graph.jsonl"
    assert call("import",sample)["indexed"] == 4
    report = call("rank","--iterations","50")
    assert report["edges"] == 4, report
    print("Graph",report)
    url = "https://energy.example/storage"
    first = call("inspect",url)
    print("Authority",first["pagerank"],"SEO",first["seo"])
    assert first["pagerank"] > 0 and first["seo"] > 0
    assert call("import",sample)["updated"] == 4
    repeated = call("inspect",url)
    assert repeated["id"] == first["id"] and repeated["pagerank"] == first["pagerank"]
    normal = call("search","storage","--lexical")
    explore = call("search","storage","--lexical","--explore")
    assert explore["results"][0]["id"] == normal["results"][0]["id"]
    assert len(explore["results"]) == 4
    text = b"A small WET article on auroras and polar winters."
    record = b"WARC/1.1\r\nWARC-Type: conversion\r\nWARC-Target-URI: https://polar.example/winter\r\nContent-Length: " + str(len(text)).encode() + b"\r\n\r\n" + text + b"\r\n\r\n"
    blob = gzip.compress(record)
    assert call("import","-","--format","wet",data=blob)["indexed"]==1
    assert len(call("search","auroras")["results"])==1
    assert all(f.name.startswith("sift.sqlite3") for f in store.iterdir())
    file = root / "input.warc.wet.gz"
    file.write_bytes(blob)
    call("import",file,"--discard-wet","--limit","1")
    assert file.exists()
    assert call("import",file,"--discard-wet")["discarded_wet"] and not file.exists()
    assert call("check")["integrity"]=="ok"
    print("Stable reimport, search, Explore, WET pipe, partial retention and verified removal passed.")
