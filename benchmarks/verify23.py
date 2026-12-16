"""Recompute 0.23a replay checks from workflow JSON, without network or binaries.

python3 -I benchmarks/verify23.py [--input-dir docs] [--strict]
Print JSON. False means a miss. Null means missing or incomparable evidence.
Only --strict returns 1 for an unmet or unverified requirement. Each shard
has independent rankings. The 100k RAM checkpoint has no separate edit test.
"""
import argparse
from collections import Counter
import json
import math
import operator
from pathlib import Path
import re
from statistics import median

DOCS = Path(__file__).resolve().parents[1] / "docs"
SUITES = {"frozen23": ("frozen", "snapshot", 20_955), "matched23": ("matched", "unseen", 100_000),
          "global23": ("global-100k", "global-100k", 100_000),
          "million23": ("global-million", "global-million", 1_000_000)}
FILES = [*SUITES, "frozen23ram", "global23ram", "million23ram"]
OPS = {"=": operator.eq, ">=": operator.ge, "<=": operator.le, "<": operator.lt, ">": operator.gt}
BASE21 = "833d677bd2400ab67ba7f60d5d7d609f9005a26c"
CONTROL22 = "56b033a5c12f3efd7ac62277bc1539e1074bc546"
PREVIOUS = "e8a673cd6a8189e37590d804ad401e5e83bb2b98"


def read(path):
    def finite(value):
        if not math.isfinite(float(value)):
            raise ValueError("nonfinite number")
        return float(value)
    row = json.loads(path.read_text(encoding="utf-8"), parse_constant=finite, parse_float=finite)
    if not isinstance(row, dict):
        raise ValueError("expected an object")
    return row


class Report:
    def __init__(self):
        self.metrics = {}

    def add(self, name, actual, target=None, op="=", *, required=True, **details):
        ok = None
        if actual is not None and target is not None:
            ok = isinstance(actual, bool) == isinstance(target, bool) and OPS[op](actual, target)
        self.metrics[name] = dict(actual=actual, target=target, op=op, passed=ok,
                                  required=required, **details)

    def done(self):
        counts = Counter("unknown" if r["passed"] is None else "pass" if r["passed"] else "fail"
                         for r in self.metrics.values() if r["required"])
        return dict(passed=False if counts["fail"] else None if counts["unknown"] else True,
                    required_counts=counts, metrics=self.metrics)


def size(row, field):
    return row.get("current", {}).get(field) if field != "peak_bytes" else row.get(field)


def reader_ok(row, n):
    return (row.get("documents") == n and row.get("publication", 0) > 0
            and row.get("ram_positions") is True and row.get("exact_phrases") is True
            and row.get("unverified_pages") == 0 and row.get("over_limit") is False)


