"""Recompute the release summary from published SIFT 0.20a observations.

python3 -I benchmarks/verify_snapshot.py
Exits normally when the stored results are consistent, even on a missed target.
Use checks20.py to enforce the release targets.
"""
import json
from pathlib import Path
import sys
sys.path.insert(0, str(Path(__file__).resolve().parent))
from checks20 import combine, pinned as check_targets
from peaks19 import audit_peaks

DOCS = Path(__file__).resolve().parents[1] / "docs"
PROBES = {"ordinary": 64, "strict": 64, "terms": 32, "phrases": 16}


def require(condition, label):
    if not condition:
        raise ValueError(label)


def verify(pinned, unseen, soak, gates):
    w = pinned["web"]
    require(w["documents"] == 20955 and w["expanded_sha256"] == unseen["pinned_sha256"],
            "frozen corpus changed")
    require(pinned["revision"] == unseen["revision"] == soak["revision"] == gates["revision"],
            "release revisions differ")
    require(pinned["versions"]["current"] == unseen["versions"]["current"] == soak["binary_sha256"],
            "candidate mismatch")
    require(pinned["versions"]["full"] == unseen["versions"]["full"], "control mismatch")
    require(audit_peaks(w) == pinned["peaks"], "peak report drift")
    directory = w["sizes"]["current"]
    require(directory["rows"] == w["documents"]
            and directory["directory_bytes_per_page"] == directory["directory_bytes"]/w["documents"]
            and directory["directory_bytes"] == directory["snapshot_bytes"]
            + sum(directory["sqlite_files"].values()) + directory["other_bytes"], "frozen directory drift")
    require(w["swap"]["before_ordered_sha256"] == w["swap"]["after_ordered_sha256"],
            "swap changed rankings")
    for group in ("ordinary", "strict", "terms", "phrases"):
        record = w["audit"][group]
        same = record["engines"]["current"]["ordered_sha256"] == record["engines"]["full"]["ordered_sha256"]
        result = record["full_vs_current"]
        require(same == (result["identical_lists"] == result["queries"]), "hash and rank counts disagree")
    require(soak["rounds"] == len(soak["publications"]) == 120 and soak["fallback"] == 0
            and soak["start_docs"] == soak["reopened"]["documents"], "incomplete update soak")
    folds = unseen["shards"]
    require(unseen["complete"] and len(folds) == 5 and len({f["expanded_sha256"] for f in folds}) == 5,
            "incomplete independent collections")
    require(sum(o.get("selected", 0) for o in unseen["objects"]) == unseen["documents"]
            == unseen["selected"] == sum(f["documents"] for f in folds) == 100_000, "holdout count")
    for row in folds:
        require(row["documents"] == 20_000 and row["sizes"]["current"]["rows"] == row["documents"],
                "incomplete store")
        require(row["peak_bytes_per_page"] == max(
            *row["bytes_per_page"].values(), *(q["bytes_per_page"] for q in row["peaks"]["stages"].values())),
            "incomplete peak accounting")
        for group, audit in row["audit"].items():
            require(audit["current"]["atlas_queries"] == audit["agreement"]["queries"], "fallback")
            require(row["checks"][group + "_matches_full"] ==
                    (audit["full"]["ordered_sha256"] == audit["current"]["ordered_sha256"]),
                    "holdout agreement drift")
    verify_aggregates(unseen)
    checked = dict(pinned, checks=dict(pinned["legacy_checks"]))
    check_targets(checked)
    require(checked["checks"] == pinned["checks"] and checked["targets"] == pinned["targets"]
            and checked["pinned_passed"] == pinned["pinned_passed"], "frozen target drift")
    require(gates == combine(pinned, unseen), "combined report drift")
    return gates["merge_eligible"]


