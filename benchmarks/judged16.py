"""Reproduce the 0.15 SciFact query and label protocol on standalone Atlas.

Linux, Python 3.11+. The reference uses 600 fresh lexical CLI processes.
Atlas opens once for both 300-query cohorts and also produces strict results.
Timings include startup. Do not compare batch averages to CLI percentiles.
Only aggregate results and hashes are printed.
"""
import argparse
from contextlib import closing
from hashlib import sha256
import json
from math import ceil
import os
from pathlib import Path
import sqlite3
from statistics import fmean
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parent))
from judged15 import (Runner, SEED, TOP, digest, interval, prepare, require,
                      scores, sources, storage)

COHORTS = ("clean", "typo")


def identity(store):
    """Match the native digest of ordered IDs, expanded URLs and body hashes."""
    result = sha256()
    path = store / "sift.sqlite3"
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        prefixes = {}
        if db.execute("SELECT 1 FROM sqlite_schema WHERE name='url_prefixes'").fetchone():
            prefixes = dict(db.execute("SELECT id,prefix FROM url_prefixes"))
        for doc, url, body in db.execute("SELECT id,url,digest FROM docs ORDER BY id"):
            if url.startswith("@"):
                code, suffix = url[1:].split("/", 1)
                url = prefixes[int(code)] + suffix
            require(url and "\0" not in url and len(body) == 32, "invalid document")
            result.update(doc.to_bytes(8, "little"))
            result.update(url.encode("utf-8") + b"\0" + body)
    return result.hexdigest()


def translate(urls, ids):
    require(isinstance(urls, list) and all(isinstance(url, str) and url in ids for url in urls),
            "unknown paper identifier")
    return [ids[url] for url in urls]


def compare_lists(current, reference, depth):
    pairs = [(a[:depth], b[:depth]) for a, b in zip(current, reference, strict=True)]
    return dict(queries=len(pairs), identical_lists=sum(a == b for a, b in pairs),
                reference_hits=sum(len(b) for _, b in pairs),
                hits=sum(len(a) for a, _ in pairs),
                shared=sum(len(set(a).intersection(b)) for a, b in pairs))


def grade(lists, probes, reference=None):
    metrics = [scores(hits, probe[2]) for hits, probe in zip(lists, probes, strict=True)]
    report = {key: fmean(m[key] for m in metrics) for key in metrics[0]}
    report.update(queries=len(lists),
                  ordered_sha256=digest(json.dumps(lists, separators=(",", ":")).encode()))
    if reference is not None:
        baseline, old_metrics = reference
        report.update(ndcg10_vs_full=interval(metrics, old_metrics),
                      top10=compare_lists(lists, baseline, 10),
                      top100=compare_lists(lists, baseline, TOP))
    return report, metrics


def build_controls(exe, scratch, source, ids):
    runs = {}
    for name in ("full", "tail15", "number_source"):
        path = scratch/name
        build = Runner(exe, path, {})
        if name == "full":
            build.call("import", source, "--tier", "auto")
            build.call("pack")
        else:
            report = build.call("--impact", "--target-page-bytes", "256", "compile", source,
                                "--terms", "8192", "--tier", "auto", "--tail-terms", "57343",
                                "--supplement-bytes", "12000000", "--evidence-bytes", "0",
                                "--field-terms", "0", "--phrase-bytes", "0",
                                *(["--numeric-tail"] if name == "number_source" else []))
            require(report["compiler"]["tail_terms"] > 0, "missing rare term blocks")
        check = Runner(exe, path, {})
        require(check.call("check")["integrity"] == "ok", "SQLite integrity failure")
        info = storage(path, ids)
        info["docs_sha256"] = identity(path)
        row = runs[name] = dict(storage=info, build=build.usage())
        if name != "full":
            row.update(compiler=report["compiler"], build_only=True)
            for key in ("ordered_sha256", "docs_sha256"):
                require(info[key] == runs["full"]["storage"][key], "document identity changed")
    return runs


def baseline(exe, path, ids, probes, output):
    reference = {}
    for i, cohort in enumerate(COHORTS):
        run = Runner(exe, path, {})
        lists = []
        for pair in probes:
            reply = run.call("search", "--lexical", "--limit", str(TOP), "--", pair[i], timeout=30)
            lists.append(translate([hit["url"] for hit in reply["results"]], ids))
        row, metrics = grade(lists, probes)
        times = sorted(run.times)
        row.update(run.usage(), processes=len(times))
        row.update({f"p{q}_ms": 1000*times[ceil(q*len(times)/100)-1] for q in (50, 95, 99)})
        output[cohort] = row
        reference[cohort] = lists, metrics
    return reference