def windows(report, data, old, n, ram):
    """Report each excess against its own 0.21a window, even in a partial run."""
    add = report.add
    if n < 100_000:
        stage = old["peaks"]["stages"]["first_publication"]
        before = [dict(indexed=n, peak_bytes=stage["bytes"],
                       current=dict(writer_peak_bytes=stage["writer_bytes"]))]
        rows = [data["ingest"]] if "ingest" in data else []
        step = n
    else:
        step = 20_000
        before = [b for b in old["objects"] if b.get("indexed")]
        rows = [b for b in data.get("objects", []) if b.get("indexed")]
        for k in ("batch_pages", "prior_excluded", "ingested"):
            add("coverage."+k, data.get(k), old[k])
    add("coverage.windows", len(rows), n//step)
    if not rows:
        return None, None
    fields = ["peak_bytes", "writer_peak_bytes"]
    if n >= 100_000:
        fields.extend(("directory_bytes", "allocated_bytes"))
    for field in fields:
        differences = [(b["indexed"], size(b, field), size(o, field)) for b, o in zip(rows, before)]
        worst = max(differences, key=lambda x: x[1]-x[2])
        add("windows."+field, worst[1], worst[2], "<=", worst_delta_at=worst[0],
            larger=[i for i, a, b in differences if a > b])
    valid = []
    for i, row in enumerate(rows, 1):
        m = row["current"]
        peak = max(m["writer_peak_bytes"], m["directory_bytes"], row["monitor"]["sampled_peak_bytes"],
                   row.get("open", {}).get("directory_bytes", 0))
        if (row["indexed"] == step*i and m["indexed"] == row["full"]["indexed"] == step
                and m["publications"] > 0 and row["peak_bytes"] == peak
                and min(m["writer_peak_bytes"], m["directory_bytes"], m["allocated_bytes"]) > 0
                and row["monitor"]["samples"] > 0):
            valid.append(i)
    add("coverage.consistent_windows", len(valid), len(rows))
    if ram and n >= 100_000:
        failed = [b["indexed"] for b in rows if not reader_ok(b.get("reader", {}), b["indexed"])]
        add("coverage.live_windows", len(rows)-len(failed), len(rows), failed=failed)
    peak = max(r["peak_bytes"] for r in rows)
    per_page = max(r["peak_bytes"]/r["indexed"] for r in rows)
    add("windows.max_bytes_per_page", per_page, 1000, "<")
    add("windows.publication_peak_bytes", peak, max(b["peak_bytes"] for b in before), "<=")
    add("windows.import_peak_kib", max(r["current"]["import"]["peak_rss_kib"] for r in rows),
        required=False)
    if n >= 100_000:
        add("speed.import_seconds", sum(r["current"]["seconds"] for r in rows),
            sum(r["current"]["seconds"] for r in before[:len(rows)]), "<=", required=False)
    return (peak/n, per_page) if len(rows) == len(before) else (None, None)


def storage(report, data, old, n, ram, edits):
    add = report.add
    initial, window = windows(report, data, old, n, ram)
    add("bytes.bootstrap_per_page", data.get("bootstrap_peak_bytes_per_page"), initial)
    add("bytes.max_window_per_page", data.get("max_batch_peak_bytes_per_page"), window)
    current = data.get("sizes", {}).get("current", {})
    ceiling = old["sizes"]["current"]
    serving = current if ram else current.get("serving", {})
    for field in ("directory_bytes", "allocated_bytes"):
        add("bytes."+field, current.get(field), ceiling.get(field), "<=", required=field in ceiling,
            state="open" if ram else "after_check")
        prior = data.get("sizes", {}).get("prior", {}).get("serving", {})
        add("bytes.serving_"+field, serving.get(field), prior.get(field), "<=", required=not ram or bool(prior))
        add("bytes.serving_cap_"+field, serving.get(field), 1000*n, "<")
    if ram:
        add("bytes.wal", current.get("wal_bytes"), 0)
        add("bytes.shm", current.get("shm_bytes"), required=False)
        for key, field, suffix in (("excluding_sidecars", "directory_bytes", "bytes"),
                                   ("allocated_excluding_sidecars", "allocated_bytes", "allocated")):
            add("bytes."+key, current.get(key), ceiling.get(field), "<=", required=field in ceiling)
            if field in current:
                add("bytes.accounted_"+field, current.get(key),
                    current[field]-current["shm_"+suffix]-current["wal_"+suffix])
    peak_limit = old.get("peak_bytes_per_page")
    if peak_limit is None:
        peak_limit = max(s["bytes_per_page"] for s in old["peaks"]["stages"].values())
    peak = data.get("peak_bytes_per_page")
    add("bytes.peak_per_page", peak, peak_limit, "<=")
    add("bytes.total_per_page", peak, 1000, "<")
    add("bytes.published_per_page", data.get("published_bytes_per_page"), ceiling["directory_bytes"]/n, "<=")
    if "directory_bytes" in current:
        published = current["directory_bytes"]/n
        add("bytes.published_accounted", data.get("published_bytes_per_page"), published)
        add("bytes.positive", published, 0, ">")
        if ram:
            add("bytes.without_sidecars_per_page", data.get("without_sidecars_bytes_per_page"),
                current["excluding_sidecars"]/n)
    update = data.get("updates", {})
    if edits:
        limit = (old["updates"]["peak_bytes"] if n >= 100_000 else
                 max(old["peaks"]["stages"][k]["bytes"] for k in ("recrawl_and_removal", "swap")))
        add("bytes.update_peak", update.get("peak_bytes"), limit, "<=")
        add("bytes.update_cap", update.get("peak_bytes"), (n-1)*1000, "<")
        add("bytes.update_includes_monitor", update.get("peak_bytes"),
            update.get("observed", {}).get("sampled_peak_bytes"), ">=")
        if "peak_bytes" in update:
            add("bytes.update_per_page", update.get("peak_bytes_per_page"), update["peak_bytes"]/(n-1))
        if ram:
            for name in ("idle_before_edit", "after_reader_exit", "closed_after_updates"):
                pages = n if name == "idle_before_edit" else n-1
                for field in ("directory_bytes", "allocated_bytes"):
                    add("bytes."+name+"."+field, data.get(name, {}).get(field), pages*1000, "<")
    parts = [initial, data.get("published_bytes_per_page")]
    if edits:
        parts.append(update.get("peak_bytes_per_page"))
    if ram and edits:
        sampled = data.get("lifetime", {}).get("sampled_peak_bytes")
        add("bytes.lifetime_sampled", sampled, n*1000, "<")
        parts.append(sampled/n if sampled else None)
    if not ram:
        parts.append(serving["directory_bytes"]/n if "directory_bytes" in serving else None)
    add("bytes.peak_accounted", peak, max(parts) if None not in parts else None)


def updates(report, data, old, n, ram):
    add = report.add
    row = data.get("updates", {})
    add("updates.continuity", row.get("continuity"), 0, ">")
    add("updates.compacted_buckets", row.get("compacted_buckets"), 0, ">")
    add("updates.clone", row.get("clone"), not ram and n >= 100_000)
    if ram:
        add("updates.transitions_without_coverage", row.get("transitions_without_coverage"), 0)
        add("updates.after_exit_identity", bool(re.fullmatch("[0-9a-f]{64}",
            data.get("identity_after_updates", ""))) if "identity_after_updates" in data else None, True)
    for stage in ("edit", "remove", "compact"):
        if ram:
            reader = row.get(stage+"_reader")
            add("coverage."+stage, reader_ok(reader, n if stage == "edit" else n-1) if reader else None, True)
        for kind in (("marker", "pair", "four_words") if ram else ("pair", "four_words")):
            key = stage+"_"+kind
            answer = row.get("phrase_checks", {}).get(key)
            if isinstance(answer, dict):
                add("updates."+key+"_partial", answer.get("partial"), False)
                answer = answer.get("correct")
            add("updates."+key, answer, True)
    for key in ("maximum_search_ms", "edit_visible_s", "remove_visible_s", "compact_visible_s"):
        add("updates."+key, row.get(key), old.get("updates", {}).get(key), "<=", required=False)


def warm(group, count):
    rows = group.get("rounds", [])
    if len(rows) != 3 or any(r["requests"] != count for r in rows):
        return {}
    values = {k: median(r[k] for r in rows)
              for k in ("requests", "requests_per_second", "p50_ms", "p95_ms", "p99_ms")}
    if any(not (0 < r["p50_ms"] <= r["p95_ms"] <= r["p99_ms"])
           or r["requests_per_second"] <= 0 for r in rows):
        return {}
    return values


def compare_groups(report, data, old, reference, ram, paired):
    add = report.add
    sizes = data.get("sizes", {})
    current = sizes.get("current", {})
    same_job = not ram or "prior" in sizes
    prior = sizes.get("prior", {}) if same_job else paired.get("sizes", {}).get("prior", {})
    add("coverage.reader_documents", current.get("reader", {}).get("documents"), data.get("target"))
    if ram:
        for key in ("reader", "reader_after"):
            r = current.get(key)
            add("coverage."+key, reader_ok(r, data["target"]) if r else None, True)
    for field in ("reader_peak_kib", "peak_with_long_kib", "startup_s"):
        add("resources."+field, current.get(field), prior.get(field), "<=", required=False)
    add("resources.peak_after_updates_kib", data.get("reader_peak_kib_after_updates"), required=False)
    archived = old["sizes"]["current"].get("loopback_http", {})
    http = current.get("loopback_http", {})
    add("speed.http_requests", http.get("requests"), 2*reference["ordinary"]["queries"])
    for key in ("requests_per_second", "p50_ms", "p95_ms", "p99_ms", "maximum_ms"):
        add("speed.http_vs_archive."+key, http.get(key), archived.get(key),
            ">=" if key == "requests_per_second" else "<=", required=False)
    for key, ref in reference.items():
        name = "quality."+key+"."
        long = key.startswith("words_")
        group = data.get("long_phrases" if long else "audit", {}).get(key, {})
        answers = group.get("current", {})
        agreement = group.get("agreement", {})
        count = ref["queries"]
        hits = ref["baseline_hits"]
        add(name+"query_sha256", group.get("query_sha256"), ref["query_sha256"])
        add(name+"control_sha256", group.get("full", {}).get("ordered_sha256"), ref["ordered_sha256"])
        add(name+"ordered_sha256", answers.get("ordered_sha256"), ref["ordered_sha256"])
        add(name+"partial", answers.get("partial"), [])
        add(name+"atlas_queries", answers.get("atlas_queries"), count)
        oldgroup = old["audit"].get(key, {})
        previous = oldgroup.get("engines", oldgroup)
        if not long:
            add(name+"same_probes_021", group.get("query_sha256"), oldgroup["query_sha256"])
            add(name+"same_control_021", group.get("full", {}).get("ordered_sha256"),
                previous["full"]["ordered_sha256"])
            if same_job:
                add(name+"same_prior_021", group.get("prior", {}).get("ordered_sha256"),
                    previous["current"]["ordered_sha256"])
        for field, target in (("queries", count), ("identical_lists", count), ("baseline_hits", hits),
                              ("common_hits", hits), ("hits", hits), ("fraction", 1.0)):
            add(name+field, agreement.get(field), target,
                archived_021=oldgroup.get("full_vs_current", oldgroup.get("agreement", {})).get(field))
        add(name+"identical_nonempty_lists", agreement.get("identical_nonempty_lists"),
            agreement.get("nonempty_reference_lists"))
        if agreement:
            add(name+"nonempty", agreement.get("nonempty_reference_lists"), 0, ">")
            add(name+"queries_with_hits", agreement.get("queries_with_hits"),
                agreement.get("nonempty_reference_lists"))
        name = "speed."+key+"."
        now = current.get("timing", {}).get(key, {})
        base = prior.get("timing", {}).get(key, {})
        a, b = warm(now, count), warm(base, count)
        add(name+"three_rounds", bool(a) and a == now.get("median") if now else None, True)
        if same_job:
            add(name+"prior_three_rounds", bool(b) and b == base.get("median") if base else None, True)
        reason = "unsupported by 0.21a" if long else "same host" if same_job else "different jobs"
        for field in ("requests_per_second", "p50_ms", "p95_ms", "p99_ms"):
            add(name+field, a.get(field), b.get(field), ">=" if field == "requests_per_second" else "<=",
                required=same_job and not long, comparison=reason)
        if a and b:
            ratio = a["requests_per_second"]/b["requests_per_second"]
            add(name+"throughput_ratio", ratio, 1, ">=", required=False, comparison=reason)
            if not ram:
                add(name+"reported_ratio", data.get("speed_ratio", {}).get(key), ratio)
    if ram:
        add("speed.same_host_021", True if same_job else None, True,
            required=data.get("suite") != "global-100k", note="Optional for the 100k interim checkpoint")


def population(report, data, old, refs, n, ram, paired):
    add = report.add
    edits = not (ram and n == 100_000)
    add("coverage.complete", data.get("complete"), True)
    add("coverage.target", data.get("target"), n)
    add("coverage.verified", data.get("verified"), n)
    add("coverage.expanded_sha256", data.get("expanded_sha256"), old["expanded_sha256"])
    if "source_wet_bytes" in old:
        add("coverage.source_wet_bytes", data.get("ingest", {}).get("current", {}).get("input_bytes"),
            old["source_wet_bytes"])
    if ram:
        add("coverage.audit_complete", data.get("audit_complete"), True)
    storage(report, data, old, n, ram, edits)
    if edits:
        updates(report, data, old, n, ram)
    compare_groups(report, data, old, refs["by_identity"][old["expanded_sha256"]], ram, paired)


def verify(report, label, data, paired, refs, version):
    add = report.add
    ram = label.endswith("ram")
    suite, archive, n = SUITES[label.removesuffix("ram")]
    old = read(DOCS/(archive+"-0.21a.json"))
    for key, value in dict(suite=suite, baseline_revision=PREVIOUS, compared_with=old["revision"],
                           control22=CONTROL22, flags=["--balanced", "--snapshot-swap"], ram_mib=4096,
                           revision=version.get("revision")).items():
        add("provenance."+key, data.get(key), value)
    add("provenance.valid_revision", bool(re.fullmatch("[a-f0-9]{40}", data.get("revision") or "")), True)
    add("provenance.positional_reference", refs["baseline_revision"], PREVIOUS)
    add("provenance.exact_reference", refs["revision"], CONTROL22)
    hashes = data.get("versions", {})
    roles = ("full", "current") if ram and "prior" not in data.get("sizes", {}) else ("full", "current", "prior")
    add("provenance.distinct_binaries", len(set(hashes.values())), len(roles))
    for role in roles:
        actual = hashes.get(role)
        add("provenance."+role, actual, version.get(role))
        add("provenance."+role+"_digest", bool(re.fullmatch("[a-f0-9]{64}", actual or "")), True)
    if ram:
        add("provenance.ram_positions_mib", data.get("ram_positions_mib"), 6000)
        add("provenance.continuous_reader", data.get("continuous_reader"), True)
    else:
        add("provenance.baseline21", data.get("baseline21"), BASE21)
    if n >= 100_000:
        add("coverage.manifest_sha256", data.get("manifest_sha256"), old["manifest_sha256"])
        rows = data.get("objects", [])
        add("coverage.objects", len(rows), len(old["objects"]))
        for field in ("object", "uncompressed_sha256", "selected", "selection_sha256",
                      "source_bytes", "pool_sha256", "expanded_sha256", "indexed"):
            failed = [i for i, (a, b) in enumerate(zip(rows, old["objects"]), 1) if a.get(field) != b.get(field)]
            add("coverage.objects."+field, len(failed), 0, mismatches=failed)
        if ram and n == 1_000_000:
            add("coverage.audited_prefix", data.get("audited_prefix"),
                read(DOCS/"global-100k-0.21a.json")["expanded_sha256"])
    if suite == "frozen":
        old = dict(old["web"], peaks=old["peaks"])
        add("coverage.pinned_sha256", data.get("pinned_sha256"), old["expanded_sha256"])
    if suite != "matched":
        population(report, data, old, refs, n, ram, paired)
        return
    add("coverage.complete", data.get("complete"), True)
    add("coverage.pinned_sha256", data.get("pinned_sha256"), old["pinned_sha256"])
    add("coverage.selected", data.get("selected"), n)
    shards = data.get("shards", [])
    add("coverage.shards", len(shards), len(old["shards"]))
    for i, (shard, before) in enumerate(zip(shards, old["shards"])):
        local = Report()
        local.add("index", shard.get("index"), i)
        population(local, shard, before, refs, 20_000, False, shard)
        report.metrics.update({f"shard{i}.{k}": v for k, v in local.metrics.items()})
    if len(shards) == 5 and all(s.get("complete") for s in shards):
        add("bytes.published_per_page", data.get("published_bytes_per_page"),
            sum(s["sizes"]["current"]["directory_bytes"] for s in shards)/n)
        add("bytes.peak_per_page", data.get("peak_bytes_per_page"), max(s["peak_bytes_per_page"] for s in shards))
        for family in ("audit", "long_phrases"):
            for key in refs["by_identity"][old["shards"][0]["expanded_sha256"]]:
                if key.startswith("words_") != (family == "long_phrases"):
                    continue
                totals = Counter()
                for s in shards:
                    totals.update(s[family][key]["agreement"])
                totals["fraction"] = totals["common_hits"]/totals["baseline_hits"]
                add("coverage.aggregate."+key, data.get("agreement", {}).get(key), dict(totals))


def recovery(report, path, live, refs):
    add = report.add
    if not path.exists():
        add("file",None,True)
        return
    row = read(path)
    add("file",True,True)
    add("complete",row.get("complete"),True)
    for k in ("versions","expanded_sha256","revision","suite","target"):
        add("same_as_live."+k,row.get(k),live.get(k))
    n = live["target"]
    for k in ("first_partial_search_s","first_exact_s","health_s","complete_coverage_s",
              "pending_reader_peak_kib","recovery_reader_peak_kib","reader_peak_kib",
              "download_and_inflate_s","replay_s","replay_peak_kib","driver_peak_kib","source_bytes"):
        add(k,row.get(k),0,">")
    add("startup.partial",row.get("before_replay",{}).get("unverified_pages"),n)
    add("startup.empty",row.get("before_replay",{}).get("documents"),0)
    add("startup.exact",row.get("before_replay",{}).get("exact_phrases"),False)
    add("ready.reader",reader_ok(row.get("restored",{}),n),True)
    downloads = row.get("downloads",[])
    objects = ([a["uncompressed_sha256"] for a in live["objects"] if a.get("indexed")]
               if n==1_000_000 else [live["original_sha256"]])
    add("source_hashes",[d["uncompressed_sha256"] for d in downloads],objects)
    add("source_volume",sum(d["source_bytes"] for d in downloads),row.get("source_bytes"))
    add("steady_growth",all(a["verified"]<=b["verified"] for a,b in zip(downloads,downloads[1:])),True)
    add("verified",downloads[-1]["verified"] if downloads else None,n)
    add("recovery_store",row.get("at_coverage",{}).get("directory_bytes"),
        live["sizes"]["current"]["directory_bytes"],"<=")
    add("peak_storage",row.get("storage_monitor",{}).get("sampled_peak_bytes"),n*1000,"<")
    for group, ref in refs["by_identity"][live["expanded_sha256"]].items():
        result = row.get("audit",{}).get(group) or row.get("long_phrases",{}).get(group,{})
        add("queries."+group,result.get("query_sha256"),ref["query_sha256"])
        add("ranking."+group,result.get("current",{}).get("ordered_sha256"),ref["ordered_sha256"])
        add("coverage."+group,result.get("current",{}).get("partial"),[])
    add("exact",row.get("all_ordered_lists_exact"),True)


def decision(folder):
    reports = {}
    evidence = {}
    version = {}
    refs = read(DOCS/"reference23/probes-0.22a.json")
    for label in FILES:
        path = folder/(label+".json")
        report = reports[path.name] = Report()
        try:
            row = read(path)
            hashes = row.get("versions", {})
            if not isinstance(hashes, dict):
                raise ValueError("invalid versions")
            for key, value in dict(hashes, revision=row.get("revision")).items():
                version.setdefault(key, value)
            evidence[label] = row
            report.add("file", True, True)
        except FileNotFoundError:
            report.add("file", None, True, note="missing")
        except (OSError, ValueError) as error:
            report.add("file", False, True, note=type(error).__name__)
    for label, row in evidence.items():
        report = reports[label+".json"]
        try:
            verify(report, label, row, evidence.get(label.removesuffix("ram"), {}), refs, version)
        except (KeyError, TypeError, IndexError, AttributeError, ValueError, ArithmeticError) as error:
            report.add("structure", False, True, note=f"{type(error).__name__}: {error}")
    for label, parent in (("cold23-frozen","frozen23ram"),("cold23-global-million","million23ram")):
        path = folder / (label+".json")
        report = reports[path.name] = Report()
        try:
            recovery(report,path,evidence.get(parent,{}),refs)
        except (KeyError, TypeError, IndexError, AttributeError, ValueError, ArithmeticError, OSError) as error:
            report.add("structure",False,True,note=f"{type(error).__name__}: {error}")
    results = {name: report.done() for name, report in reports.items()}
    statuses = [s["passed"] for s in results.values()]
    return dict(passed=False if False in statuses else None if None in statuses else True,
                notes=["Only same-host comparisons count toward speed parity. Cross-job timings are diagnostic.",
                       "0.21a lacks long phrase support. Its empty answers are not a speed baseline.",
                       "RAM serving totals include sidecars. Global 0.21a post-check totals exclude them.",
                       "Bytes cover the engine store on disk. Reader memory is reported separately in KiB.",
                       "Rank checks cover the sampled ordered top tens, not general relevance.",
                       "The RAM 100k checkpoint shares a reader with the million-page edit trial."],
                files=results)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input-dir", type=Path, default=DOCS, help="directory with the replay and recovery JSON files")
    parser.add_argument("--strict", action="store_true", help="exit 1 for failed or unknown required checks")
    args = parser.parse_args()
    result = decision(args.input_dir)
    print(json.dumps(result, indent=2, allow_nan=False))
    return int(args.strict and result["passed"] is not True)


if __name__ == "__main__":
    raise SystemExit(main())
