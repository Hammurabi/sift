"""Recompute the SIFT 0.21a decision using only versioned aggregate evidence.

Run from any directory with python3 -I benchmarks/verify21.py
Pass --enforce to exit unsuccessfully when a release target is missed.
Missing or inconsistent evidence always fails verification.
"""
import argparse
import json
from pathlib import Path
import sys
from statistics import median
sys.path.insert(0, str(Path(__file__).resolve().parent))
from evaluate19 import comparison, PREVIOUS, EXPANDED
from verify_snapshot import DOCS, PROBES, require, verify, verify_aggregates

TARGET = {"queries_per_second": 30_000, "p50_us": 25, "p95_us": 70, "p99_us": 150,
          "peak_rss_kib": 100 * 1024, "ingest_peak_rss_kib": 100 * 1024,
          "initial_publish_s": 12, "edit_publish_s": .005}
FROZEN = dict(ordinary=(106, 1045), strict=(106, 967), terms=(32, 224), phrases=(16, 28))


def read(name, version="0.21a"):
    return json.loads((DOCS / f"{name}-{version}.json").read_text(encoding="utf-8"))


def check_timing(frozen):
    w = frozen["web"]
    require(frozen["baseline_revision"] == PREVIOUS and w["expanded_sha256"] == EXPANDED,
            "wrong benchmark sources")
    ext = w["tests"]["extended"]
    for engine in ("prior", "current"):
        rounds = ext["rounds"][engine]
        require(len(rounds) == 4 and all(s["iterations"] == 1060 for s in rounds),
                "incomplete frozen timing")
        require(ext["medians"][engine] == {field: median(row[field] for row in rounds)
                                            for field in rounds[0]}, "median drift")
    require(comparison(w) == frozen["comparison"], "runtime summary drift")


def global_checks(run, n, frozen):
    require(run["target"] == run["verified"] == run["ingested"] == n and run["complete"] is True,
            "incomplete global run")
    require(run["revision"] == frozen["revision"] and run["prior_excluded"] == 120_955 and
            run["baseline_revision"] == frozen["baseline_revision"] and
            run["versions"] == {k: frozen["versions"][k] for k in ("current", "full")},
            "different global provenance")
    indexed = [s for s in run["objects"] if s.get("indexed")]
    require(len(indexed)*20_000 == n and run["batch_pages"] == 20_000 and
            len({s["object"] for s in indexed}) == len(indexed) and
            indexed[-1]["expanded_sha256"] == run["expanded_sha256"], "global selection drift")
    for i, batch in enumerate(indexed, 1):
        m = batch["current"]
        require(batch["selected"] == m["indexed"] == batch["full"]["indexed"] == 20_000
                and batch["indexed"] == i*20_000 and m["publications"] > 0
                and batch["peak_bytes"] == max(m["writer_peak_bytes"], m["directory_bytes"],
                                              batch["monitor"]["sampled_peak_bytes"]), "global batch drift")
    size = run["sizes"]["current"]
    update = run["updates"]
    require(size["loopback_http"]["requests"] == 128 and update["continuity"] > 0
            and update["compacted_buckets"] > 0, "missing global queries or live edits")
    pub = size["directory_bytes"]/n
    initial = max(s["peak_bytes"] for s in indexed)/n
    peak = max(pub, initial, update["peak_bytes"]/(n-1))
    require(pub == run["published_bytes_per_page"] and initial == run["bootstrap_peak_bytes_per_page"]
            and update["peak_bytes"] >= update["observed"]["sampled_peak_bytes"]
            and update["peak_bytes_per_page"] == update["peak_bytes"]/(n-1)
            and peak == run["peak_bytes_per_page"], "global storage drift")
    # Also charge the high point of each window to the population at
    # completion of that window. Later pages cannot subsidize early peaks.
    window = max(s["peak_bytes"]/s["indexed"] for s in indexed)
    window_pub = max(s["current"]["directory_bytes"]/s["indexed"] for s in indexed)
    checks = {"published_at_most_650": pub <= 650, "peak_at_most_750": peak <= 750,
              "each_window_at_most_650": window_pub <= 650, "each_window_peak_at_most_750": window <= 750,
              "below_1000": max(peak,window) < 1000}
    for mode, count in PROBES.items():
        a = run["audit"][mode]
        r = a["agreement"]
        same = a["current"]["ordered_sha256"] == a["full"]["ordered_sha256"]
        require(a["current"]["atlas_queries"] == r["queries"] == count and
                0 <= r["identical_lists"] <= count and same == (r["identical_lists"] == count)
                and 0 <= r["common_hits"] <= min(r["baseline_hits"], r["hits"])
                and r["fraction"] == r["common_hits"]/r["baseline_hits"], "global ranking drift")
        checks[mode + "_matches_full"] = same
    return checks


