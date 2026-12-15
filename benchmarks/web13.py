"""Replay the complete validation12 WET object and measure lexical URL survival.

Run on Linux with python3 -I benchmarks/web13.py target/release/sift.
Survival counts the full index's top ten URLs present in a compact prefix
for the same query. There are no relevance judgments for this archive.
"""
import argparse
from contextlib import redirect_stdout
import hashlib
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from validation11 import ENV, QUERIES, compare, overlap, rankings, shared


DEPTHS = (10, 25, 50, 100, 500, 1000)
IMPACT = ("--impact", "--target-page-bytes", "512")
PLANS = {
    "full": ((), {}),
    "impact512": (IMPACT, {}),
    "improved": (IMPACT, {"SIFT_GEOMETRY": "1", "SIFT_GROUP_TRIAL": "1",
                          "SIFT_IMPACT_EXACT": "1"}),
}
# Historical (id, URL, content digest) sequence from docs/evidence-0.12.json.
DOCS_SHA256 = "96120b169c1ce8a4a53d248b7069bf3992c0563f95050bfe6e98e8b1f2127b8d"
EXPECTED = dict(submitted=21261, indexed=20955, updated=0, duplicate=306,
                stop="complete", direct_pack=False)


def ingest(root, binary, stores):
    launchers, options = [], []
    for name, (flags, settings) in PLANS.items():
        # web.stream passes one clean environment to all importers.
        command = ["env", *(f"{k}={v}" for k, v in settings.items()), str(binary), "--staged"]
        launcher = root / f"run-{name}"
        launcher.write_text('#!/bin/sh\nexec ' + shlex.join(command) + ' "$@"\n')
        launcher.chmod(0o700)
        launchers.append(launcher)
        options.append(flags)
    start = time.monotonic()
    with redirect_stdout(sys.stderr):
        reports = shared["stream"](launchers, list(stores.values()), 50_000, ENV,
                                   import_options=options)
    elapsed = time.monotonic() - start
    for name, report in zip(PLANS, reports, strict=True):
        if (report["sources"] != reports[0]["sources"] or
                any(report[key] != value for key, value in EXPECTED.items())):
            raise RuntimeError(f"unexpected WET input or import path for {name}")
    if any(root.rglob("*.wet*")):
        raise RuntimeError("archive left on disk")
    return reports[0]["sources"][0], elapsed


def prefix(call, query, top):
    urls = []
    for offset in range(0, DEPTHS[-1], 100):
        page = call("search", query, "--lexical", "--limit", "100", "--offset", str(offset))
        hits = page["results"]
        if (page["offset"] != offset or page["limit"] != 100 or len(hits) > 100 or
                (page["has_more"] and len(hits) != 100) or page["window_limited"]):
            raise RuntimeError(f"invalid search page at {offset} for {query!r}")
        urls.extend(hit["url"] for hit in hits)
        if not page["has_more"]:
            break
    if len(set(urls)) != len(urls) or urls[:10] != top:
        raise RuntimeError(f"duplicate URL or inconsistent top ten for {query!r}")
    return urls


def survival(call, reference, actual):
    rows, fetched, identical = [], [], []
    for query, base, top in zip(QUERIES, reference, actual, strict=True):
        urls = prefix(call, query, top)
        fetched.append(len(urls))
        identical.append(base == top)
        rows.append([len(set(base).intersection(urls[:depth])) for depth in DEPTHS])
    totals = list(map(sum, zip(*rows, strict=True)))
    score = overlap(reference, actual)
    if totals[0] != score["common_hits"] or sum(identical) != score["identical_lists"]:
        raise RuntimeError("paginated results disagree with top-ten overlap")
    return dict(survivors=rows, survivors_total=totals, fetched=fetched, identical=identical)


