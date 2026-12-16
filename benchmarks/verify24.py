"""Audit the fixed 0.24a experiments offline. Print a JSON summary.

python3 -I benchmarks/verify24.py --strict [--input-dir docs]
Exit 2 for missing, inconsistent or invalid evidence. With --strict, exit 1 for
a measured miss. The optional cost24.json measures a separate reversible codec.
It contributes neither storage nor search results to the reader under test.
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
    "snapshot-0.21a": "f5174ee53133d2013b73187a86baf1d1b181bcc47cf68e686188882b76762007",
    "global-100k-0.21a": "726aea7857b17cb48dcde8ec4b01652847f4359e5711adbad2fb6f9c036539c0",
    "global-million-0.21a": "ce49990ce2af3888dd7168e3fd866b22d590decada19bb123d629d945de7f479",
    "reference23/probes-0.22a": "69777c855f9c740209198ff1795cf3975f787ebeccd47d344f6a25eaabc83d29",
}
SUITES = {"frozen": "frozen24.json", "global-100k": "global24.json", "global-million": "million24.json"}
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


def inputs(data, old, engines):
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
                and data["ingest"]["current"]["input_bytes"] == 178_575_834 and not data["objects"], "original WET identity mismatch")
        return [data["ingest"]]
    require(all(data[k] == old[k] for k in ("manifest_sha256", "target", "ingested", "expanded_sha256",
                                            "prior_excluded", "batch_pages")), "wrong global population")
    fields = ("object", "uncompressed_sha256", "selection_sha256", "source_bytes", "pool_sha256",
              "indexed", "expanded_sha256", "conversions", "excluded", "selected")
    for row, expected in zip(data["objects"], old["objects"], strict=True):
        require(all(row[k] == expected[k] for k in fields),
                f"selection drift at {expected['indexed']} documents")
    return data["objects"]


def check_group(group, ref, old):
    n, hits = ref["queries"], ref["baseline_hits"]
    require(group["query_sha256"] == ref["query_sha256"] and
            group["full"]["ordered_sha256"] == ref["ordered_sha256"] and
            group["full"]["partial"] == [], "changed queries or positional rankings")
    if old:
        prior = old.get("engines", old)
        require(old["query_sha256"] == ref["query_sha256"] and
                prior["full"]["ordered_sha256"] == ref["ordered_sha256"] and
                prior["current"]["ordered_sha256"] == group["prior"]["ordered_sha256"],
                "0.21a control drift")
    out = dict(queries=n, reference_hits=hits)
    seen = {}
    for who, key in zip(READERS, ("prior_agreement", "agreement", "restart_agreement")):
        profile, score = group[who], group[key]
        order = digest(profile["ordered_sha256"])
        partial = profile["partial"]
        require(type(partial) is list and all(count(i) < n for i in partial) and
                partial == sorted(set(partial)) and profile["atlas_queries"] == n, "invalid probe coverage")
        same, shared, returned = (count(score[k]) for k in ("identical_lists", "common_hits", "hits"))
        nonempty = count(score["nonempty_reference_lists"], 1)
        answered = count(score["queries_with_hits"])
        both = count(score["identical_nonempty_lists"])
        require(score["queries"] == n and score["baseline_hits"] == hits and nonempty <= n and
                nonempty == group["prior_agreement"]["nonempty_reference_lists"] and
                answered <= n and answered <= returned <= 10*answered and nonempty <= hits <= 10*nonempty and
                both <= min(nonempty, answered, same, shared) and
                same - both <= n - max(nonempty, answered) and shared <= min(returned, hits) and
                score["fraction"] == shared/hits and (order == ref["ordered_sha256"]) == (same == n),
                "inconsistent overlap counts or ordered hash")
        if same == n:
            require(hits == returned == shared and both == nonempty == answered, "false perfect agreement")
        require(order not in seen or seen[order] == score, "same rankings with inconsistent counts")
        seen[order] = score
        if who == "prior" and old:
            archived = old.get("full_vs_current", old["agreement"])
            require(all(score[k] == archived[k] for k in ("common_hits", "hits", "identical_lists")),
                    "prior overlap mismatch")
        out[who] = dict(ordered=same, shared=shared, returned=returned, partial=len(partial))
    return out


def quality(data, control, old, fail):
    require(set(data["audit"]) == set(COMMON) and set(data["long_phrases"]) == set(LONG),
            "missing or extra query group")
    groups = data["audit"] | data["long_phrases"]
    scores = {k: check_group(g, control[k], old["audit"].get(k)) for k, g in groups.items()}
    for key, row in scores.items():
        if any(row[who]["ordered"] < row["queries"] for who in ("current", "restart")):
            fail.append("rank." + key)
        if any(row[who]["partial"] for who in ("current", "restart")):
            fail.append("partial." + key)
    summary = dict(queries=sum(r["queries"] for r in scores.values()),
                   identical_to_reference=sum(r["restart"]["ordered"] for r in scores.values()),
                   identical_to_first=all(g["current"]["ordered_sha256"] == g["restart"]["ordered_sha256"]
                                          for g in groups.values()),
                   partial_flags_unchanged=all(g["current"]["partial"] == g["restart"]["partial"]
                                               for g in groups.values()),
                   partial_queries=sum(r["restart"]["partial"] for r in scores.values()))
    require(data["restart"] == summary, "restart summary disagrees with probes")
    summary["source_replayed_bytes"] = count(data["sizes"]["restart"]["source_replayed_bytes"])
    if summary["source_replayed_bytes"] or not summary["identical_to_first"] or not summary["partial_flags_unchanged"]:
        fail.append("restart")
    return scores, summary


def updates(row, n, fail):
    checks = row["phrase_checks"]
    stages = ("edit", "remove", "compact")
    require(row["clone"] is (n >= 100_000) and count(row["continuity"], 3) and
            count(row["compacted_buckets"], 1) and count(row["observed"]["samples"], 1) and
            count(row["peak_bytes"], 1) >= count(row["observed"]["sampled_peak_bytes"], 1) and
            row["peak_bytes_per_page"] == row["peak_bytes"]/(n-1), "invalid update measurements")
    require(set(checks) == {s+"_"+q for s in stages for q in ("pair", "four_words")} and
            all(type(item[k]) is bool for item in checks.values() for k in ("correct", "partial")),
            "invalid update tests")
    correct = sum(c["correct"] for c in checks.values())
    partial = sum(c["partial"] for c in checks.values())
    if correct != len(checks):
        fail.append("updates.answers")
    if partial:
        fail.append("updates.partial")
    return dict(searches=row["continuity"], maximum_ms=positive(row["maximum_search_ms"]),
                visible_s={s: positive(row[s+"_visible_s"]) for s in stages},
                checks=len(checks), correct=correct, partial=partial, peak_bytes=row["peak_bytes"])


def storage(data, ref, windows, fail):
    n, sizes = data["target"], data["sizes"]
    current, prior = sizes["current"], sizes["prior"]
    tokens = count(prior["reader"]["tokens"], 1)
    for who in READERS:
        for phase in ("reader", "reader_after"):
            reader = sizes[who][phase]
            require(reader["documents"] == n and reader["tokens"] == tokens and
                    reader["publication"] == sizes[who]["reader"]["publication"] and
                    count(reader["publication"], 1) and not reader.get("ram_positions"),
                    "reader coverage, generation or mode mismatch")
    order = current["reader"]
    fields = ("order_bytes", "supplement_bytes", "supplement_pair_rows", "relocated_pair_rows")
    components = {k: count(order[k]) for k in fields}
    if "gap_bytes" in order:
        components["gap_bytes"] = count(order["gap_bytes"])
    require(components["supplement_bytes"] + components.get("gap_bytes", 0) <=
            components["order_bytes"] <= current["directory_bytes"], "impossible order costs")
    for who in ("current", "restart"):
        for phase in ("reader", "reader_after"):
            require(all(sizes[who][phase][k] == v for k, v in components.items()) and
                    sizes[who][phase]["publication"] == order["publication"], "position metadata changed")
    components["bits_per_page"] = 8*order["order_bytes"]/n
    components["bits_per_indexed_token"] = 8*order["order_bytes"]/tokens
    if order["supplement_pair_rows"]:
        components["supplement_bits_per_row"] = 8*order["supplement_bytes"]/order["supplement_pair_rows"]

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
    violations = []
    step = n if n == 20_955 else 20_000
    for i, (w, baseline) in enumerate(zip(windows, expected, strict=True), 1):
        c, p = w["current"], w["prior"]
        input_size = 178_575_834 if n == 20_955 else w["source_bytes"]
        require(w["indexed"] == i*step and count(w["monitor"]["samples"], 1) and
                all(w[k]["indexed"] == step and w[k]["input_bytes"] == input_size
                    for k in ("full", "current", "prior")) and
                all(count(r["publications"], 1) and count(r["writer_peak_bytes"], 1) for r in (c, p)),
                "incomplete window")
        peak = max(c["writer_peak_bytes"], c["directory_bytes"], count(w["monitor"]["sampled_peak_bytes"], 1))
        require(w["peak_bytes"] == peak and count(w["prior_peak_bytes"], 1) >=
                max(p["directory_bytes"], p["writer_peak_bytes"]), "inconsistent publication peak")
        excess = peak > min(baseline["peak_bytes"], w["prior_peak_bytes"])
        for field in ("directory_bytes", "allocated_bytes", "writer_peak_bytes"):
            limit = min(count(p[field], 1), baseline["current"].get(field, p[field]))
            excess |= count(c[field], 1) > limit
        if excess:
            violations.append(w["indexed"])
    if violations:
        fail.append("storage.windows")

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
    if closed > min(archive, paired) or max(serving, preopen) > min(archive, paired_serving):
        fail.append("storage.directory")
    block_limit = min(count(prior["allocated_bytes"], 1), ceiling.get("allocated_bytes", prior["allocated_bytes"]))
    if (count(current["allocated_bytes"], 1) > block_limit or
            max(allocated, count(sizes["restart"]["allocated_bytes"], 1)) > live("allocated_bytes", "prior")):
        fail.append("storage.allocated")
    if edit > edit_limit or peak > peak_limit or max(peak, rolling) >= 1000:
        fail.append("storage.peak")
    return dict(closed=closed, serving=serving, before_reopen=preopen, serving_allocated=allocated,
                archived=archive, prior_closed=paired, prior_serving=paired_serving,
                serving_bytes_per_page=serving/n, serving_delta_bytes=serving-paired_serving,
                peak_bytes_per_page=peak, archived_peak_bytes_per_page=peak_limit,
                worst_window_bytes_per_page=rolling, larger_windows=violations,
                order=components, tokens=tokens)


def performance(data, scores, windows, fail):
    """Compare like for like. Prior long-quote timings can include empty responses."""
    sizes = data["sizes"]
    groups = data["audit"] | data["long_phrases"]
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
        rows = []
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
                m = {k: median(t[k] for t in trials) for k in ("requests", *METRICS)}
                require(timing["median"] == m, "incorrect timing median")
            for t in trials:
                require(positive(t["requests_per_second"]) and
                        positive(t["p50_ms"]) <= positive(t["p95_ms"]) <= positive(t["p99_ms"]),
                        "invalid timing measurement")
            rows.append(m)
        timings[key] = dict(qps=[r["requests_per_second"] for r in rows],
                            p95_ms=[r["p95_ms"] for r in rows])
        if key != "loopback_http":
            timings[key]["first_ms"] = [positive(groups[key][who]["elapsed_s"])*1000/expected for who in READERS]
            for i, ratios in enumerate(("speed_ratio", "restart_speed_ratio"), 1):
                require(data[ratios][key] == rows[i]["requests_per_second"]/rows[0]["requests_per_second"],
                        "incorrect throughput ratio")
        if key not in LONG:
            for i in (1, 2):
                bad = [k for k in METRICS if (rows[i][k] < rows[0][k] if k == "requests_per_second"
                                               else rows[i][k] > rows[0][k])]
                if bad:
                    misses.setdefault(key, {})[READERS[i]] = bad
    if misses:
        fail.append("speed.search")
    return dict(import_seconds=elapsed, startup_seconds=startup,
                reader_peak_kib=[count(sizes[who]["peak_with_long_kib"], 1) for who in READERS],
                timings=timings, slower=misses)


def verify(suite, data, controls):
    old = pinned(("snapshot" if suite == "frozen" else suite) + "-0.21a")
    windows = inputs(data, old, {"current", "prior", "full"})
    require(data["suite"] == suite and data["target"] == data["verified"] and
            data["baseline21"] == BASE and data["control22"] == CONTROL and data["ram_mib"] == 4096 and
            data["flags"] == ["--balanced", "--snapshot-swap"], "unmatched test settings")
    require(data.get("reader_epoch") == 1797379200 and not data.get("reference_drift"),
            "missing benchmark time or changed reference")
    diagnostic = None
    if suite == "global-million":
        sample = data["clock_diagnostic"]
        control = controls[data["expanded_sha256"]]["ordinary"]
        require(sample["epoch"] == 1797397020 and sample["query_sha256"] == control["query_sha256"],
                "clock comparison used a different time or query set")
        diagnostic = dict(epoch=sample["epoch"],
            different_order=digest(sample["ordered_sha256"]) != control["ordered_sha256"])
    fail = []
    audit, restart = quality(data, controls[data["expanded_sha256"]], old.get("web", old), fail)
    live = updates(data["updates"], data["target"], fail)
    disk = storage(data, old, windows, fail)
    speed = performance(data, audit, windows, fail)
    source_bytes = sum(w["current"]["input_bytes"] for w in windows)
    return dict(passed=not fail, failures=fail, documents=data["verified"], windows=len(windows),
                reader_epoch=data["reader_epoch"], clock_diagnostic=diagnostic,
                source_bytes=source_bytes, input_sha256=data.get("manifest_sha256", data.get("original_sha256")),
                expanded_sha256=data["expanded_sha256"], storage=disk, restart=restart,
                quality=audit, updates=live, performance=speed)


def codec(data):
    windows = inputs(data, pinned("global-million-0.21a"), {"full", "example"})
    required = {"documents", "tokens", "body_tokens", "ideal_permutation_bits", "permutation_bytes",
                "bag_bytes", "bwt_order_bytes", "normalized_body_bytes", "self_contained_ans_bytes",
                "self_contained_bwt_bytes"}
    totals = {}
    for window in windows:
        m = window["metrics"]
        require(required <= m.keys() and (not totals or m.keys() == totals.keys()), "codec schema changed")
        require(m["documents"] == 20_000 and count(m["tokens"], 1) >= count(m["body_tokens"], 1)
                and m["self_contained_ans_bytes"] == m["bag_bytes"] + m["permutation_bytes"]
                and m["self_contained_bwt_bytes"] == m["bag_bytes"] + m["bwt_order_bytes"],
                "inconsistent order and dictionary costs")
        if "predicted_order_bytes" in m:
            require(m.get("self_contained_predicted_bytes") == m["bag_bytes"] + m["predicted_order_bytes"],
                    "incorrect adaptive order cost")
        for key, value in m.items():
            if key.endswith("_bytes"):
                count(value, 1)
            totals[key] = totals.get(key, 0) + positive(value)
    require(totals == data["totals"] and totals["documents"] == data["target"], "incorrect codec totals")
    return dict(revision=data["revision"], versions=data["versions"], expanded_sha256=data["expanded_sha256"],
                documents=totals["documents"], tokens=totals["tokens"], body_tokens=totals["body_tokens"],
                ideal_permutation_bits_per_body_token=totals["ideal_permutation_bits"]/totals["body_tokens"],
                bytes_per_page={k: v/totals["documents"] for k, v in totals.items() if k.endswith("_bytes")},
                bits_per_body_token={k: 8*v/totals["body_tokens"] for k, v in totals.items() if k.endswith("_bytes")})


def decide(paths):
    reference = pinned("reference23/probes-0.22a")
    require(reference["revision"] == CONTROL and reference["baseline_revision"] == FULL, "invalid reference")
    profiles, invalid = {}, {}
    revision = versions = diagnostic = None
    for suite, path in paths.items():
        try:
            row = read(path)
            if suite == "codec":
                diagnostic = codec(row)
                continue
            result = verify(suite, row, reference["by_identity"])
            if revision is None:
                revision, versions = row["revision"], row["versions"]
            require(row["revision"] == revision and row["versions"] == versions,
                    "replay evidence mixes revisions or binaries")
            profiles[suite] = result
        except (OSError, ValueError, KeyError, TypeError, IndexError, AttributeError, ArithmeticError) as error:
            invalid[suite] = f"{type(error).__name__} {error}"
    valid = not invalid and profiles.keys() == SUITES.keys()
    return dict(valid=valid, passed=valid and all(s["passed"] for s in profiles.values()), invalid=invalid,
                revision=revision, versions=versions, reader_order=list(READERS), notes=[
                    "Recomputed from aggregate reports and pinned reference hashes. Raw result URLs are private.",
                    "Each order hash covers one group of ranked URL lists. Partial coverage fails even if the group matched.",
                    "The 100k set is a prefix of the million. Global input_sha256 identifies the manifest. Frozen input_sha256 identifies the WET.",
                    "The restart replaces the process. The operating system file cache may be warm.",
                    "Zero replay bytes describes the driver protocol. The driver supplies no source during restart.",
                    "Timing arrays follow reader_order. Strict checks compare paired startup and import times, throughput, p50, p95 and p99.",
                    "First probe times include identity checks. They and unsupported 0.21a long-quote timings are diagnostic.",
                    "Codec results are separate. Permutations and BWT order require a bag. Ideal permutation cost assumes uniform order given counts.",
                ], profiles=profiles, codec=diagnostic)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input-dir", type=Path, default=DOCS)
    parser.add_argument("--frozen", type=Path)
    parser.add_argument("--global-100k", type=Path)
    parser.add_argument("--million", type=Path)
    parser.add_argument("--codec", type=Path, help="defaults to cost24.json when present")
    parser.add_argument("--strict", action="store_true", help="exit 1 for a measured regression or incomplete coverage")
    args = parser.parse_args()
    paths = {suite: override or args.input_dir / filename for (suite, filename), override in
             zip(SUITES.items(), (args.frozen, args.global_100k, args.million))}
    if args.codec or (args.input_dir / "cost24.json").exists():
        paths["codec"] = args.codec or args.input_dir / "cost24.json"
    try:
        summary = decide(paths)
    except (OSError, ValueError, KeyError, TypeError) as error:
        summary = dict(valid=False, passed=False, invalid={"reference": str(error)})
    print(json.dumps(summary, indent=2, allow_nan=False))
    if not summary["valid"]:
        return 2
    return int(args.strict and not summary["passed"])


if __name__ == "__main__":
    raise SystemExit(main())
