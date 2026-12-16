"""Verify the three SIFT 0.26a reports offline.

python3 -I benchmarks/verify26.py --input-dir docs [--candidate path/to/sift] [--strict]

Exit 2 signals invalid evidence or incorrect results. With --strict, exit 1
signals a measured storage or performance miss. Use --suite for a single run.
This verifier never imports the benchmark driver or opens a live store.
"""
import argparse
from hashlib import sha256
import json
from pathlib import Path
from statistics import median
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify25 import (BASE, CONTROL, DOCS, FULL, METRICS, READERS, count, digest,
                      pinned, positive, quality, read, require, updates)

PRIOR = "700840a3abb0612d2d0448bf739eac29f8682a02"
# The final 0.25a commit after the measured binary added only documentation.
MEASURED25 = "a62e2ad5ebefb4319e91e7797f0d420bde1291b1"
SUITES = {"frozen": "frozen", "global-100k": "global", "global-million": "million"}
PINS25 = {
    "frozen": "86a665cab69ebc04667a5b557c81a380efb0f9a8b19cca0b58cf9ea84c8f1355",
    "global-100k": "6a41c0cc3298493cbd606825b030dd3525371751c2652757d2f1e445bbfa009a",
    "global-million": "08ca3df56d3f7c46b58cfa32be21d9a693afad536b6f5786b4b97e343fc45a31",
}
ENGINES = ("full", "prior", "current")
EXCEPTIONS = (OSError, ValueError, KeyError, TypeError, IndexError, AttributeError, ArithmeticError)


