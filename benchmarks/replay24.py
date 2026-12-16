"""Compare 0.21a and 0.24a on byte-identical Common Crawl inputs, on Linux.

Run with PRIOR CANDIDATE FULL --suite global-million --workspace NEW --output NEW.json.
A certified global-100k run with the same binaries can also be continued by copying
its report to the million-page output and reusing its workspace. Input comes only
from the driver at ingestion. After terminating the reader, start a new process
on the same published directory, with no WET argument, replay, or position sender.
The kernel page cache can be warm. Publish only aggregate JSON from this test.
"""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from statistics import median
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import global21 as g
import live17
import unseen20 as wet
from evaluate19 import (PREVIOUS, EXPANDED, database, monitor, rankings, require,
                        sampled_queries, search)
from web import OBJECT

DOCS = Path(__file__).resolve().parents[1] / "docs"
WRITE = wet.FLAGS
CONTROL22 = "56b033a5c12f3efd7ac62277bc1539e1074bc546"
BASELINE21 = "833d677bd2400ab67ba7f60d5d7d609f9005a26c"
GROUPS = ("ordinary", "strict", "terms", "phrases")
LONG = (4, 8, 12)
BATCH = g.BATCH
# Between successful archived 0.21a and 0.23a runs, fixed before scoring.
EPOCH = 1797379200  # 2026-12-16 00:00 UTC


def reader_env(root, epoch=EPOCH):
    return g.RUNTIME["ENV"] | {"LD_PRELOAD": str(root/"clock24.so"), "SIFT_BENCHMARK_EPOCH": str(epoch)}


def prepare_clock(root):
    source = Path(__file__).with_name("clock24.c")
    subprocess.run(["cc", "-O2", "-fPIC", "-shared", source, "-o", root/"clock24.so", "-ldl"], check=True)
    subprocess.run([sys.executable, "-I", "-c",
        f"import time; t=time.monotonic(); time.sleep(.025); assert time.time()=={EPOCH} and time.monotonic()>t"],
        env=reader_env(root), check=True)


def previous(cohort):
    name = {"frozen": "snapshot", "matched": "unseen"}.get(cohort, cohort)
    return json.loads((DOCS / f"{name}-0.21a.json").read_text(encoding="utf-8"))


def timed(binary, store, *args):
    with tempfile.TemporaryDirectory(dir=store.parent) as tmp:
        log = Path(tmp) / "usage"
        command = [*live17.TIMER, log, binary, "--dir", store, *live17.RAM, *args]
        start = time.monotonic()
        result = json.loads(subprocess.check_output(command, env=live17.ENV | {"LC_ALL": "C"},
                                                    timeout=1800))
        return result, dict(seconds=time.monotonic()-start, **live17.usage(log))


def ingest(root, engines, path, *, n, pairs=None, offset=0, append=False):
    """Feed the same unaltered WET stream to both engines. Count only store files."""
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

    result = {}
    interval = .025 if append else .005
    with monitor(root / "current", interval) as sampled, monitor(root / "prior", interval) as base_sampled:
        if append:
            with ThreadPoolExecutor(len(engines)) as pool:
                tasks = {name: pool.submit(insert, name) for name in engines}
                result.update({k: job.result() for k, job in tasks.items()})
        else:
            for name in engines:
                result[name] = insert(name)
    prior = result["prior"]
    result["prior_peak_bytes"] = max(prior["directory_bytes"], prior["writer_peak_bytes"],
                                     base_sampled["sampled_peak_bytes"])
    current = result["current"]
    result.update(monitor=sampled, peak_bytes=max(current["directory_bytes"], current["writer_peak_bytes"],
                                                  sampled["sampled_peak_bytes"]))
    return result


def build_global(root, engines, result, old, save):
    """Regenerate the original exclusions and verify every archived batch before publishing."""
    urls, bodies, denied = g.exclusions(root, engines["full"])
    n, digest = g.resume(root, result, urls, bodies, engines["current"])
    if n:
        report, _ = timed(engines["prior"], root/"prior", "check")
        require(report["integrity"] == "ok" and report["draft_documents"] == n
                and report["draft_identity"] == digest.hexdigest(), "0.21a prefix mismatch")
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


