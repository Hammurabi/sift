"""Recompute the release summary from published SIFT 0.20a observations.

python3 -I benchmarks/verify_snapshot.py
Exits normally when the stored results are consistent, even on a missed target.
Use checks20.py to enforce the release targets.
"""
import json
from pathlib import Path
import sys
sys.path.insert(0, str(Path(__file__).resolve().parent))
from checks20 import combine
from peaks19 import audit_peaks

DOCS = Path(__file__).resolve().parents[1] / "docs"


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
    for group, report in unseen["agreement"].items():
        for key in ("queries", "common_hits", "baseline_hits", "hits", "identical_lists"):
            require(report[key] == sum(f["audit"][group]["agreement"][key] for f in folds),
                    "holdout aggregate drift")
    require(unseen["initial_bytes_per_page"] ==
            sum(f["sizes"]["current"]["directory_bytes"] for f in folds)/100_000, "directory accounting")
    require(unseen["max_peak_bytes_per_page"] == max(f["peak_bytes_per_page"] for f in folds), "largest peak")
    require(unseen["merge_eligible"] == all(all(f["checks"].values()) for f in folds),
            "holdout gate disagreement")
    require(gates == combine(pinned, unseen), "combined report drift")
    return gates["merge_eligible"]


if __name__ == "__main__":
    approved = verify(*(json.loads((DOCS / f"{stem}-0.20a.json").read_text(encoding="utf-8"))
                        for stem in ("snapshot", "unseen", "snapshot-soak", "gates")))
    print("Measurements consistent. Merge eligible =", approved)
