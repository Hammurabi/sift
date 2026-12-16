"""Check the 0.25a aggregate reports offline against pinned 0.18/0.21/0.22/0.23 controls.

python3 -I benchmarks/verify25.py --input-dir docs [--strict]
Exit 2 for missing or inconsistent evidence, partial responses, changed rankings,
or failed restart/update checks. With --strict, exit 1 for a measured storage or
speed miss. Use --suite to inspect a single artifact while the other jobs run.
"""
import argparse
from hashlib import sha256
import json
import math
from pathlib import Path
import re
from statistics import median

DOCS = Path(__file__).resolve().parents[1] / "docs"
BASE = "833d677bd2400ab67ba7f60d5d7d609f9005a26c"
FULL = "e8a673cd6a8189e37590d804ad401e5e83bb2b98"
CONTROL = "56b033a5c12f3efd7ac62277bc1539e1074bc546"
# Canonical JSON hashes protect the controls even when a new release moves HEAD.
PINS = {
    "reference23/probes-0.23a-ram": "78df8c0e1c499580140f5a6a9d1cf6b6c0f364f489cb4a9883fa7709f2753b91",
    "snapshot-0.21a": "f5174ee53133d2013b73187a86baf1d1b181bcc47cf68e686188882b76762007",
    "global-100k-0.21a": "726aea7857b17cb48dcde8ec4b01652847f4359e5711adbad2fb6f9c036539c0",
    "global-million-0.21a": "ce49990ce2af3888dd7168e3fd866b22d590decada19bb123d629d945de7f479",
    "reference23/probes-0.22a": "69777c855f9c740209198ff1795cf3975f787ebeccd47d344f6a25eaabc83d29",
}
SUITES = {"frozen": "frozen25.json", "global-100k": "global25.json", "global-million": "million25.json"}
COMMON = ("ordinary", "strict", "terms", "phrases")
LONG = ("words_4", "words_8", "words_12")
READERS = ("prior", "current", "restart")
METRICS = ("requests_per_second", "p50_ms", "p95_ms", "p99_ms")


def require(ok, message):
    if not ok:
        raise ValueError(message)


def read(path):
    def unique(pairs):
        result = dict(pairs)
        require(len(result) == len(pairs), "duplicate JSON key")
        return result

    def finite(value):
        number = float(value)
        require(math.isfinite(number), "nonfinite JSON value")
        return number

    data = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique,
                      parse_float=finite, parse_constant=finite)
    require(isinstance(data, dict), "expected a JSON object")
    return data