def verify_aggregates(unseen):
    folds = unseen["shards"]
    require(len(folds) == 5 and unseen["documents"] == 100_000, "incomplete sample")
    require(set(unseen["agreement"]) == set(PROBES), "missing query group")
    for f in folds:
        require(f["documents"] == 20_000 and set(f["audit"]) == set(PROBES), "incomplete collection")
        for mode, n in PROBES.items():
            a = f["audit"][mode]["agreement"]
            require(a["queries"] == n and 0 <= a["identical_lists"] <= n
                    and 0 <= a["common_hits"] <= min(a["hits"], a["baseline_hits"])
                    and f["checks"][mode + "_matches_full"] == (a["identical_lists"] == n),
                    "probe count or agreement drift")
        states = f["bytes_per_page"]
        require(states["initial"] == f["sizes"]["current"]["directory_bytes"]/f["documents"]
                and f["checks"]["total_at_most_650"] == (max(states.values()) <= 650)
                and f["checks"]["peak_at_most_850"] == (f["peak_bytes_per_page"] <= 850)
                and f["checks"]["below_1000"] == (f["peak_bytes_per_page"] < 1000),
                "independent storage drift")
    for group, report in unseen["agreement"].items():
        for key in ("queries", "common_hits", "baseline_hits", "hits", "identical_lists",
                    "nonempty_reference_lists", "identical_nonempty_lists", "queries_with_hits"):
            require(report[key] == sum(f["audit"][group]["agreement"][key] for f in folds),
                    "holdout aggregate drift")
        require(report["fraction"] == report["common_hits"] / report["baseline_hits"], "overlap fraction")
    require(unseen["initial_bytes_per_page"] ==
            sum(f["sizes"]["current"]["directory_bytes"] for f in folds)/100_000, "directory accounting")
    require(unseen["max_peak_bytes_per_page"] == max(f["peak_bytes_per_page"] for f in folds), "largest peak")
    require(unseen["checks"] == {k: all(f["checks"][k] for f in folds) for k in folds[0]["checks"]},
            "aggregate check drift")
    require(unseen["merge_eligible"] == all(all(f["checks"].values()) for f in folds),
            "holdout gate disagreement")


def compare_control(current, control):
    verify_aggregates(control)
    require(control["engine_revision"] == "e6328e6b86932cdc00df3298e7eb231e0d15ab9c",
            "different 0.19a control")
    require(current["versions"]["full"] == control["versions"]["full"]
            and current["versions"]["current"] != control["versions"]["current"], "control binaries")
    require(control["complete"] is True and control["documents"] == current["documents"] == 100_000,
            "incomplete control")
    identical = 0
    for new, old in zip(current["shards"], control["shards"], strict=True):
        require(new["expanded_sha256"] == old["expanded_sha256"] and new["source_wet_bytes"] == old["source_wet_bytes"],
                "different independent inputs")
        for group, audit in new["audit"].items():
            reference = old["audit"][group]
            require(audit["query_sha256"] == reference["query_sha256"], "control probes differ")
            require(audit["full"]["ordered_sha256"] == reference["full"]["ordered_sha256"],
                    "positional reference drift")
            identical += audit["current"]["ordered_sha256"] == reference["current"]["ordered_sha256"]
    return identical


if __name__ == "__main__":
    def read(name):
        return json.loads((DOCS / f"{name}.json").read_text(encoding="utf-8"))

    frozen, independent = read("snapshot-0.20a"), read("unseen-0.20a")
    approved = verify(frozen, independent, read("snapshot-soak-0.20a"), read("gates-0.20a"))
    old, control = read("snapshot-0.19a"), read("unseen-control-0.19a")
    same = compare_control(independent, control)
    require(old["versions"]["current"] == control["versions"]["current"], "different 0.19a readers")
    require(old["web"]["expanded_sha256"] == frozen["web"]["expanded_sha256"], "different original crawl")
    for group, new in frozen["web"]["audit"].items():
        previous = old["web"]["audit"][group]
        require(previous["query_sha256"] == new["query_sha256"] and
                previous["engines"]["current"]["ordered_sha256"] == new["engines"]["current"]["ordered_sha256"],
                "0.19a original rankings differ")
    compat = read("reader-compat-0.20a")
    require(compat["versions"] == [old["versions"]["current"], frozen["versions"]["current"]],
            "compatibility binaries differ")
    for key in ("original", "after_removals"):
        require(compat[key]["queries"] == 480 and compat[key]["changed"] == [], "reader differed")
    budget = read("elastic-0.20a")
    require(budget["revision"] == frozen["revision"] and budget["binary_sha256"] == frozen["versions"]["current"],
            "budget fixture binary differs")
    require(budget["configured"] // 2 < budget["active"] <= budget["published"]
            and max(budget[k] for k in ("published", "bootstrap_peak", "edit_peak", "swap_peak", "settled"))
            <= budget["configured"], "budget test failed")
    print("Independent ranking groups matching 0.19a", same, "of 20")
    print("Measurements consistent. Merge eligible =", approved)