def trial(root, binary):
    stores = {name: root / name for name in PLANS}
    archive, seconds = ingest(root, binary, stores)
    runs, hits = {}, {}
    for name, (flags, settings) in PLANS.items():
        store, env = stores[name], ENV | settings

        def call(*args):
            return json.loads(subprocess.check_output([binary, "--dir", store, *args],
                                                      env=env, timeout=180))

        call("pack")
        if call("check")["integrity"] != "ok":
            raise RuntimeError(f"integrity failure for {name}")
        info = compare["inspect"](store, call(*flags, "stats"))
        if (info["documents"] != EXPECTED["indexed"] or info["docs_sha256"] != DOCS_SHA256
                or info["index"]["pending_documents"]):
            raise RuntimeError(f"unexpected document identities or incomplete pack for {name}")
        row = {key: info[key] for key in ("documents", "index_bytes", "used_bytes",
                                          "bytes_per_document", "file_bytes", "directory_bytes")}
        hits[name] = rankings(call)
        full = hits["full"]
        if name == "full" and any(len(set(top)) != 10 for top in full["lexical"]):
            raise RuntimeError("expected ten unique full URLs per lexical query")
        row.update(flags=flags, settings=settings,
                   overlap={kind: overlap(full[kind], top) for kind, top in hits[name].items()},
                   ordered_lexical_sha256=hashlib.sha256(
                       json.dumps(hits[name]["lexical"], separators=(",", ":")).encode()).hexdigest())
        if name != "full":
            row.update(survival(call, full["lexical"], hits[name]["lexical"]))
        runs[name] = row
    # Select solely by corpus DF. The compiler has no query or judgment file.
    for name,reference in (("impact512",False),("improved",False),("impact512",True),("improved",True)):
        store=stores[name]
        env=ENV | {"SIFT_CHAMPIONS":"1"}
        def call(*args):
            return json.loads(subprocess.check_output([binary,"--dir",store,*args],
                                                      env=env,timeout=480))
        opts=["--reference-scores"] if reference else []
        compiled=call("champions",stores["full"],"--terms","4096","--keep","32",*opts)
        assert call("check")["integrity"]=="ok"
        info=compare["inspect"](store,call("stats"))
        if info["docs_sha256"]!=DOCS_SHA256:
            raise RuntimeError("champion build changed the document set")
        actual=rankings(call)
        if actual["strict"]!=hits[name]["strict"]:
            raise RuntimeError("strict evidence retrieval changed after champion build")
        row={key:info[key] for key in ("documents","index_bytes","used_bytes","bytes_per_document",
                                      "file_bytes","directory_bytes")}
        row.update(compiler=compiled,
                   overlap={k:overlap(hits["full"][k],v) for k,v in actual.items()},
                   **survival(call,hits["full"]["lexical"],actual["lexical"]))
        runs[name+("-reference" if reference else "-champions")]=row
    print("WEB13_VERIFIED",json.dumps(runs,separators=(",",":")),flush=True)
    # Refuse to re-index incomplete excerpts as complete originals.
    snap=root/"tensor"
    result=subprocess.run([binary,"--dir",snap,"tensor","build",stores["full"],"--steps","8000",
                           "--bits","255"],env=ENV,capture_output=True,timeout=480)
    if result.returncode:
        if b"incomplete source text" not in result.stderr:
            raise RuntimeError(result.stderr[:1000])
        tensor={"status":"incomplete source text"}
    else:
        tensor=json.loads(result.stdout)
        check=json.loads(subprocess.check_output([binary,"--dir",snap,"tensor","check"],env=ENV,timeout=360))
        assert check["integrity"]=="ok"
    return dict(tensor=tensor,archive=archive, fanout_seconds=seconds, ingest=EXPECTED, docs_sha256=DOCS_SHA256,
                binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                queries=QUERIES, depths=DEPTHS, runs=runs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    with TemporaryDirectory() as tmp:
        report = trial(Path(tmp), args.binary.resolve(strict=True))
    print("WET13", json.dumps(dict(cpu=cpu, **report), allow_nan=False, separators=(",", ":")),
          flush=True)


if __name__ == "__main__":
    main()
