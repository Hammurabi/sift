"""Recompute the 0.22a release decision from the archived replay and fault results.

Run with python3 -I benchmarks/verify22.py [--enforce]. Always reject missing,
mixed, or inconsistent evidence. With --enforce also fail missed release targets.
"""
import argparse
from collections import Counter
import json
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from evaluate19 import EXPANDED, PREVIOUS, require

DOCS = Path(__file__).resolve().parents[1] / "docs"
GROUPS = ("ordinary", "strict", "terms", "phrases")
LONG = ("words_4", "words_8", "words_12")
SUITES = dict(snapshot="frozen", unseen="matched", **{"global-100k": "global-100k",
                                                     "global-million": "global-million"})


def read(name, version="0.22a"):
    return json.loads((DOCS / f"{name}-{version}.json").read_text(encoding="utf-8"))


def audit(row, base, n):
    require(row["complete"] and row["verified"] == row["target"] == n
            and row["expanded_sha256"] == base["expanded_sha256"], "changed corpus")
    current = row["sizes"]["current"]
    reader = current["reader"]
    require(reader["exact_phrases"] and reader["disk"] and 0 <= reader["grammar_segments"]
            <= reader["segments"] and reader["resident_bytes_estimate"] > 0, "missing disk reader")
    require(current["peak_with_long_kib"] >= current["reader_peak_kib"] > 0, "reader high water")
    report = row["updates"]
    require(report["continuity"] >= 3 and report["compacted_buckets"] > 0
            and report["peak_bytes"] >= report["observed"]["sampled_peak_bytes"]
            and report["peak_bytes"]/(n-1) == report["peak_bytes_per_page"], "update monitoring")
    batches = ([s for s in row["objects"] if s.get("indexed")] if n >= 100_000 else [row["ingest"]])
    for step in batches:
        now = step["current"]
        require(now["indexed"] == step["full"]["indexed"] and now["publications"] > 0 and
                step["peak_bytes"] == max(now["directory_bytes"], now["writer_peak_bytes"],
                                          step["monitor"]["sampled_peak_bytes"]), "invalid batch")
    peak = max(s["peak_bytes"] for s in batches)/n
    worst = max(s["peak_bytes"]/s["indexed"] for s in batches)
    published = current["directory_bytes"]/n
    require(published == row["published_bytes_per_page"] and peak == row["bootstrap_peak_bytes_per_page"]
            and worst == row["max_batch_peak_bytes_per_page"]
            and max(published, peak, report["peak_bytes_per_page"]) == row["peak_bytes_per_page"],
            "storage summary drift")
    checks = dict(published_at_most_850=published <= 850, below_1000=max(row["peak_bytes_per_page"], worst) < 1000,
                  reader_at_most_512_mib=current["peak_with_long_kib"] <= 512*1024,
                  ordinary_overlap_at_least_99=row["audit"]["ordinary"]["agreement"]["fraction"] >= .99)
    out = {}
    for family, keys in (("audit", GROUPS), ("long_phrases", LONG)):
        require(set(row[family]) == set(keys), "incomplete audit")
        for group, result in row[family].items():
            ref, run, agree = result["full"], result["current"], result["agreement"]
            if family == "audit":
                old = base["audit"][group]
                require(old["query_sha256"] == result["query_sha256"] and
                        old.get("engines", old)["full"]["ordered_sha256"] == ref["ordered_sha256"],
                        f"changed probes or reference rankings in {group}")
            size = (106 if n == 20955 else 64) if group in GROUPS[:2] else (32 if group == "terms" else 16)
            identical = agree["identical_lists"] == size
            require(agree["queries"] == size == run["atlas_queries"] and
                    (ref["ordered_sha256"] == run["ordered_sha256"]) == identical and
                    agree["baseline_hits"] > 0 and agree["common_hits"] <= min(agree["hits"], agree["baseline_hits"])
                    and agree["common_hits"]/agree["baseline_hits"] == agree["fraction"]
                    and 0 <= agree["identical_nonempty_lists"] <= agree["nonempty_reference_lists"] <= size
                    and (not identical or agree["common_hits"] == agree["baseline_hits"] == agree["hits"]),
                    f"invalid overlap in {group}")
            checks[group+"_exact"] = identical and not run["partial"]
            out[group] = agree
    require(row["checks"] == checks, "reported checks disagree")
    return out