def pinned(name):
    data = read(DOCS / (name + ".json"))
    digest = sha256(json.dumps(data, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
    require(digest == PINS[name], "changed reference " + name)
    return data


def count(value, minimum=0):
    require(type(value) is int and value >= minimum, "invalid count or byte size")
    return value


def positive(value):
    require(type(value) in (float, int) and value > 0, "missing or nonpositive measurement")
    return value


def digest(value, length=64):
    require(isinstance(value, str) and re.fullmatch(r"[a-f0-9]+", value)
            and len(value) == length and int(value, 16), "invalid digest")
    return value


def inputs(data, old):
    engines = {"current", "prior", "full"}
    require(data["complete"] is True and data["baseline_revision"] == FULL and
            data["compared_with"] == old["revision"], "wrong or incomplete control")
    digest(data["revision"], 40)
    require(set(data["versions"]) == engines and
            len({digest(h) for h in data["versions"].values()}) == len(engines), "wrong binary set")
    if "web" in old:
        # The 0.21a archive pins the selected population. The 0.23a frozen
        # replay additionally recorded the expanded WET digest and byte size.
        require(data["target"] == old["web"]["documents"] and
                data["expanded_sha256"] == data["pinned_sha256"] == old["web"]["expanded_sha256"] and
                data["original_sha256"] == "520c6cf370b893275b366b75c7ae6a924617b5d898368f480160418cae8a7ecc"
                and data["ingest"]["current"]["input_bytes"] == 178_575_834 and data["objects"] == [], "original WET identity mismatch")
        return [data["ingest"]]
    require(all(data[k] == old[k] for k in ("manifest_sha256", "target", "ingested", "expanded_sha256",
                                            "prior_excluded", "batch_pages")), "wrong global population")
    fields = ("object", "uncompressed_sha256", "selection_sha256", "source_bytes", "pool_sha256",
              "indexed", "expanded_sha256", "conversions", "excluded", "selected")
    require(len(data["objects"]) == data["target"]//20_000, "incomplete global windows")
    for row, expected in zip(data["objects"], old["objects"], strict=True):
        require(all(row[k] == expected[k] for k in fields),
                f"selection drift at {expected['indexed']} documents")
    return data["objects"]


# Counts in COMMON + LONG order from the paired 0.22a Exact reference reports.
NONEMPTY22 = {
    20_955: (106, 101, 32, 16, 16, 15, 16),
    100_000: (64, 64, 32, 14, 16, 15, 16),
    1_000_000: (64, 64, 31, 16, 16, 15, 15),
}
# 0.24a frozen24/global24/million24 reports, in order: published and allocated
# bytes, serving bytes, peak bytes/page, worst publication prefix bytes/page.
ORDER24 = "663337aaf8a0dce7bfa2cabf2a9e79fc7345b067"
LIMITS24 = {
    20_955: (15_340_380, 15_351_808, 15_373_148, 871.2235849957049, 792.6117871629683),
    100_000: (74_422_738, 74_469_376, 74_455_506, 805.11938, 810.295575),
    1_000_000: (747_821_066, 748_367_872, 747_853_834, 804.44973, 814.18568125),
}


def quality(data, control, old):
    require(set(data["audit"]) == set(COMMON) and set(data["long_phrases"]) == set(LONG),
            "missing or extra query group")
    groups = data["audit"] | data["long_phrases"]
    scores = {}
    for key, nonempty in zip(COMMON + LONG, NONEMPTY22[data["target"]], strict=True):
        group, ref = groups[key], control[key]
        n, hits = ref["queries"], ref["baseline_hits"]
        require(group["query_sha256"] == ref["query_sha256"], f"{key} changed queries")
        if key in COMMON:
            archived = old["audit"][key]
            require(archived["query_sha256"] == ref["query_sha256"] and
                    archived.get("engines", archived)["full"]["ordered_sha256"] == ref["ordered_sha256"],
                    f"{key} 0.21a positional reference drift")
        for who in ("full", *READERS):
            row = group[who]
            require(row["partial"] == [] and count(row["atlas_queries"]) == (0 if who == "full" else n)
                    and digest(row["ordered_sha256"]) == ref["ordered_sha256"] and positive(row["elapsed_s"]),
                    f"{who} {key} ranking, coverage or engine mismatch")
            if who != "full":
                require(row["same_as_022"] is True, f"{who} {key} 0.22a discrepancy")
        expected = dict(queries=n, baseline_hits=hits, hits=hits, common_hits=hits, fraction=1.0,
                        identical_lists=n, queries_with_hits=nonempty, nonempty_reference_lists=nonempty,
                        identical_nonempty_lists=nonempty)
        for field in ("prior_agreement", "agreement", "restart_agreement"):
            row = group[field]
            require(row == expected and all(type(row[k]) is type(value) for k, value in expected.items()),
                    f"{key} inconsistent {field}")
        scores[key] = dict(queries=n, nonempty=nonempty, reference_hits=hits, ordered=n, partial=0,
                           query_sha256=ref["query_sha256"], ordered_sha256=ref["ordered_sha256"])
    total = sum(row["queries"] for row in scores.values())
    summary = dict(queries=total, identical_to_reference=total, identical_to_first=True,
                   partial_flags_unchanged=True, partial_queries=0)
    require(data["restart"] == summary and count(data["sizes"]["restart"]["source_replayed_bytes"]) == 0,
            "inconsistent restart summary or source replay")
    summary.update(source_replayed_bytes=0, total_hits=sum(row["reference_hits"] for row in scores.values()))
    return scores, summary


def readers(data):
    sizes, n = data["sizes"], data["target"]
    base = sizes["prior"]["reader"]
    now = sizes["current"]["reader"]
    tokens = count(base["tokens"], 1)
    for who in READERS:
        compressed = who != "prior"
        for phase in ("reader", "reader_after"):
            row = sizes[who][phase]
            require(count(row["documents"]) == n and count(row["tokens"]) == tokens and
                    count(row["publication"], 1) == (now if compressed else base)["publication"] and
                    count(row["segments"], 1) == (now if compressed else base)["segments"] and
                    row["disk"] is True and row["exact_phrases"] is True and
                    row.get("compressed_positions", False) is compressed and
                    row.get("snapshot_version") == (6 if compressed else None) and
                    row.get("ram_positions", False) is False,
                    f"{who} {phase} wrong publication, coverage or exact format")
            require(row["over_limit"] is (count(row["resident_bytes_estimate"], 1) > count(row["limit_bytes"], 1)),
                    f"{who} invalid memory estimate")
    return dict(tokens=tokens, publication=now["publication"], snapshot_version=now["snapshot_version"],
                resident_positions=now.get("resident_positions"),
                resident_bytes_estimate=[sizes[who]["reader"]["resident_bytes_estimate"] for who in READERS],
                over_reader_limit=[sizes[who]["reader"]["over_limit"] for who in READERS])


def updates(row, n):
    checks = row["phrase_checks"]
    stages = ("edit", "remove", "compact")
    require(row["clone"] is (n == 100_000) and count(row["continuity"], 3) and
            count(row["compacted_buckets"], 1) and count(row["observed"]["samples"], 1) and
            count(row["peak_bytes"], 1) >= count(row["observed"]["sampled_peak_bytes"], 1) and
            row["peak_bytes_per_page"] == row["peak_bytes"]/(n-1), "invalid update measurements")
    require(set(checks) == {s+"_"+q for s in stages for q in ("pair", "four_words")} and
            all(item["correct"] is True and item["partial"] is False for item in checks.values()),
            "incomplete or wrong phrase responses on edit, removal or compaction")
    visible = {s: positive(row[s+"_visible_s"]) for s in stages}
    require(all(positive(row[s+"_refresh"]["seconds"]) <= visible[s] for s in stages),
            "inconsistent refresh time")
    return dict(searches=row["continuity"], maximum_ms=positive(row["maximum_search_ms"]),
                visible_s=visible, checks=len(checks), correct=len(checks), partial=0,
                peak_bytes=row["peak_bytes"], compacted_buckets=row["compacted_buckets"])


def storage(data, ref, windows):
    n, sizes = data["target"], data["sizes"]
    current, prior = sizes["current"], sizes["prior"]
    if "web" in ref:
        ceiling = ref["web"]["sizes"]["current"]
        stages = ref["peaks"]["stages"]
        first = stages["first_publication"]
        expected = [dict(peak_bytes=first["bytes"], current={**ceiling, "writer_peak_bytes": first["writer_bytes"]})]
        edit_limit = stages["swap"]["bytes"]
        peak_limit = max(s["bytes_per_page"] for s in stages.values())
    else:
        ceiling = ref["sizes"]["current"]
        expected = ref["objects"]
        edit_limit = ref["updates"]["peak_bytes"]
        peak_limit = ref["peak_bytes_per_page"]
    fields = ("directory_bytes", "allocated_bytes", "writer_peak_bytes", "peak_bytes")
    larger = {k: [] for k in fields}
    step = n if n == 20_955 else 20_000
    for i, (w, baseline) in enumerate(zip(windows, expected, strict=True), 1):
        c, p = w["current"], w["prior"]
        input_size = 178_575_834 if n == 20_955 else w["source_bytes"]
        require(w["indexed"] == i*step and count(w["monitor"]["samples"], 1) and
                all(w[k]["indexed"] == step and w[k]["input_bytes"] == input_size
                    for k in ("full", "current", "prior")) and
                all(count(r["publications"], 1) and count(r["writer_peak_bytes"], 1) for r in (c, p)),
                "incomplete ingestion window")
        peak = max(c["writer_peak_bytes"], c["directory_bytes"], count(w["monitor"]["sampled_peak_bytes"], 1))
        require(w["peak_bytes"] == peak and count(w["prior_peak_bytes"], 1) >=
                max(p["directory_bytes"], p["writer_peak_bytes"]), "inconsistent publication peak")
        for field in fields:
            target = baseline if field == "peak_bytes" else baseline["current"]
            if field in target and count((w if field == "peak_bytes" else c)[field], 1) > target[field]:
                larger[field].append(w["indexed"])

    def live(field, *names):
        return max(count(sizes[name][point][field], 1)
                   for name in names for point in ("serving", "serving_after"))

    closed = count(current["directory_bytes"], 1)
    serving = live("directory_bytes", "current", "restart")
    allocated = live("allocated_bytes", "current", "restart")
    archive, paired = ceiling["directory_bytes"], count(prior["directory_bytes"], 1)
    pub = max(w["peak_bytes"] for w in windows)
    rolling = max(w["peak_bytes"]/w["indexed"] for w in windows)
    edit = data["updates"]["peak_bytes"]
    peak = max(closed/n, serving/n, pub/n, edit/(n-1))
    require(data["published_bytes_per_page"] == closed/n and data["serving_bytes_per_page"] == serving/n and
            data["serving_allocated_bytes_per_page"] == allocated/n and data["peak_bytes_per_page"] == peak and
            data["max_batch_peak_bytes_per_page"] == rolling and data["bootstrap_peak_bytes_per_page"] == pub/n,
            "reported bytes/page disagree with measured sizes")
    paired_serving = live("directory_bytes", "prior")
    preopen = count(sizes["restart"]["directory_bytes"], 1)
    preopen_allocated = count(sizes["restart"]["allocated_bytes"], 1)
    closed_allocated = count(current["allocated_bytes"], 1)
    limits = dict(directory_bytes=archive, peak_bytes_per_page=peak_limit)
    if n >= 100_000:
        limits.update(allocated_bytes=ceiling["allocated_bytes"], update_bytes=edit_limit,
                      batch_peak_bytes=max(s["peak_bytes"] for s in expected))
        require(data["larger_batches"] == larger, "inconsistent 0.21a prefix measurements")
    require(data["storage_limits"] == limits, "incorrect 0.21a storage limits")
    closed24, allocated24, serving24, peak24, window24 = LIMITS24[n]
    require(data["storage_limits_024"] == dict(revision=ORDER24, directory_bytes=closed24,
            allocated_bytes=allocated24, serving_bytes=serving24, peak_bytes_per_page=peak24,
            max_batch_peak_bytes_per_page=window24), "incorrect 0.24a storage limits")
    checks = dict(
        published_no_growth_024=closed <= closed24, allocated_no_growth_024=closed_allocated <= allocated24,
        serving_no_growth_024=serving <= serving24, peak_no_growth_024=peak <= peak24,
        batch_peak_no_growth_024=rolling <= window24, published_no_growth=closed <= archive,
        paired_closed_no_growth=closed <= paired, paired_serving_no_growth=serving <= paired_serving,
        paired_serving_allocated_no_growth=allocated <= live("allocated_bytes", "prior"),
        serving_vs_archived_no_growth=serving <= archive, peak_no_growth=peak <= peak_limit,
        below_1000=max(peak, rolling) < 1000)
    if n >= 100_000:
        checks.update(allocated_no_growth=closed_allocated <= ceiling["allocated_bytes"],
                      update_no_growth=edit <= edit_limit,
                      **{"all_batches_"+k+"_no_growth": not v for k, v in larger.items()})
    require(all(data["checks"][k] is v for k, v in checks.items()), "inconsistent storage gates")
    checks.update(reopen_no_growth=preopen <= min(archive, closed24),
                  reopen_allocated_no_growth=preopen_allocated <= allocated24,
                  updates_no_growth=edit <= edit_limit,
                  below_1000_including_reopen=max(peak, rolling, preopen/n) < 1000,
                  below_1000_allocated=max(allocated, closed_allocated, preopen_allocated) < 1000*n)
    return dict(passed=all(checks.values()), checks=checks, closed=closed, serving=serving, before_reopen=preopen,
                serving_allocated=allocated, archived=archive, prior_closed=paired, prior_serving=paired_serving,
                published_bytes_per_page=closed/n, serving_bytes_per_page=serving/n, serving_delta_bytes=serving-paired_serving,
                closed_savings_fraction_vs_exact=1-closed/paired, peak_bytes_per_page=peak,
                archived_peak_bytes_per_page=peak_limit, worst_window_bytes_per_page=rolling,
                larger_windows=larger, limits_021=limits, limits_024=data["storage_limits_024"])


def performance(data, scores, windows):
    """Use identical query groups for both launches and the paired 0.22a exact reader."""
    fail = []
    sizes = data["sizes"]
    groups = data["audit"] | data["long_phrases"]
    peak = max(count(w["current"]["import"]["peak_rss_kib"], 1) for w in windows)
    require(peak == data["import_peak_kib"], "incorrect import memory")
    elapsed = {who: sum(positive(w[who]["import"]["seconds"]) for w in windows)
               for who in ("prior", "current")}
    require(elapsed == data["paired_import_s"], "incorrect paired import times")
    if elapsed["current"] > elapsed["prior"]:
        fail.append("speed.ingest")
    startup = [positive(sizes[who]["startup_s"]) for who in READERS]
    if max(startup[1:]) > startup[0]:
        fail.append("speed.startup")
    timings, misses = {}, {}
    for key in ("loopback_http", *scores):
        rows, internal = [], []
        expected = scores["ordinary" if key == "loopback_http" else key]["queries"]
        for who in READERS:
            if key == "loopback_http":
                m = sizes[who][key]
                require(m["warmup"] == expected and m["requests"] == 2*expected, "wrong HTTP workload")
                trials = [m]
            else:
                timing = sizes[who]["timing"][key]
                trials = timing["rounds"]
                require(len(trials) == 3 and all(t["requests"] == expected for t in trials),
                        "incomplete timing passes")
                engines = timing["engine_rounds"]
                require(len(engines) == 3 and all(e["requests"] == expected and positive(e["mean_ms"]) and
                        positive(e["p50_ms"]) <= positive(e["p95_ms"]) <= positive(e["p99_ms"])
                        for e in engines), "invalid engine timing passes")
                internal.append({k: median(e[k] for e in engines) for k in ("mean_ms", "p50_ms", "p95_ms", "p99_ms")})
                m = {k: median(t[k] for t in trials) for k in ("requests", *METRICS)}
                require(timing["median"] == m, "incorrect timing median")
            for t in trials:
                require(positive(t["requests_per_second"]) and
                        positive(t["p50_ms"]) <= positive(t["p95_ms"]) <= positive(t["p99_ms"]),
                        "invalid timing measurement")
            rows.append(m)
        timings[key] = dict(qps=[r["requests_per_second"] for r in rows],
                            **{k: [r[k] for r in rows] for k in METRICS[1:]})
        if key != "loopback_http":
            timings[key]["engine_ms"] = internal
            timings[key]["first_ms"] = [positive(groups[key][who]["elapsed_s"])*1000/expected for who in READERS]
            for i, ratios in enumerate(("speed_ratio", "restart_speed_ratio"), 1):
                require(data[ratios][key] == rows[i]["requests_per_second"]/rows[0]["requests_per_second"],
                        "incorrect throughput ratio")
        for i in (1, 2):
            bad = [k for k in METRICS if (rows[i][k] < rows[0][k] if k == "requests_per_second"
                                           else rows[i][k] > rows[0][k])]
            if bad:
                misses.setdefault(key, {})[READERS[i]] = bad
    if misses:
        fail.append("speed.search")
    for who, ratio in (("", "speed_ratio"), ("restart_", "restart_speed_ratio")):
        for key in ("ordinary", "phrases"):
            check = who + ("ordinary" if key == "ordinary" else "phrase") + "_speed_preserved"
            require(data["checks"][check] is (data[ratio][key] >= 1), "inconsistent performance gates")
    return dict(passed=not fail, failures=fail, import_seconds=elapsed, import_peak_kib=peak, startup_seconds=startup,
                reader_peak_kib=[count(sizes[who]["peak_with_long_kib"], 1) for who in READERS],
                timings=timings, slower=misses)


def verify(suite, data, controls):
    old = pinned(("snapshot" if suite == "frozen" else suite) + "-0.21a")
    windows = inputs(data, old)
    require(data["suite"] == suite and data["target"] == data["verified"] and
            data["baseline21"] == BASE and data["control22"] == CONTROL and data["ram_mib"] == 4096 and
            data["flags"] == ["--balanced", "--snapshot-swap", "--exact-phrases"], "unmatched test settings")
    require(data.get("reader_epoch") == 1797379200 and not data.get("reference_drift"),
            "missing benchmark time or changed reference")
    audit, restart = quality(data, controls[data["expanded_sha256"]], old.get("web", old))
    live = updates(data["updates"], data["target"])
    modes = readers(data)
    gates = ("all_exact", "stable_publication", "no_source_replay", "same_answers_after_restart",
             "same_flags_after_restart", "all_lists_exact_after_restart", "complete_after_restart",
             "update_coverage", "update_phrases")
    require(all(data["checks"][k] is True for k in gates)
            and all(data["checks"][key + suffix] is True for key in audit for suffix in ("_parity", "_complete")),
            "inconsistent quality flags")
    disk = storage(data, old, windows)
    speed = performance(data, audit, windows)
    source_bytes = sum(w["current"]["input_bytes"] for w in windows)
    return dict(passed=disk["passed"] and speed["passed"], exact=True, documents=data["verified"],
                windows=len(windows), reader_epoch=data["reader_epoch"], source_bytes=source_bytes,
                input_sha256=data.get("manifest_sha256", data.get("original_sha256")),
                expanded_sha256=data["expanded_sha256"], storage=disk, restart=restart, readers=modes,
                quality=audit, updates=live, performance=speed)


def decide(paths, candidate=None):
    reference = pinned("reference23/probes-0.22a")
    require(reference["revision"] == CONTROL and reference["baseline_revision"] == FULL, "invalid reference")
    ram = pinned("reference23/probes-0.23a-ram")
    require(ram["revision"] == "dfb03d141b0753c592c80aed03d2eb74df1c200d" and
            len(ram["by_identity"]) == len(SUITES) and
            all(row == reference["by_identity"].get(key) for key, row in ram["by_identity"].items()), "RAM and positional reference discrepancy")
    binary = sha256(candidate.read_bytes()).hexdigest() if candidate is not None else None
    profiles, invalid = {}, {}
    revision = versions = None
    for suite, path in paths.items():
        try:
            row = read(path)
            result = verify(suite, row, ram["by_identity"])
            require(binary is None or row["versions"]["current"] == binary, "candidate binary hash mismatch")
            if revision is None:
                revision, versions = row["revision"], row["versions"]
            require(row["revision"] == revision and row["versions"] == versions,
                    "reports mix revisions or binaries")
            profiles[suite] = result
        except (OSError, ValueError, KeyError, TypeError, IndexError, AttributeError, ArithmeticError) as error:
            invalid[suite] = f"{type(error).__name__} {error}"
    valid = bool(profiles) and not invalid
    return dict(valid=valid, all_suites_verified=valid and profiles.keys() == SUITES.keys(), exact=valid,
                storage_passed=valid and all(s["storage"]["passed"] for s in profiles.values()),
                performance_passed=valid and all(s["performance"]["passed"] for s in profiles.values()),
                passed=valid and all(s["passed"] for s in profiles.values()), invalid=invalid,
                revision=revision, versions=versions, candidate_sha256_checked=binary,
                exact_reference=CONTROL, ram_reference=ram["revision"],
                reader_order=list(READERS), notes=[
                    "Only selected reports are evaluated. The 100k workload is the first 100k of the million.",
                    "Aggregate evidence checks ranked URL hashes and counts against archived controls. Raw hits remain private.",
                    "Each restart uses a new process. The file cache may be warm. Zero replay is a driver protocol assertion.",
                    "Memory estimates and process peak RSS are separate from total on-disk store sizes.",
                    "Reader arrays compare 0.22a Exact, compressed 0.25a, then its restart.",
                    "Strict speed gates compare import, startup, paired HTTP throughput and p50/p95/p99. Engine times are diagnostic.",
                    "Storage includes observed and reported publication peaks, updates and the worst prefix."
                ], profiles=profiles)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input-dir", type=Path, default=DOCS)
    parser.add_argument("--suite", choices=SUITES, help="verify only this workload")
    parser.add_argument("--candidate", type=Path, help="also hash the 0.25a executable and check the recorded identity")
    parser.add_argument("--frozen", type=Path)
    parser.add_argument("--global-100k", type=Path)
    parser.add_argument("--million", type=Path)
    parser.add_argument("--strict", action="store_true", help="exit 1 for any measured speed or storage miss")
    args = parser.parse_args()
    paths = {suite: override or args.input_dir / filename for (suite, filename), override in
             zip(SUITES.items(), (args.frozen, args.global_100k, args.million))
             if not args.suite or args.suite == suite}
    try:
        summary = decide(paths, args.candidate)
    except (OSError, ValueError, KeyError, TypeError) as error:
        summary = dict(valid=False, passed=False, invalid={"input": str(error)})
    print(json.dumps(summary, indent=2, allow_nan=False))
    if not summary["valid"]:
        return 2
    return int(args.strict and not summary["passed"])


if __name__ == "__main__":
    raise SystemExit(main())