def longer(snippets):
    """Use additional contiguous sequences, chosen only from reference snippets."""
    groups = {}
    for length in LONG:
        pattern = re.compile(r"(?=(\b[^\W_]{1,24}(?: [^\W_]{1,24}){" + str(length-1) + r"}\b))")
        pool = {'"' + match[1] + '"' for text, _, _ in snippets
                for match in pattern.finditer(text.lower()) if len(match[1].encode()) <= 224}
        require(len(pool) >= 16, "insufficient longer phrase probes")
        groups[f"words_{length}"] = sorted(pool, key=lambda x: sha256(x.encode()).digest())[:16]
    return groups


def resident(pid):
    stat = Path(f"/proc/{pid}/status").read_text()
    return int(re.search(r"^VmHWM:\s+(\d+)", stat, re.M)[1])


def ready(get, n):
    return g.ready(get, n)["atlas_reader"]


def compare(expected, received):
    counts = g.overlap(expected, received)
    counts["nonempty_reference_lists"] = sum(map(bool, expected))
    counts["identical_nonempty_lists"] = sum(bool(a) and a == b
            for a, b in zip(expected, received, strict=True))
    require(counts["baseline_hits"] > 0, "empty reference group")
    return counts


def measure(get, samples, snapshot, expected):
    """Three warm passes alternating forwards/backwards, actual loopback + JSON.

    Use this same sequence on the same host for each binary. No other reader
    stays loaded. A timing result on a different URL order is invalid.
    """
    series = {key: [] for key in samples}
    for repeat in range(3):
        for key in (list(samples) if repeat != 1 else reversed(samples)):
            q = samples[key]
            timings = []
            for i in (range(len(q)) if repeat != 1 else reversed(range(len(q)))):
                start = time.perf_counter_ns()
                page = search(get, q[i], strict=key == "strict")
                timings.append(time.perf_counter_ns()-start)
                require(not snapshot or page["engine"] == "atlas-balanced", "timing fallback")
                require([r["url"] for r in page["results"]] == expected[key][i],
                        "reader changed ranking during timed search")
            timings.sort()
            size = len(timings)
            series[key].append(dict(requests=size, requests_per_second=1e9*size/sum(timings),
                                    **{f"p{p}_ms": timings[(p*size+99)//100-1]/1e6 for p in (50,95,99)}))
    return {key: dict(rounds=rows, median={k: median(s[k] for s in rows) for k in rows[0]})
            for key,rows in series.items()}


def reference22(identity):
    ref = json.loads((DOCS/"reference23"/"probes-0.22a.json").read_text())
    require(ref["baseline_revision"] == PREVIOUS and ref["revision"] == CONTROL22, "wrong 0.22 control")
    return ref["by_identity"][identity]


def probe(get, n, name, source, samples, reference, result, old, save):
    full = name == "full"
    expected = reference22(result["expanded_sha256"])
    observed = {}
    for mode in (*GROUPS, *(f"words_{i}" for i in LONG)):
        target = result["audit" if mode in GROUPS else "long_phrases"]
        queries = samples[mode]
        snippets = [] if full and mode == "ordinary" else None
        start = time.monotonic()
        hits, profile = rankings(get, queries, source, strict=mode == "strict", snippets=snippets)
        profile["elapsed_s"] = time.monotonic() - start
        observed[mode] = hits
        if snippets is not None:
            samples.update(sampled_queries(text for text, _, _ in snippets))
            samples.update(longer(snippets))
        if full:
            reference[mode] = hits
            query_hash = sha256(json.dumps(queries).encode()).hexdigest()
            target[mode] = dict(full=profile, query_sha256=query_hash)
            save()
            prior = expected[mode]
            # Preserve the remaining diagnostic measurements if the
            # control drifts, but reject this report before completion.
            if (query_hash != prior["query_sha256"] or profile["ordered_sha256"] != prior["ordered_sha256"]
                    or len(queries) != prior["queries"] or sum(map(len,hits)) != prior["baseline_hits"]):
                result.setdefault("reference_drift", []).append("0.22a "+mode)
            if mode in GROUPS:
                oldgroup = old["audit"][mode]
                if (oldgroup["query_sha256"] != query_hash or
                        oldgroup.get("engines", oldgroup)["full"]["ordered_sha256"] != profile["ordered_sha256"]):
                    result.setdefault("reference_drift", []).append("0.21a "+mode)
        else:
            require(profile["atlas_queries"] == len(queries), "candidate fallback")
            agreement = compare(reference[mode], hits)
            if name == "prior" and mode in GROUPS:
                prev = old["audit"][mode]
                profile["same_as_021"] = (profile["ordered_sha256"] ==
                                           prev.get("engines", prev)["current"]["ordered_sha256"])
            target[mode][name] = profile
            target[mode]["agreement" if name == "current" else name+"_agreement"] = agreement
            print("Verified", n, name, mode, agreement["identical_lists"], "/", len(queries), flush=True)
        save()
    return observed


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
        # g.serve waits for process exit before we start the following reader.
        # A separate positional pass demonstrates the effect of the
        # clock on the original failed run. Never use it to pick queries,
        # a timing sample, or the epoch of the measured comparison.
        if n == 1_000_000:
            failed_epoch = 1797397020  # 04:57 UTC, first unpinned attempt
            with g.serve(engines["full"], root/"full", False,
                         reader_env=reader_env(root, failed_epoch)) as (get, _):
                _, diag = rankings(get, probes, source)
            result["clock_diagnostic"] = dict(epoch=failed_epoch,
                query_sha256=sha256(json.dumps(probes).encode()).hexdigest(), **diag)
            save()
        for name in ("full", "prior", "current", "restart"):
            role = "current" if name == "restart" else name
            binary, store = engines[role], root/role
            snapshot = name != "full"
            stats = result["sizes"].setdefault(name, {})
            if name == "restart":
                stats.update(g.directory(store), source_replayed_bytes=0)
            t0 = time.monotonic()
            with g.serve(binary, store, snapshot, reader_env=reader_env(root)) as (get, process):
                if snapshot:
                    stats["reader"] = ready(get, n)
                    stats["serving"] = g.directory(store)
                stats["startup_s"] = time.monotonic() - t0
                observed = probe(get, n, name, source, samples, reference, result, old, save)
                stats["reader_peak_kib"] = resident(process.pid)
                stats["loopback_http"] = g.http_timing(get, probes, snapshot)
                if snapshot:
                    stats["timing"] = measure(get, samples, True, observed)
                stats["peak_with_long_kib"] = resident(process.pid)
                if snapshot:
                    stats["serving_after"] = g.directory(store)
                    stats["reader_after"] = ready(get, n)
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
    if n == 20_955:
        args = ["bench", "--iterations", str(len(probes)), *(a for q in probes for a in ("--query", q))]
        data, usage = timed(engines["current"], root/"current", *args)
        require(data["atlas_queries"] == data["warmup"] == data["iterations"] == len(probes)
                and data["queries"] == probes, "unexpected bench workload")
        result["warm"] = {k: data[k] for k in ("iterations", "warmup", "queries_per_second",
                                               "p50_us", "p95_us", "p99_us", "results_returned")}
        result["warm"].update(usage)
    save()


def updates(root, candidate, probes, n):
    """Preserve both global stores with the 0.21a copy-and-edit protocol."""
    with database(root/"full") as db:
        url, ts = db.execute("SELECT url,timestamp FROM docs ORDER BY id DESC LIMIT 1").fetchone()
    marker = "zircolumina"
    phrase = '"luminous aurora and zircolumina"'
    pair = '"and zircolumina"'
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        store = root/"current"
        trial_bytes = g.directory(store)["allocated_bytes"] if n >= 100_000 else 0
        require(shutil.disk_usage(root).free > trial_bytes + (1 << 30), "insufficient space for live trial")
        if trial_bytes:
            store = Path(tmp)/"trial"
            shutil.copytree(root/"current", store)
        patch = Path(tmp)/"edit.jsonl"
        patch.write_text(json.dumps(dict(url=url, timestamp=ts+1, title="Iridescent morning",
            text="Luminous aurora and zircolumina light the northern sky.", quality=.9, lang="en")) + "\n")
        with g.serve(candidate, store, True, reader_env=reader_env(root)) as (get, _):
            ready(get, n)
            require(not search(get, marker)["results"], "marker existed before edit")
            query = next(q for q in probes if (rows := search(get, q)["results"])
                         and all(item["url"] != url for item in rows))
            with monitor(store, .01) as observed, ThreadPoolExecutor(1) as pool:
                report = dict(continuity=0, maximum_search_ms=0, peak_bytes=0, clone=bool(trial_bytes),
                              phrase_checks={})
                for stage in ("edit", "remove", "compact"):
                    if stage == "edit":
                        edit = g.call(candidate, store, *wet.FLAGS, "import", patch, "--tier", "auto")
                        require(edit["updated"] == 1, "failed recrawl")
                    if stage == "remove":
                        require(g.call(candidate, store, "remove", url)["removed"], "failed removal")
                        require(not search(get, marker)["results"] and not search(get, phrase)["results"],
                                "withdrawal not masked")
                    extra = ("--compact-atlas",) if stage == "compact" else ()
                    start = time.monotonic()
                    job = pool.submit(timed, candidate, store, "--snapshot-timeout", "300", *extra,
                                      "atlas", "refresh")
                    while True:
                        t = time.monotonic()
                        page = search(get, query)
                        require(page["engine"] == "atlas-balanced" and page["results"],
                                "search interrupted during refresh")
                        report["continuity"] += 1
                        report["maximum_search_ms"] = max(report["maximum_search_ms"], (time.monotonic()-t)*1000)
                        if job.done():
                            break
                        time.sleep(.025)
                    row, metrics = job.result()
                    report[stage + "_refresh"] = metrics
                    ready(get, n if stage == "edit" else n-1)
                    report[stage + "_visible_s"] = time.monotonic()-start
                    report["peak_bytes"] = max(report["peak_bytes"], row["publication_peak_bytes"])
                    expected = [url] if stage == "edit" else []
                    require([item["url"] for item in search(get, marker)["results"]] == expected,
                            "incorrect replacement or removal")
                    # An unrepresented phrase fails the quality gate without
                    # suppressing the subsequent removal or scale trials.
                    for name, q in (("pair",pair), ("four_words",phrase)):
                        answer = search(get, q)
                        require(answer["engine"] == "atlas-balanced", "update fallback")
                        urls = [item["url"] for item in answer["results"]]
                        require(not urls or urls == expected, "false or withdrawn phrase")
                        report["phrase_checks"][stage+"_"+name] = dict(
                            correct=urls == expected, partial=bool(answer.get("partial")))
                    if stage == "compact":
                        require(row["compacted_buckets"] > 0, "missing replacement")
                        report["compacted_buckets"] = row["compacted_buckets"]
            report["observed"] = observed
            report["peak_bytes"] = max(report["peak_bytes"], observed["sampled_peak_bytes"])
            report["peak_bytes_per_page"] = report["peak_bytes"]/(n-1)
        check, _ = timed(candidate, store, "check")
        require(check["integrity"] == "ok" and check["draft_documents"] == n-1, "update check failed")
        return report


def finish(root, engines, data, old, probes, save):
    n = data["target"]
    batches = [s for s in data["objects"] if s.get("indexed")] if n >= 100_000 else [data["ingest"]]
    data["bootstrap_peak_bytes_per_page"] = max(s["peak_bytes"] for s in batches)/n
    data["max_batch_peak_bytes_per_page"] = max(s["peak_bytes"]/s["indexed"] for s in batches)
    data["import_peak_kib"] = max(s["current"]["import"]["peak_rss_kib"] for s in batches)
    data["paired_import_s"] = {name: sum(s[name]["import"]["seconds"] for s in batches)
                               for name in ("current", "prior")}
    audit(root, engines, data, old, probes, save)
    data["updates"] = updates(root, engines["current"], probes, n)

    def live_bytes(field, *names):
        return max(data["sizes"][name][when][field] for name in names
                   for when in ("serving", "serving_after"))

    serving = live_bytes("directory_bytes", "current", "restart")
    data["serving_bytes_per_page"] = serving/n
    data["serving_allocated_bytes_per_page"] = live_bytes("allocated_bytes", "current", "restart")/n
    data["peak_bytes_per_page"] = max(data["published_bytes_per_page"], serving/n,
                                      data["bootstrap_peak_bytes_per_page"], data["updates"]["peak_bytes_per_page"])
    quality = data["audit"] | data["long_phrases"]
    ceiling = old["sizes"]["current"]
    prior_peak = old["peak_bytes_per_page"] if "peak_bytes_per_page" in old else max(
        row["bytes_per_page"] for row in previous("frozen")["peaks"]["stages"].values())
    baseline = data["sizes"]["prior"]["timing"]
    timing = data["sizes"]["current"]["timing"]
    data["speed_ratio"] = {k: timing[k]["median"]["requests_per_second"] /
                            baseline[k]["median"]["requests_per_second"] for k in quality}
    restarted = data["sizes"]["restart"]["timing"]
    data["restart_speed_ratio"] = {k: restarted[k]["median"]["requests_per_second"] /
                                    baseline[k]["median"]["requests_per_second"] for k in quality}
    data["storage_limits"] = dict(directory_bytes=ceiling["directory_bytes"], peak_bytes_per_page=prior_peak)
    data["checks"] = dict(
        published_no_growth=data["sizes"]["current"]["directory_bytes"] <= ceiling["directory_bytes"],
        paired_closed_no_growth=data["sizes"]["current"]["directory_bytes"] <= data["sizes"]["prior"]["directory_bytes"],
        paired_serving_no_growth=serving <= live_bytes("directory_bytes", "prior"),
        paired_serving_allocated_no_growth=live_bytes("allocated_bytes", "current", "restart") <=
            live_bytes("allocated_bytes", "prior"),
        serving_vs_archived_no_growth=serving <= ceiling["directory_bytes"],
        peak_no_growth=data["peak_bytes_per_page"] <= prior_peak,
        same_answers_after_restart=data["restart"]["identical_to_first"],
        same_flags_after_restart=data["restart"]["partial_flags_unchanged"],
        all_lists_exact_after_restart=data["restart"]["identical_to_reference"] == data["restart"]["queries"],
        complete_after_restart=data["restart"]["partial_queries"] == 0,
        restart_ordinary_speed_preserved=data["restart_speed_ratio"]["ordinary"] >= 1,
        restart_phrase_speed_preserved=data["restart_speed_ratio"]["phrases"] >= 1,
        update_coverage=not any(row["partial"] for row in data["updates"]["phrase_checks"].values()),
        below_1000=max(data["peak_bytes_per_page"], data["max_batch_peak_bytes_per_page"]) < 1000,
        ordinary_speed_preserved=data["speed_ratio"]["ordinary"] >= 1,
        phrase_speed_preserved=data["speed_ratio"]["phrases"] >= 1,
        update_phrases=all(row["correct"] for row in data["updates"]["phrase_checks"].values()),
        **{k+"_parity": a["agreement"]["identical_lists"] == a["agreement"]["queries"]
           for k, a in quality.items()},
        **{k+"_complete": not a["current"]["partial"] for k,a in quality.items()})
    if "objects" in old and n >= 100_000:
        before = [s for s in old["objects"] if s.get("indexed")]
        data["storage_limits"].update(allocated_bytes=ceiling["allocated_bytes"],
            update_bytes=old["updates"]["peak_bytes"], batch_peak_bytes=max(s["peak_bytes"] for s in before))
        data["checks"]["allocated_no_growth"] = data["sizes"]["current"]["allocated_bytes"] <= ceiling["allocated_bytes"]
        data["checks"]["update_no_growth"] = data["updates"]["peak_bytes"] <= old["updates"]["peak_bytes"]
        for field in ("directory_bytes", "writer_peak_bytes", "allocated_bytes", "peak_bytes"):
            failed = [s["indexed"] for s,b in zip(batches,before,strict=True) if
                      (s if field=="peak_bytes" else s["current"])[field] >
                      (b if field=="peak_bytes" else b["current"])[field]]
            data["checks"]["all_batches_"+field+"_no_growth"] = not failed
            data.setdefault("larger_batches", {})[field] = failed
    save()
    require(not data.get("reference_drift"), "changed probes or rankings " + str(data.get("reference_drift")))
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


def summarize(data):
    runs = data["shards"]
    require(len(runs) == 5 and all(s["complete"] for s in runs) and
            sum(s["verified"] for s in runs) == data["selected"] == 100_000, "incomplete matched cohort")
    data["published_bytes_per_page"] = sum(s["sizes"]["current"]["directory_bytes"] for s in runs)/100_000
    data["peak_bytes_per_page"] = max(s["peak_bytes_per_page"] for s in runs)
    data["agreement"] = {}
    for family in ("audit", "long_phrases"):
        for group in runs[0][family]:
            counts = Counter()
            for row in runs:
                counts.update({k: v for k, v in row[family][group]["agreement"].items() if k != "fraction"})
            counts["fraction"] = counts["common_hits"] / counts["baseline_hits"]
            data["agreement"][group] = dict(counts)
    data["checks"] = {k: all(s["checks"][k] for s in runs) for k in runs[0]["checks"]}
    data["complete"] = True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("previous", type=Path)
    parser.add_argument("--suite", required=True, choices=["frozen", "matched", "global-100k", "global-million"])
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    root = args.workspace.resolve()
    engines = {"full": args.previous.resolve(strict=True), "current": args.candidate.resolve(strict=True)}
    engines["prior"] = args.baseline.resolve(strict=True)
    versions = {k: sha256(v.read_bytes()).hexdigest() for k,v in engines.items()}
    require(os.getenv("PREVIOUS", PREVIOUS) == PREVIOUS and len(set(versions.values())) == 3,
            "invalid control or candidate")
    old = previous(args.suite)
    require(old["baseline_revision"] == PREVIOUS, "baseline revision mismatch")
    revision = os.environ.get("GITHUB_SHA")
    if args.suite == "global-million" and args.output.exists():
        prefix = json.loads(args.output.read_text())
        require(prefix["complete"] and prefix["target"] == 100_000 and prefix["verified"] == 100_000
                and prefix["revision"] == revision and prefix["versions"] == versions
                and prefix["expanded_sha256"] == previous("global-100k")["expanded_sha256"],
                "need the matching 100k prefix in this workspace")
        objects = prefix["objects"]
    else:
        require(not args.output.exists() and not root.exists(), "use a fresh private workspace and output")
        root.mkdir(parents=True)
        objects = []
    prepare_clock(root)
    data = dict(reader_epoch=EPOCH, revision=revision, baseline_revision=PREVIOUS, versions=versions,
                baseline21=BASELINE21, control22=CONTROL22, compared_with=old["revision"], suite=args.suite, complete=False, merge_eligible=False,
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
        if args.suite == "frozen":
            require(old["web"]["archive"] == OBJECT and old["web"]["expanded_sha256"] == EXPANDED,
                    "frozen fixture changed")
            data.update(target=20_955)
            single(root, engines, data, old["web"], path, save)
        else:
            g.call(engines["full"], root/"original", "--staged", "import", path, *wet.WET)
            pinned, identity = wet.source(root/"original")
            require(identity == EXPANDED, "original digest mismatch")
            data.update(shards=[], selected=0)
            folds = wet.prepare(root, engines["full"], pinned, data, save)
            earlier = json.loads(g.PRIOR.read_text())
            for a, b in zip(earlier["shards"], old["shards"], strict=True):
                require(a["expanded_sha256"] == b["expanded_sha256"]
                        and all(a["audit"][k]["query_sha256"] == b["audit"][k]["query_sha256"]
                                for k in GROUPS), "mismatched 0.20a and 0.21a holdouts")
            require(old["manifest_sha256"] == data["manifest_sha256"]
                    and [(r["object"], r.get("uncompressed_sha256")) for r in data["objects"]] ==
                        [(r["object"], r.get("uncompressed_sha256")) for r in old["objects"]],
                    "changed matched input")
            for i, pairs in enumerate(folds):
                row = dict(index=i, target=BATCH, complete=False)
                data["shards"].append(row)
                with tempfile.TemporaryDirectory(dir=root) as tmp:
                    single(Path(tmp), engines, row, old["shards"][i], root/f"{i}.wet", save, pairs)
            summarize(data)
    save()
    print("Verified", args.suite, data["published_bytes_per_page"], data["peak_bytes_per_page"],
          data["checks"], flush=True)


if __name__ == "__main__":
    try:
        main()
    except (subprocess.SubprocessError, g.http.client.HTTPException) as exc:
        raise SystemExit(f"Benchmark interrupted ({type(exc).__name__})") from None