def verify():
    results = {k: read(k) for k in SUITES}
    pinned = results["snapshot"]
    binary = pinned["versions"]["current"]
    require(re.fullmatch("[a-f0-9]{64}", binary) and re.fullmatch("[a-f0-9]{40}", pinned["revision"]),
            "invalid build identity")
    pilot = read("pilot")
    require(pilot["versions"]["full"] == pinned["versions"]["full"] and
            pilot["versions"]["current"] != binary, "incorrect pilot identity")
    summary = {}
    for name, run in results.items():
        old = read(name, "0.21a")
        require(run["suite"] == SUITES[name] and run["complete"] and
                run["revision"] == pinned["revision"] and run["versions"] == pinned["versions"]
                and run["baseline_revision"] == old["baseline_revision"] == PREVIOUS and
                run["versions"]["full"] == old["versions"]["full"] != binary
                and run["compared_with"] == old["revision"] and "--exact-phrases" in run["flags"],
                "inconsistent binaries or inputs")
        if name != "snapshot":
            require(run["manifest_sha256"] == old["manifest_sha256"], "archive manifest drift")
            for r, p in zip(run["objects"], old["objects"], strict=True):
                for key in ("object", "uncompressed_sha256", "selected", "selection_sha256",
                            "source_bytes", "pool_sha256", "expanded_sha256", "indexed"):
                    require(r.get(key) == p.get(key), f"input drift {name} {key}")
        if name == "unseen":
            rows = run["shards"]
            require(len(rows) == 5 and run["selected"] == 100_000, "incomplete five-way replay")
            sums = {k: Counter() for k in GROUPS + LONG}
            for r, p in zip(rows, old["shards"], strict=True):
                for key, counts in audit(r, p, 20_000).items():
                    sums[key].update({k: v for k,v in counts.items() if k != "fraction"})
            for counts in sums.values():
                counts["fraction"] = counts["common_hits"]/counts["baseline_hits"]
            require(sums == run["agreement"] and run["checks"] == {
                    k: all(r["checks"][k] for r in rows) for k in rows[0]["checks"]}, "pooled agreement drift")
            require(run["published_bytes_per_page"] == sum(r["sizes"]["current"]["directory_bytes"]
                    for r in rows)/100000 and run["peak_bytes_per_page"] == max(r["peak_bytes_per_page"]
                    for r in rows), "pooled storage drift")
        elif name == "snapshot":
            require(run["expanded_sha256"] == EXPANDED and run["warm"]["iterations"] == 106, "frozen workload")
            q = audit(run, old["web"], 20955)
            require([q[k]["baseline_hits"] for k in GROUPS] == [1045, 967, 224, 28], "changed hit totals")
        else:
            n = 100_000 if name == "global-100k" else 1_000_000
            require(run["ingested"] == n and run["prior_excluded"] == 120_955 and
                    [s["indexed"] for s in run["objects"] if s.get("indexed")] ==
                    list(range(20_000,n+1,20_000)), "global prefix drift")
            audit(run, old, n)
        earlier = pilot["suites"][run["suite"]]
        require(earlier["expanded_sha256"] == [r["expanded_sha256"] for r in run.get("shards", [run])],
                "earlier comparison uses different records")
        summary[name] = run["checks"]
    prefix = results["global-100k"]["objects"]
    require(results["global-million"]["objects"][:len(prefix)] == prefix, "inconsistent global continuation")
    exact, faults, recovery, soak, compat = map(read, ("exact", "faults", "recovery", "snapshot-soak", "reader-compat"))
    require(all(x["binary_sha256"] == binary for x in (exact, faults, recovery, soak))
            and compat["versions"][1] == binary, "incorrect local binary")
    require(exact["false_candidates"] > 4096 and exact["corruption_refused"] and exact["recrawl"]
            and exact["withdrawal"] and exact["compaction"] and len(exact["injected"]) == 5
            and exact["evidence_endpoints"] == 3 and exact["strict_tail_refused"], "phrase regression")
    require(faults["extra_cycles"] == sum(faults["faults"].values()) == 10_000 and
            faults["restart_searches"] == dict(wal=12, blocks=12, inodes=12)
            and all(faults[k] for k in ("budget_rejection","volume_identity","corrupt_fallback_refused",
                                       "reserve_released")), "incomplete fault suite")
    require(recovery["allocation"]["replay_once"] and recovery["volume"]["collector_kill"] and
            recovery["wal"]["integrity"] == "ok" and recovery["wal"]["wal_after_checkpoint"] == 0
            and recovery["windows"]["verified"] == 33001, "missing recovery checks")
    for trial in (soak, read("snapshot-soak-load")):
        require(trial["binary_sha256"] == binary and trial["rounds"] == len(trial["publications"]) == 120
                and not trial["fallback"] and trial["reopened"]["exact_phrases"]
                and trial["reopened"]["documents"] == 16384, "incomplete soak")
    large = read("repeated")
    require(large["binary_sha256"] == binary and large["occurrences"] > 1<<24 and
            large["input_windows"] == 1 and min(large["ranges_before"], large["ranges_after"]) > 1
            and large["verified_tails"] == 2, "large posting split")
    scans = read("scan")
    require(scans["direct"]["grammar_ranges"] == 0 < scans["shared"]["grammar_ranges"] and
            all(r["verified"] == 5000 and not r["mismatches"] and r["binary_sha256"] == binary and
                0 < r["nonempty"] < r["verified"] and r["max_words"] == 1023 for r in scans.values()),
            "incomplete direct scan")
    require(all(compat[k]["queries"] == 480 and not compat[k]["changed"] for k in
                ("original", "after_removals")), "legacy reader changed")
    return dict(revision=pinned["revision"], binary=binary, checks=summary, recovery=True,
                compatibility=True, merge_eligible=all(all(v.values()) for v in summary.values()))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--enforce", action="store_true")
    args = parser.parse_args()
    result = verify()
    print(json.dumps(result, indent=2))
    if args.enforce and not result["merge_eligible"]:
        raise SystemExit(1)