def durability(frozen, old, fault, volume, wal, compat, budget):
    binary = frozen["versions"]["current"]
    require(all(record["binary_sha256"] == binary for record in (fault, volume, wal, budget))
            and budget["revision"] == frozen["revision"]
            and compat["versions"] == [old["versions"]["current"], binary], "test binary drift")
    require(fault["extra_cycles"] == sum(fault["faults"].values()) >= 10000
            and min(fault["faults"].values()) > 0 and len(fault["faults"]) >= 9
            and "retire-kill" in fault["injected"]
            and all(fault[k] is True for k in ("budget_rejection", "volume_identity",
                      "corrupt_fallback_refused", "reserve_released"))
            and all(fault["restart_searches"][k] >= 12 for k in ("wal", "inodes", "blocks")),
            "insufficient failure trials")
    require(volume["rotations"] >= 3 and volume["workspace_bytes"] == 65536
            and all(volume[k] is True for k in ("reader_admission", "collector_kill", "withdrawal_masked")),
            "volume or isolation check failed")
    require(wal["pause_after_unlock_s"] >= 0 and wal["wal_after_import"] > wal["wal_pause_bytes"] > wal["wal_after_checkpoint"]
            and wal["paused_searches"] >= 24 and wal["integrity"] == "ok" and
            len(set(wal["generations"])) == 3 == len(wal["generations"])
            and wal["generations"] == sorted(wal["generations"]), "WAL recovery incomplete")
    require(budget["configured"]//2 < budget["active"] <= budget["published"] and
            max(budget[k] for k in ("published", "bootstrap_peak", "edit_peak", "swap_peak", "settled"))
            <= budget["configured"], "workspace admission failed")
    for state in ("original", "after_removals"):
        require(compat[state]["queries"] == 480 and not compat[state]["changed"],
                "legacy reader changed responses")


def decision():
    pinned, unseen, old, baseline = read("snapshot"), read("unseen"), read("snapshot", "0.20a"), read("unseen", "0.20a")
    verify(pinned, unseen, read("snapshot-soak"), read("replay-gates"))
    verify_aggregates(baseline)
    check_timing(pinned)
    check_timing(old)
    durability(pinned, old, read("faults"), read("volume"), read("wal"), read("reader-compat"), read("elastic"))
    allocation = read("allocation")
    require(allocation["binary_sha256"] == pinned["versions"]["current"]
            and all(allocation[k] is True for k in ("reserve_restart", "workspace_restart",
                    "append_restart", "replay_once"))
            and allocation["old_identity"] != allocation["final_identity"],
            "interrupted allocation test failed")
    w = pinned["web"]
    require(w["expanded_sha256"] == old["web"]["expanded_sha256"]
            and pinned["versions"]["full"] == old["versions"]["full"] and
            unseen["versions"]["full"] == baseline["versions"]["full"], "different positional control")
    checks = dict(pinned["checks"])
    del checks["peak_at_most_850"]
    checks["peak_at_most_750"] = all(q["bytes"] <= 750*q["pages"] for q in pinned["peaks"]["stages"].values())
    for name, limit in TARGET.items():
        actual = pinned["comparison"][name]["current"]
        checks[name] = actual >= limit if name == "queries_per_second" else actual <= limit
        prior = old["comparison"][name]["current"]
        checks["vs_020a_" + name] = actual >= prior if name == "queries_per_second" else actual <= prior
    for mode, (n, hits) in FROZEN.items():
        a, b = w["audit"][mode], old["web"]["audit"][mode]
        r = a["full_vs_current"]
        require(a["query_sha256"] == b["query_sha256"]
                and a["engines"]["full"]["ordered_sha256"] == b["engines"]["full"]["ordered_sha256"]
                and r["queries"] == n and r["baseline_hits"] == hits, "different frozen probes or control")
        checks[mode + "_exact"] = r["identical_lists"] == n and r["common_hits"] == r["hits"] == hits
    same = 0
    for new, prior in zip(unseen["shards"], baseline["shards"], strict=True):
        require(new["expanded_sha256"] == prior["expanded_sha256"]
                and new["source_wet_bytes"] == prior["source_wet_bytes"], "different independent inputs")
        for group, a in new["audit"].items():
            b = prior["audit"][group]
            require(a["query_sha256"] == b["query_sha256"]
                    and a["full"]["ordered_sha256"] == b["full"]["ordered_sha256"],
                    "different holdout probes or reference")
            same += a["current"]["ordered_sha256"] == b["current"]["ordered_sha256"]
    checks.update({"unseen_" + k: v for k,v in unseen["checks"].items() if k != "peak_at_most_850"})
    checks["unseen_peak_at_most_750"] = unseen["max_peak_bytes_per_page"] <= 750
    small, large = read("global-100k"), read("global-million")
    for run,n in ((small,100_000), (large,1_000_000)):
        checks.update({f"global_{n}_{k}": v for k,v in global_checks(run,n,pinned).items()})
    require(small["objects"] == large["objects"][:len(small["objects"])]
            and small["manifest_sha256"] == large["manifest_sha256"], "global prefix changed")
    return dict(revision=pinned["revision"], binary_sha256=pinned["versions"]["current"],
                independent_groups_unchanged_vs_020a=same, targets=TARGET, checks=checks,
                merge_eligible=all(v is True for v in checks.values()))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--enforce", action="store_true")
    cli.add_argument("--write", action="store_true", help="rebuild the derived decision after validation")
    args = cli.parse_args()
    result = decision()
    if args.write:
        (DOCS / "gates-0.21a.json").write_text(json.dumps(result, indent=2, allow_nan=False)+"\n", encoding="utf-8")
    require(result == read("gates"), "0.21a decision drift")
    print("Measurements consistent. Merge eligible =", result["merge_eligible"])
    print("Missed", ", ".join(k for k, v in result["checks"].items() if not v))
    if args.enforce and not result["merge_eligible"]:
        sys.exit(1)
