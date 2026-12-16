"""Pair 0.25a with 0.26a on the archived Common Crawl pages and lexical probes.

Use PRIOR CANDIDATE FULL --suite global-million --workspace NEW --output NEW.json.
The 100k prefix can be continued with identical binaries. The same positional
control, wall clock, evidence checks and live-update tests as in 0.25a apply.
No input file, query cache, sidecar positions or sender is present on restart.
"""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shutil
from statistics import median
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import global21 as g
import live17
import unseen20 as wet
from evaluate19 import PREVIOUS, EXPANDED, database, monitor, require, search
from replay25 import (BASELINE21, BATCH, CONTROL22, DOCS, EPOCH, WRITE,
                      prepare_clock, previous, probe, ready, resident, serve, timed, updates)
from web import OBJECT

CONTROL25 = "700840a3abb0612d2d0448bf739eac29f8682a02"
ARCHIVE25 = "a62e2ad5ebefb4319e91e7797f0d420bde1291b1"
REPORTS25 = {20_955: "frozen25", 100_000: "global25", 1_000_000: "million25"}
ROUNDS = 5
MIN_REQUESTS = 512


def ingest(root, engines, path, *, n, pairs=None, offset=0, append=False):
    """Feed the same unaltered WET stream to all three engines. Count only store files."""
    def insert(name):
        store = root / name
        binary = engines[name]
        current = name != "full"
        start = time.monotonic()
        size = path.stat().st_size
        flags = WRITE if current else ()
        if current and not append:
            flags += ("--ram-bootstrap",)
        extra = ("--publish-pages", str(BATCH)) if current and append else ()
        row, metrics = timed(binary, store, *flags, "--staged", "import", path, *wet.WET, *extra)
        if n == 20_955:
            require(all(row[k] == v for k, v in live17.EXPECTED.items()), "original WET counts changed")
        else:
            require(row["stop"] == "complete" and row["indexed"] == row["records"] ==
                    row["submitted"] == n and row["updated"] == row["duplicate"] == 0,
                    "incomplete WET batch")
        report = {"indexed": row["indexed"], "import": metrics, "input_bytes": size}
        if not current or not append:
            g.call(binary, store, "pack")
        if not current and pairs is not None:
            with database(store) as db:
                g.check_rows(db, offset, pairs)
        if current:
            if append:
                report.update(publications=row["publications"], writer_peak_bytes=row["publication_peak_bytes"])
            else:
                bootstrap = row["bootstrap"]
                require(bootstrap["report"]["compiled_documents"] == n, "incomplete snapshot")
                report.update(publications=1, initial_publish_s=bootstrap["seconds"],
                              writer_peak_bytes=bootstrap["report"]["publication_peak_bytes"])
            require(report["publications"] > 0 and report["writer_peak_bytes"] > 0, "missing publication")
            require(g.call(binary, store, "stats")["documents"] == offset+n, "incomplete snapshot")
        report.update(seconds=time.monotonic()-start, **g.directory(store))
        return report

    # Never make a faster writer pay for competing builders. Keep the reference
    # fixed and rotate the v6 writers so each runs first in 25 of 50 batches.
    writers = ["current", "prior"] if (offset//BATCH)%2 else ["prior", "current"]
    result = dict(import_order=["full", *writers], full=insert("full"))
    for who in writers:
        with monitor(root / who, .025 if append else .005) as stats:
            row = result[who] = insert(who)
        prefix = "" if who == "current" else "prior_"
        result[prefix+"monitor"] = stats
        result[prefix+"peak_bytes"] = max(row["directory_bytes"], row["writer_peak_bytes"],
                                          stats["sampled_peak_bytes"])
    return result


def build_global(root, engines, result, old, save):
    """Regenerate the original exclusions and verify every archived batch before publishing."""
    urls, bodies, denied = g.exclusions(root, engines["full"])
    n, digest = g.resume(root, result, urls, bodies, engines["current"])
    if n:
        report, _ = timed(engines["prior"], root/"prior", "check")
        require(report["integrity"] == "ok" and report["draft_documents"] == n
                and report["draft_identity"] == digest.hexdigest(), "0.25a compressed prefix mismatch")
    with (root / "manifest").open("w+b") as stream:
        manifest = wet.download(wet.MANIFEST, stream)
        pool = g.objects(stream, denied)
    expected = old["objects"]
    require(manifest == old["manifest_sha256"] == result.setdefault("manifest_sha256", manifest)
            and [o["object"] for o in expected] == pool[:len(expected)], "global selection drift")
    for record in expected[len(result["objects"]):]:
        require(shutil.disk_usage(root).free > (2 << 30), "insufficient benchmark workspace")
        info = {"object": record["object"]}
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            path = Path(tmp) / "batch.wet"
            pairs = g.choose(root, engines["full"], info["object"], urls, bodies, path, info)
            require(bool(pairs) == bool(record.get("indexed")), "archive availability changed")
            if pairs:
                require(info["uncompressed_sha256"] == record["uncompressed_sha256"]
                        and info["selection_sha256"] == record["selection_sha256"]
                        and info["source_bytes"] == record["source_bytes"], "global WET digest mismatch")
                info.update(ingest(root, engines, path, n=BATCH, pairs=pairs, offset=n, append=True))
                for url, body in pairs:
                    n += 1
                    g.fold(digest, n, url, body)
                terms = json.dumps(wet.questions(path, info["selection_sha256"])).encode()
                (root / f"pool-{n}.json").write_bytes(terms)
                info.update(indexed=n, expanded_sha256=digest.hexdigest(), pool_sha256=sha256(terms).hexdigest())
                require(all(info[k] == record[k] for k in ("indexed", "expanded_sha256", "pool_sha256")),
                        "global index prefix or probe source changed")
        result["objects"].append(info)
        result["ingested"] = n
        save()
        print("Verified global batch", n, flush=True)
    require(n == result["target"] and len(urls) == len(bodies) == n+120_955 and
            digest.hexdigest() == old["expanded_sha256"], "global identity mismatch")
    result["expanded_sha256"] = digest.hexdigest()


def sample_round(get, key, queries, expected, passes, reverse=False):
    """Each HTTP request includes a fresh loopback connection and JSON decode."""
    http, engine = [], []
    for j in range(passes):
        order = range(len(queries))
        for i in (reversed(order) if reverse ^ bool(j % 2) else order):
            start = time.perf_counter_ns()
            page = search(get, queries[i], strict=key == "strict")
            http.append(time.perf_counter_ns()-start)
            engine.append(page["elapsed_ms"])
            require(page.get("engine") == "atlas-balanced" and page.get("partial") is False
                    and page.get("phrase_exact") is True, "incomplete or fallback timed response")
            require([row["url"] for row in page["results"]] == expected[i], "ranking drift while timing")
    n = len(http)

    def percentiles(series):
        series.sort()
        return {f"p{p}_ms": series[(p*n+99)//100-1] for p in (50, 95, 99)}

    wall = dict(requests=n, requests_per_second=1e9*n/sum(http),
                **percentiles([ns/1e6 for ns in http]))
    inner = dict(requests=n, mean_ms=sum(engine)/n, **percentiles(engine))
    return wall, inner, max(http)/1e6


def measure(get, samples, expected):
    # Keep the historic two-pass workload as a separate diagnostic.
    ordinary = samples["ordinary"]
    short, _, maximum = sample_round(get, "ordinary", ordinary, expected["ordinary"], 2)
    short.update(warmup=len(ordinary), maximum_ms=maximum)
    result = {k: dict(rounds=[], engine_rounds=[]) for k in samples}
    for i in range(ROUNDS):
        for key in (reversed(samples) if i % 2 else samples):
            q = samples[key]
            passes = (MIN_REQUESTS+len(q)-1)//len(q)
            wall, inner, _ = sample_round(get, key, q, expected[key], passes, bool(i % 2))
            result[key]["rounds"].append(wall)
            result[key]["engine_rounds"].append(inner)
    for row in result.values():
        row["median"] = {k: median(t[k] for t in row["rounds"]) for k in row["rounds"][0]}
    return short, result


def rss(pid):
    stat = Path(f"/proc/{pid}/status").read_text()
    return int(re.search(r"^VmRSS:\s+(\d+)", stat, re.M)[1])


def reader(get, n):
    row = ready(get, n)
    require(row.get("snapshot_version") == 6 and row.get("resident_positions") is True,
            "expected a self-contained v6 positional reader")
    return row


def audit(root, engines, result, old, probes, save):
    n = result["target"]
    for name in engines:
        report, _ = timed(engines[name], root/name, "check")
        require(report["integrity"] == "ok", "integrity failure")
        if name != "full":
            require(report["draft_documents"] == n and report["draft_identity"] == old["expanded_sha256"]
                    == result["expanded_sha256"], "snapshot changed URL, ID or digest")
    result["verified"] = n
    result["sizes"] = {name: g.directory(root/name) for name in engines}
    result["published_bytes_per_page"] = result["sizes"]["current"]["directory_bytes"]/n
    result["audit"], result["long_phrases"] = {}, {}
    samples, reference = {"ordinary": probes, "strict": probes}, {}
    save()
    with database(root/"full") as db:
        source = g.Lookup(db)
        # Each engine gets a separate directory. Do not overlap reader processes.
        for name in ("full", "prior", "current", "restart"):
            role = "current" if name == "restart" else name
            binary, store = engines[role], root/role
            snapshot = name != "full"
            stats = result["sizes"].setdefault(name, {})
            if name == "restart":
                require(not any(root.glob("**/*.wet")), "source retained in benchmark workspace")
                stats.update(g.directory(store), source_replayed_bytes=0)
            t0 = time.monotonic()
            with serve(root, binary, store, snapshot) as (get, process):
                if snapshot:
                    stats["reader"] = reader(get, n)
                    stats["serving"] = g.directory(store)
                stats["startup_s"] = time.monotonic() - t0
                stats.update(activation_peak_kib=resident(process.pid), ready_rss_kib=rss(process.pid))
                observed = probe(get, n, name, source, samples, reference, result, old, save)
                stats["reader_peak_kib"] = resident(process.pid)
                if snapshot:
                    stats["loopback_http"], stats["timing"] = measure(get, samples, observed)
                else:
                    stats["loopback_http"] = g.http_timing(get, probes, False)
                stats["final_rss_kib"] = rss(process.pid)
                stats["peak_with_long_kib"] = resident(process.pid)
                if snapshot:
                    stats["serving_after"] = g.directory(store)
                    stats["reader_after"] = reader(get, n)
                save()
    quality = result["audit"] | result["long_phrases"]
    result["restart"] = dict(
        queries=sum(group["agreement"]["queries"] for group in quality.values()),
        identical_to_reference=sum(group["restart_agreement"]["identical_lists"] for group in quality.values()),
        identical_to_first=all(group["current"]["ordered_sha256"] == group["restart"]["ordered_sha256"]
                               for group in quality.values()),
        partial_flags_unchanged=all(group["current"]["partial"] == group["restart"]["partial"]
                                    for group in quality.values()),
        partial_queries=sum(len(group["restart"]["partial"]) for group in quality.values()))
    save()


def gates(data, batches):
    n, sizes = data["target"], data["sizes"]
    ref = json.loads((DOCS / (REPORTS25[n]+".json")).read_text())
    require(ref["complete"] and ref["revision"] == ARCHIVE25 and
            ref["expanded_sha256"] == data["expanded_sha256"], "wrong archived 0.25a workload")
    expected = ref["objects"] or [ref["ingest"]]
    ceiling = ref["sizes"]["current"]
    quality = data["audit"] | data["long_phrases"]

    def live(s, field, *names):
        return max(s[name][when][field] for name in names for when in ("serving", "serving_after"))

    serving = live(sizes, "directory_bytes", "current", "restart")
    allocated = live(sizes, "allocated_bytes", "current", "restart")
    data["serving_bytes_per_page"] = serving/n
    data["serving_allocated_bytes_per_page"] = allocated/n
    data["peak_bytes_per_page"] = max(data["published_bytes_per_page"], serving/n,
            data["bootstrap_peak_bytes_per_page"], data["updates"]["peak_bytes_per_page"])
    limits = data["storage_limits"] = dict(directory_bytes=ceiling["directory_bytes"],
        allocated_bytes=ceiling["allocated_bytes"], serving_bytes=live(ref["sizes"], "directory_bytes", "current", "restart"),
        peak_bytes_per_page=ref["peak_bytes_per_page"], update_bytes=ref["updates"]["peak_bytes"],
        batch_peak_bytes=max(s["peak_bytes"] for s in expected),
        max_batch_peak_bytes_per_page=ref["max_batch_peak_bytes_per_page"])

    def rate(who, key):
        return sizes[who]["timing"][key]["median"]["requests_per_second"]

    for who, label in (("current","speed_ratio"), ("restart","restart_speed_ratio")):
        data[label] = {key: rate(who,key)/rate("prior",key) for key in quality}
    current, prior = sizes["current"], sizes["prior"]
    checks = data["checks"] = dict(
        published_no_growth=current["directory_bytes"] <= limits["directory_bytes"],
        allocated_no_growth=current["allocated_bytes"] <= limits["allocated_bytes"],
        serving_vs_archived_no_growth=serving <= limits["serving_bytes"],
        peak_no_growth=data["peak_bytes_per_page"] <= limits["peak_bytes_per_page"],
        batch_peak_no_growth=data["max_batch_peak_bytes_per_page"] <= limits["max_batch_peak_bytes_per_page"],
        update_no_growth=data["updates"]["peak_bytes"] <= limits["update_bytes"],
        paired_closed_no_growth=current["directory_bytes"] <= prior["directory_bytes"],
        paired_allocated_no_growth=current["allocated_bytes"] <= prior["allocated_bytes"],
        paired_serving_no_growth=serving <= live(sizes, "directory_bytes", "prior"),
        paired_serving_allocated_no_growth=allocated <= live(sizes, "allocated_bytes", "prior"),
        startup_reduced=max(current["startup_s"], sizes["restart"]["startup_s"]) < prior["startup_s"],
        reader_peak_reduced=max(current["peak_with_long_kib"], sizes["restart"]["peak_with_long_kib"]) < prior["peak_with_long_kib"],
        import_reduced=data["paired_import_s"]["current"] < data["paired_import_s"]["prior"],
        import_peak_reduced=data["import_peak_kib"] < data["paired_import_peak_kib"]["prior"],
        all_qps_preserved=min(*data["speed_ratio"].values(), *data["restart_speed_ratio"].values()) >= 1,
        same_answers_after_restart=data["restart"]["identical_to_first"],
        same_flags_after_restart=data["restart"]["partial_flags_unchanged"],
        all_lists_exact_after_restart=data["restart"]["identical_to_reference"] == data["restart"]["queries"],
        complete_after_restart=data["restart"]["partial_queries"] == 0,
        restart_ordinary_speed_preserved=data["restart_speed_ratio"]["ordinary"] >= 1,
        restart_phrase_speed_preserved=data["restart_speed_ratio"]["phrases"] >= 1,
        update_coverage=not any(row["partial"] for row in data["updates"]["phrase_checks"].values()),
        ordinary_speed_preserved=data["speed_ratio"]["ordinary"] >= 1,
        phrase_speed_preserved=data["speed_ratio"]["phrases"] >= 1,
        update_phrases=all(row["correct"] for row in data["updates"]["phrase_checks"].values()),
        **{k+"_parity": a["agreement"]["identical_lists"] == a["agreement"]["queries"]
           for k, a in quality.items()},
        **{k+"_complete": not a["current"]["partial"] for k,a in quality.items()})
    larger = data["larger_batches"] = {}
    for field in ("directory_bytes", "writer_peak_bytes", "allocated_bytes", "peak_bytes"):
        larger[field] = [s["indexed"] for s,b in zip(batches,expected,strict=True) if
                         (s if field=="peak_bytes" else s["current"])[field] >
                         (b if field=="peak_bytes" else b["current"])[field]]
        checks["all_batches_"+field+"_no_growth"] = not larger[field]
    reads = ("prior", "current", "restart")
    data["checks"]["no_source_replay"] = data["sizes"]["restart"]["source_replayed_bytes"] == 0
    data["checks"]["all_exact"] = all(
        group[reader]["same_as_022"] and not group[reader]["partial"] and
        group[reader]["ordered_sha256"] == group["full"]["ordered_sha256"]
        for group in quality.values() for reader in reads)
    data["checks"]["stable_publication"] = len({data["sizes"][who][when]["publication"]
        for who in ("current", "restart") for when in ("reader", "reader_after")}) == 1


def finish(root, engines, data, old, probes, save):
    n = data["target"]
    batches = [s for s in data["objects"] if s.get("indexed")] if n >= 100_000 else [data["ingest"]]
    data["bootstrap_peak_bytes_per_page"] = max(s["peak_bytes"] for s in batches)/n
    data["max_batch_peak_bytes_per_page"] = max(s["peak_bytes"]/s["indexed"] for s in batches)
    data["paired_import_peak_kib"] = {name: max(s[name]["import"]["peak_rss_kib"] for s in batches)
                                     for name in ("current", "prior")}
    data["import_peak_kib"] = data["paired_import_peak_kib"]["current"]
    data["paired_import_s"] = {name: sum(s[name]["import"]["seconds"] for s in batches)
                               for name in ("current", "prior")}
    audit(root, engines, data, old, probes, save)
    data["updates"] = updates(root, engines["current"], probes, n)

    gates(data, batches)
    save()
    require(not data.get("reference_drift"), "changed probes or rankings " + str(data.get("reference_drift")))
    for test in ("all_exact", "stable_publication", "no_source_replay", "complete_after_restart",
                 "all_lists_exact_after_restart", "same_answers_after_restart", "same_flags_after_restart",
                 "update_coverage", "update_phrases"):
        require(data["checks"][test], "exact comparison failed " + test)
    require(len(data["updates"]["phrase_checks"]) == 6 and data["updates"]["continuity"] > 0,
            "incomplete update checks")
    # Compression and speed remain separately visible even when a target is missed.
    data["complete"] = True
    save()


def single(root, engines, data, old, path, save, pairs=None):
    n = data["target"]
    require(path.stat().st_size == old.get("source_wet_bytes", path.stat().st_size), "WET length drift")
    data["ingest"] = ingest(root, engines, path, n=n, pairs=pairs)
    data["ingest"]["indexed"] = n
    _, data["expanded_sha256"] = wet.source(root/"full")
    require(data["expanded_sha256"] == old["expanded_sha256"], "positional input changed")
    probes = live17.PROBES if pairs is None else wet.questions(path, data["expanded_sha256"])
    path.unlink()  # The private, generated input file is no longer needed.
    finish(root, engines, data, old, probes, save)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("previous", type=Path)
    parser.add_argument("--suite", required=True, choices=["frozen", "global-100k", "global-million"])
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    root = args.workspace.resolve()
    engines = {"full": args.previous.resolve(strict=True), "current": args.candidate.resolve(strict=True)}
    engines["prior"] = args.baseline.resolve(strict=True)
    versions = {k: sha256(v.read_bytes()).hexdigest() for k,v in engines.items()}
    require(os.getenv("PREVIOUS", PREVIOUS) == PREVIOUS and os.getenv("BASE25", CONTROL25) == CONTROL25
            and len(set(versions.values())) == 3,
            "invalid control or candidate")
    old = previous(args.suite)
    require(old["baseline_revision"] == PREVIOUS, "baseline revision mismatch")
    revision = os.environ.get("GITHUB_SHA")
    if args.suite == "global-million" and args.output.exists():
        prefix = json.loads(args.output.read_text())
        require(prefix["complete"] and prefix["target"] == 100_000 and prefix["verified"] == 100_000
                and prefix["revision"] == revision and prefix["versions"] == versions
                and prefix["reader_epoch"] == EPOCH and prefix["checks"]["all_exact"]
                and prefix["expanded_sha256"] == previous("global-100k")["expanded_sha256"],
                "need the matching 100k prefix in this workspace")
        objects = prefix["objects"]
    else:
        require(not args.output.exists() and not root.exists(), "use a fresh private workspace and output")
        root.mkdir(parents=True)
        objects = []
    prepare_clock(root)
    data = dict(reader_epoch=EPOCH, revision=revision, baseline_revision=PREVIOUS, versions=versions,
                baseline21=BASELINE21, control22=CONTROL22, compared_with=CONTROL25, suite=args.suite, complete=False, merge_eligible=False,
                objects=objects, ram_mib=4096, flags=WRITE)

    def save():
        tmp = args.output.with_suffix(".tmp")
        tmp.write_text(json.dumps(data, allow_nan=False, separators=(",", ":"))+"\n")
        tmp.replace(args.output)

    save()
    if args.suite.startswith("global-"):
        n = 100_000 if args.suite == "global-100k" else 1_000_000
        data.update(target=n, prior_excluded=120_955, batch_pages=BATCH)
        build_global(root, engines, data, old, save)
        finish(root, engines, data, old, g.questions(root, data), save)
    else:
        cpu = min(os.sched_getaffinity(0))
        os.sched_setaffinity(0, {cpu})
        data.update(cpu=cpu, pinned_sha256=EXPANDED)
        path = root/"original.wet"
        with path.open("w+b") as f:
            data["original_sha256"] = wet.download(OBJECT, f)
        require(old["web"]["archive"] == OBJECT and old["web"]["expanded_sha256"] == EXPANDED,
                "frozen fixture changed")
        data.update(target=20_955)
        single(root, engines, data, old["web"], path, save)
    save()
    print("Verified", args.suite, data["published_bytes_per_page"], data["peak_bytes_per_page"],
          data["checks"], flush=True)


if __name__ == "__main__":
    try:
        main()
    except (subprocess.SubprocessError, g.http.client.HTTPException) as exc:
        raise SystemExit(f"Benchmark interrupted ({type(exc).__name__})") from None