def archived(suite):
    ref = read(DOCS / (SUITES[suite] + "25.json"))
    actual = sha256(json.dumps(ref, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    require(actual == PINS25[suite] and ref["revision"] == MEASURED25, "changed 0.25a control")
    return ref


def inputs(data, ref):
    require(data["complete"] is True and data["suite"] == ref["suite"] and
            data["compared_with"] == PRIOR and data["baseline_revision"] == FULL and
            data["baseline21"] == BASE and data["control22"] == CONTROL, "invalid control or incomplete run")
    require(digest(data["revision"], 40) not in (PRIOR, MEASURED25, BASE, FULL, CONTROL)
            and set(data["versions"]) == set(ENGINES) and
            len({digest(v) for v in data["versions"].values()}) == len(ENGINES), "wrong revision or binary set")
    require(not data.get("reference_drift") and all(data[k] == ref[k] for k in
            ("target", "verified", "ram_mib", "flags", "reader_epoch", "expanded_sha256")),
            "changed reader settings, corpus identity or reference")
    if data["suite"] == "frozen":
        require(data["objects"] == [] and all(data[k] == ref[k] for k in
                ("original_sha256", "pinned_sha256")), "changed original WET")
        return [data["ingest"]], [ref["ingest"]]
    require(all(data[k] == ref[k] for k in ("manifest_sha256", "ingested", "prior_excluded", "batch_pages")),
            "changed archive, exclusions or window count")
    for actual, expected in zip(data["objects"], ref["objects"], strict=True):
        require(all(actual[k] == expected[k] for k in ("object", "uncompressed_sha256", "selection_sha256",
                    "source_bytes", "pool_sha256", "indexed", "expanded_sha256", "conversions", "excluded", "selected")),
                f"selection drift at {expected['indexed']} documents")
    return data["objects"], ref["objects"]


def gates(data, expected):
    for key, value in expected.items():
        require(data["checks"][key] is value, f"inconsistent reported check {key}")


def readers(data, ref):
    sizes = data["sizes"]
    require(set(sizes) == {"full", *READERS}, "unmatched reader set")
    tokens = ref["sizes"]["current"]["reader"]["tokens"]
    now = sizes["current"]["reader"]
    for who in READERS:
        original = sizes["prior"]["reader"] if who == "prior" else now
        for phase in ("reader", "reader_after"):
            row = sizes[who][phase]
            require(count(row["documents"]) == data["target"] and count(row["tokens"]) == tokens and
                    count(row["publication"], 1) == original["publication"] and
                    count(row["segments"], 1) == original["segments"] and
                    row["disk"] is True and row["exact_phrases"] is True and
                    row["compressed_positions"] is True and row["resident_positions"] is True and
                    row["snapshot_version"] == 6 and row.get("ram_positions", False) is False,
                    f"{who} {phase} inconsistent publication, indexed token count or snapshot format")
            require(row["over_limit"] is (count(row["resident_bytes_estimate"], 1) > count(row["limit_bytes"], 1)),
                    f"{who} invalid memory estimate")
    return dict(tokens=tokens, publication=now["publication"], snapshot_version=6,
                resident_bytes_estimate=[sizes[s]["reader"]["resident_bytes_estimate"] for s in READERS],
                over_reader_limit=[sizes[s]["reader"]["over_limit"] for s in READERS])


def publication(window, who):
    info = window[who]
    monitor = window["prior_monitor" if who == "prior" else "monitor"]
    count(info["publications"], 1)
    count(monitor["samples"], 1)
    peak = max(count(info["writer_peak_bytes"], 1), count(info["directory_bytes"], 1),
               count(monitor["sampled_peak_bytes"], 1))
    require(window["prior_peak_bytes" if who == "prior" else "peak_bytes"] == peak,
            f"{who} inconsistent publication peak")
    return {key: count(info[key], 1) for key in
            ("directory_bytes", "allocated_bytes", "writer_peak_bytes")} | {"peak_bytes": peak}


def live(sizes, field, *readers):
    return max(count(sizes[who][phase][field], 1)
               for who in readers for phase in ("serving", "serving_after"))


def storage(data, ref, windows, older):
    n, sizes = data["target"], data["sizes"]
    archived_sizes = ref["sizes"]
    fields = ("directory_bytes", "allocated_bytes", "writer_peak_bytes", "peak_bytes")
    larger, paired_larger = ({k: [] for k in fields} for _ in range(2))
    step = n if n == 20_955 else 20_000
    for i, (w, baseline) in enumerate(zip(windows, older, strict=True)):
        order = ["full", "current", "prior"] if i % 2 else list(ENGINES)
        require(w["import_order"] == order and count(w["indexed"]) == step*(i+1) and
                all(count(w[k]["indexed"]) == step and count(w[k]["input_bytes"]) == baseline[k]["input_bytes"]
                    for k in ENGINES), "wrong input count, bytes or order")
        current = publication(w, "current")
        for missing, control in ((paired_larger, publication(w, "prior")), (larger, publication(baseline, "current"))):
            for k in fields:
                if current[k] > control[k]:
                    missing[k].append(w["indexed"])
    require(data["larger_batches"] == larger, "incorrect per-window comparisons")
    limits = dict(directory_bytes=archived_sizes["current"]["directory_bytes"],
                  allocated_bytes=archived_sizes["current"]["allocated_bytes"],
                  serving_bytes=live(archived_sizes, "directory_bytes", "current", "restart"),
                  peak_bytes_per_page=ref["peak_bytes_per_page"], update_bytes=ref["updates"]["peak_bytes"],
                  batch_peak_bytes=max(w["peak_bytes"] for w in older),
                  max_batch_peak_bytes_per_page=ref["max_batch_peak_bytes_per_page"])
    require(data["storage_limits"] == limits, "incorrect 0.25a storage limits")
    closed, prior, reopen = [count(sizes[k]["directory_bytes"], 1) for k in ("current", "prior", "restart")]
    alloc, prior_alloc, re_alloc = [count(sizes[k]["allocated_bytes"], 1) for k in ("current", "prior", "restart")]
    serving = live(sizes, "directory_bytes", "current", "restart")
    allocated = live(sizes, "allocated_bytes", "current", "restart")
    old_serving = live(sizes, "directory_bytes", "prior")
    old_allocated = live(sizes, "allocated_bytes", "prior")
    pub = max(w["peak_bytes"] for w in windows)
    rolling = max(w["peak_bytes"]/w["indexed"] for w in windows)
    old_rolling = max(w["prior_peak_bytes"]/w["indexed"] for w in windows)
    edit = data["updates"]["peak_bytes"]
    peak = max(closed/n, serving/n, pub/n, edit/(n-1))
    require(data["published_bytes_per_page"] == closed/n and data["serving_bytes_per_page"] == serving/n and
            data["serving_allocated_bytes_per_page"] == allocated/n and data["peak_bytes_per_page"] == peak and
            data["max_batch_peak_bytes_per_page"] == rolling and data["bootstrap_peak_bytes_per_page"] == pub/n,
            "reported bytes/page disagree with measured sizes")
    checks = dict(published_no_growth=closed <= limits["directory_bytes"],
                  allocated_no_growth=alloc <= limits["allocated_bytes"],
                  serving_vs_archived_no_growth=serving <= limits["serving_bytes"],
                  peak_no_growth=peak <= limits["peak_bytes_per_page"],
                  batch_peak_no_growth=rolling <= limits["max_batch_peak_bytes_per_page"],
                  update_no_growth=edit <= limits["update_bytes"],
                  paired_closed_no_growth=closed <= prior,
                  paired_allocated_no_growth=alloc <= prior_alloc,
                  paired_serving_no_growth=serving <= old_serving,
                  paired_serving_allocated_no_growth=allocated <= old_allocated,
                  **{"all_batches_"+k+"_no_growth": not v for k, v in larger.items()})
    gates(data, checks)
    checks.update(
        serving_allocated_no_growth=allocated <= live(archived_sizes, "allocated_bytes", "current", "restart"),
        reopen_no_growth=reopen <= min(archived_sizes["restart"]["directory_bytes"], old_serving),
        reopen_allocated_no_growth=re_alloc <= min(archived_sizes["restart"]["allocated_bytes"], old_allocated),
        paired_prefix_peak_no_growth=rolling <= old_rolling,
        **{"paired_batches_"+k+"_no_growth": not v for k, v in paired_larger.items()})
    return dict(passed=all(checks.values()), checks=checks, failures=[k for k, v in checks.items() if not v],
                closed=closed, closed_allocated=alloc, serving=serving, serving_allocated=allocated,
                before_reopen=reopen, prior_closed=prior, prior_serving=old_serving, limits_025=limits,
                published_bytes_per_page=closed/n, serving_bytes_per_page=serving/n, peak_bytes_per_page=peak,
                update_peak_bytes_per_page=edit/(n-1), publication_peak_bytes_per_page=pub/n,
                worst_window_bytes_per_page=rolling, paired_worst_window_bytes_per_page=old_rolling,
                larger_windows=larger, paired_larger_windows=paired_larger)


def warm(reader, key, queries):
    if key == "loopback_http":
        sample = reader[key]
        require(count(sample["warmup"]) == queries and count(sample["requests"]) == 2*queries,
                "wrong two-pass HTTP workload")
        rounds, engine = [sample], None
    else:
        timing = reader["timing"][key]
        rounds, engines = timing["rounds"], timing["engine_rounds"]
        expected = queries*math_ceil_div(512, queries)
        require(len(rounds) == len(engines) == 5 and
                all(count(r["requests"]) == expected for r in (*rounds, *engines)),
                f"{key} incomplete timing passes")
        for t in engines:
            require(positive(t["mean_ms"]) and
                    positive(t["p50_ms"]) <= positive(t["p95_ms"]) <= positive(t["p99_ms"]),
                    f"{key} invalid engine measurements")
        engine = {k: median(e[k] for e in engines) for k in ("mean_ms", *METRICS[1:])}
        sample = {k: median(t[k] for t in rounds) for k in ("requests", *METRICS)}
        require(timing["median"] == sample, f"{key} incorrect timing median")
    for t in rounds:
        require(positive(t["requests_per_second"]) and
                positive(t["p50_ms"]) <= positive(t["p95_ms"]) <= positive(t["p99_ms"]),
                f"{key} invalid HTTP measurement")
    return sample, engine


def math_ceil_div(value, divisor):
    return (value+divisor-1)//divisor


def performance(data, scores, windows):
    sizes = data["sizes"]
    groups = data["audit"] | data["long_phrases"]
    elapsed = {who: sum(positive(w[who]["import"]["seconds"]) for w in windows)
               for who in ("prior", "current")}
    peaks = {who: max(count(w[who]["import"]["peak_rss_kib"], 1) for w in windows)
             for who in ("prior", "current")}
    require(peaks == data["paired_import_peak_kib"] and peaks["current"] == data["import_peak_kib"]
            and elapsed == data["paired_import_s"], "incorrect paired import timing or RSS")
    startup = [positive(sizes[who]["startup_s"]) for who in READERS]
    memory = {metric: [count(sizes[who][metric], 1) for who in READERS]
              for metric in ("activation_peak_kib", "ready_rss_kib", "reader_peak_kib",
                             "peak_with_long_kib", "final_rss_kib")}
    for who in READERS:
        r = sizes[who]
        require(r["activation_peak_kib"] <= r["reader_peak_kib"] <= r["peak_with_long_kib"],
                f"{who} inconsistent RSS high-water marks")
        require(set(r["timing"]) == set(scores), f"{who} changed timing workload")
    reader_peak = memory["peak_with_long_kib"]
    timings, slower, latency = {}, {}, {}
    for key in ("loopback_http", *scores):
        n = scores["ordinary" if key == "loopback_http" else key]["queries"]
        rows, engine = zip(*(warm(sizes[who], key, n) for who in READERS))
        qps = [r["requests_per_second"] for r in rows]
        entry = dict(requests_per_pass=rows[0]["requests"], qps=qps,
                     **{k: [r[k] for r in rows] for k in METRICS[1:]})
        timings[key] = entry
        if key != "loopback_http":
            entry["engine_ms"] = list(engine)
            entry["first_ms"] = [positive(groups[key][who]["elapsed_s"])*1000/n for who in READERS]
            for i, ratios in enumerate(("speed_ratio", "restart_speed_ratio"), 1):
                require(data[ratios][key] == qps[i]/qps[0], f"{key} incorrect throughput ratio")
                if qps[i] < qps[0]:
                    slower.setdefault(key, {})[READERS[i]] = qps[i]/qps[0]
        for i in (1, 2):
            worse = [k for k in METRICS[1:] if rows[i][k] > rows[0][k]]
            if worse:
                latency.setdefault(key, {})[READERS[i]] = worse
    checks = dict(startup_reduced=max(startup[1:]) < startup[0],
                  reader_peak_reduced=max(reader_peak[1:]) < reader_peak[0],
                  import_reduced=elapsed["current"] < elapsed["prior"],
                  all_qps_preserved=not slower)
    gates(data, checks)
    import_peak_reduced = peaks["current"] < peaks["prior"]
    gates(data, {"import_peak_reduced": import_peak_reduced})
    for who, ratio in (("", "speed_ratio"), ("restart_", "restart_speed_ratio")):
        require(set(data[ratio]) == set(scores), "incorrect throughput groups")
        for key in ("ordinary", "phrases"):
            check = who + ("ordinary" if key == "ordinary" else "phrase") + "_speed_preserved"
            gates(data, {check: data[ratio][key] >= 1})
    short = timings["loopback_http"]["qps"]
    return dict(passed=all(checks.values()), checks=checks, failures=[k for k, v in checks.items() if not v],
                import_seconds=elapsed, paired_import_peak_kib=peaks, import_peak_reduced=import_peak_reduced,
                startup_seconds=startup, reader_peak_kib=reader_peak, memory_kib=memory,
                timings=timings, qps_regressions=slower, higher_latency_percentiles=latency,
                short_ordinary_qps_preserved=min(short[1:]) >= short[0])


def verify(suite, data, controls):
    ref = archived(suite)
    windows, older = inputs(data, ref)
    audit, restart = quality(data, controls[data["expanded_sha256"]], ref)
    live_updates = updates(data["updates"], data["target"])
    modes = readers(data, ref)
    expected = ("all_exact", "stable_publication", "no_source_replay", "same_answers_after_restart",
                "same_flags_after_restart", "all_lists_exact_after_restart", "complete_after_restart",
                "update_coverage", "update_phrases")
    gates(data, {k: True for k in expected})
    gates(data, {key + suffix: True for key in audit for suffix in ("_parity", "_complete")})
    disk = storage(data, ref, windows, older)
    speed = performance(data, audit, windows)
    return dict(passed=disk["passed"] and speed["passed"], exact=True, documents=data["verified"],
                windows=len(windows), reader_epoch=data["reader_epoch"],
                source_bytes=sum(w["current"]["input_bytes"] for w in windows),
                input_sha256=data.get("manifest_sha256", data.get("original_sha256")),
                expanded_sha256=data["expanded_sha256"], storage=disk, restart=restart, readers=modes,
                quality=audit, updates=live_updates, performance=speed)


def decide(paths, candidate=None, prior=None):
    reference = pinned("reference23/probes-0.22a")
    ram = pinned("reference23/probes-0.23a-ram")
    require(reference["revision"] == CONTROL and reference["baseline_revision"] == FULL and
            ram["revision"] == "dfb03d141b0753c592c80aed03d2eb74df1c200d" and
            len(ram["by_identity"]) == len(SUITES) and
            all(row == reference["by_identity"].get(key) for key, row in ram["by_identity"].items()),
            "RAM and positional reference discrepancy")
    binaries = {k: sha256(p.read_bytes()).hexdigest()
                for k, p in (("current", candidate), ("prior", prior)) if p is not None}
    profiles, invalid, prefixes = {}, {}, {}
    revision = versions = None
    for suite, path in paths.items():
        try:
            row = read(path)
            result = verify(suite, row, ram["by_identity"])
            require(all(row["versions"][k] == h for k, h in binaries.items()), "binary hash mismatch")
            if revision is None:
                revision, versions = row["revision"], row["versions"]
            require(row["revision"] == revision and row["versions"] == versions,
                    "reports mix revisions or binaries")
            if suite != "frozen":
                prefixes[suite] = row["objects"][:5]
            profiles[suite] = result
        except EXCEPTIONS as error:
            invalid[suite] = f"{type(error).__name__} {error}"
    if len(prefixes) == 2 and prefixes["global-100k"] != prefixes["global-million"]:
        invalid["global-million"] = "100k prefix was not reused in the million run"
    valid = bool(profiles) and not invalid
    return dict(valid=valid, all_suites_verified=valid and profiles.keys() == SUITES.keys(), exact=valid,
                storage_passed=valid and all(s["storage"]["passed"] for s in profiles.values()),
                performance_passed=valid and all(s["performance"]["passed"] for s in profiles.values()),
                passed=valid and all(s["passed"] for s in profiles.values()), invalid=invalid,
                revision=revision, versions=versions, binary_sha256_checked=binaries,
                exact_reference=CONTROL, ram_reference=ram["revision"],
                paired_control=PRIOR, archived_control=MEASURED25,
                reader_order=list(READERS), notes=[
                    "The 100k workload is the first 100k of the million. Only selected reports are evaluated.",
                    "Quality checks compare ordered top-ten URL hashes and counts with the archived exact controls.",
                    "Each restart uses a fresh process. File caches may be warm. Zero input replay is a driver assertion.",
                    "Reader arrays show 0.25a, 0.26a and reopened 0.26a, in that order.",
                    "Both 0.26a launches must reduce startup time and peak reader RSS. Total import time must fall.",
                    "All seven median HTTP throughput measurements must hold or improve on each launch.",
                    "The short two-pass test, latency percentiles and peak importer RSS are separate diagnostics.",
                    "Storage includes allocated and logical bytes, serving, publication, updates and prefix peaks."
                ], profiles=profiles)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input-dir", type=Path, default=DOCS)
    parser.add_argument("--suite", choices=SUITES, help="verify only this workload")
    parser.add_argument("--candidate", type=Path, help="also check the measured 0.26a binary")
    parser.add_argument("--prior", type=Path, help="also check the paired 0.25a binary")
    parser.add_argument("--frozen", type=Path)
    parser.add_argument("--global-100k", type=Path)
    parser.add_argument("--million", type=Path)
    parser.add_argument("--strict", action="store_true", help="exit 1 for a measured target miss")
    args = parser.parse_args()
    paths = {suite: override or args.input_dir / (stem + "26.json") for (suite, stem), override in
             zip(SUITES.items(), (args.frozen, args.global_100k, args.million))
             if not args.suite or args.suite == suite}
    try:
        summary = decide(paths, args.candidate, args.prior)
    except EXCEPTIONS as error:
        summary = dict(valid=False, passed=False, invalid={"input": str(error)})
    print(json.dumps(summary, indent=2, allow_nan=False))
    if not summary["valid"]:
        return 2
    return int(args.strict and not summary["passed"])


if __name__ == "__main__":
    raise SystemExit(main())