def measure_file(store):
    path = store/"atlas.sft"
    require(path.is_file() and not path.is_symlink() and path.stat().st_nlink == 1
            and list(store.iterdir()) == [path], "expected standalone atlas.sft")
    return path.stat().st_size


def trial(exe, root, parts, official=True):
    variants = {"complete": "tail15", "numbers": "number_source"}
    with TemporaryDirectory(dir=root) as folder:
        scratch = Path(folder)
        source = scratch/"input.jsonl"
        ids, probes, meta = prepare(parts, source, official=official)
        runs = build_controls(exe, scratch, source, ids)
        expected = runs["full"]["storage"]["docs_sha256"]
        for variant, base in variants.items():
            store = root/variant
            build = Runner(exe, store, {})
            compiler = build.call("atlas", "build", scratch/base, "--profile", "complete")
            size = measure_file(store)
            require(compiler["bytes"] == size > 0 and compiler["documents"] == len(ids)
                    and compiler["docs_sha256"] == expected, "Atlas input or byte count changed")
            row = runs[variant] = dict(
                compiler=compiler, build=build.usage(), profile="complete", built_from=base,
                storage=dict(live_bytes=size, live_bpp=size/len(ids), directory_bytes=size,
                             docs_sha256=expected))
        ref = baseline(exe, scratch/"full", ids, probes, runs["full"])

    # No SQLite store or input JSONL remains when the reader starts.
    for variant in variants:
        store = root/variant
        row = runs[variant]
        size = row["storage"]["live_bytes"]
        check = Runner(exe, store, {})
        verified = check.call("atlas", "check")
        require(verified["integrity"] == "ok" and verified["documents"] == len(ids)
                and verified["bytes"] == size and verified["docs_sha256"] == expected
                and verified["columns_blake3"] == row["compiler"]["columns_blake3"],
                "reopened snapshot failed integrity")
        queries = root/"queries.txt"
        queries.write_text("".join(p[i]+"\n" for i in range(len(COHORTS)) for p in probes),
                           encoding="utf-8")
        run = Runner(exe, store, {})
        audit = run.call("atlas", "audit", queries, "--limit", str(TOP))
        hits = audit.pop("results")
        n = len(probes)
        require(len(hits) == n*len(COHORTS) and measure_file(store) == size,
                "incorrect audit length or modified snapshot")
        row.update(check_process=check.usage(), audit_process=run.usage(), audit=audit)
        row["audit_process"].update(queries=len(hits), processes=1)
        for i, cohort in enumerate(COHORTS):
            batch = hits[i*n:(i+1)*n]
            lists = [translate(hit["urls"], ids) for hit in batch]
            require(all(isinstance(h["missing"], list) and
                        all(isinstance(s, str) for s in h["missing"]) for h in batch),
                    "missing operand list required for every probe")
            result, _ = grade(lists, probes, ref[cohort])
            result.update(queries_with_missing=sum(bool(h["missing"]) for h in batch),
                          missing_operands=sum(len(h["missing"]) for h in batch))
            row[cohort] = result
    return meta, runs


def self_test():
    probes = [("a", "ax", {"1": 1}), ("b", "bx", {"3": 1})]
    lists = [["1", "2"], []]
    _, control = grade(lists, probes)
    report, _ = grade([["2", "1"], []], probes, (lists, control))
    require(report["top10"]["shared"] == 2 and report["top100"]["identical_lists"] == 1
            and report["ndcg10_vs_full"]["delta"] < 0 and report["empty"] == .5, "list comparison")
    for bad in ([["1", "1"], []], [[]]):
        try:
            grade(bad, probes)
        except ValueError:
            continue
        raise AssertionError("invalid ranking accepted")
    print("Paired Atlas evaluator checks passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?")
    parser.add_argument("--archive", type=Path, help="local original BEIR scifact.zip")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.binary:
        parser.error("provide a SIFT executable or --self-test")
    exe = args.binary.resolve(strict=True)
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    parts, origin = sources(args.archive)
    with TemporaryDirectory() as folder:
        meta, runs = trial(exe, Path(folder).resolve(), parts)
    source = {k: v for k, v in origin.items() if k in ("source_sha256", "mirror_checksums")}
    report = dict(dataset="BEIR/SciFact test", cpu=cpu, source=source, meta=meta,
                  binary_sha256=digest(exe.read_bytes()), seed=SEED, runs=runs)
    print("JUDGED16", json.dumps(report, allow_nan=False, separators=(",", ":")), flush=True)


if __name__ == "__main__":
    main()
