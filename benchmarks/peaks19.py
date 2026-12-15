"""Audit total storage in an evaluate19.py replay.

Run with: python3 -I benchmarks/peaks19.py evaluate19.json
A 5 ms sample can miss a short-lived file. Always account for the immutable
generations known to coexist during a single transactional swap. Measured
peaks and overlap bounds do not certify an upper bound on storage.
"""
import argparse
import json
from pathlib import Path


def audit_peaks(web):
    """Return JSON-friendly observations and independent release checks.

    Use the post-import unique count for the one-time load, the smaller
    live count for the window spanning removal, and the actual live count
    for the swap. Avoid rounding before checking the strict 1000 B/page cap.
    """
    n = web["documents"]
    swap = web["swap"]
    m = swap["settled"]["rows"]
    if m != n - 1 or m <= 0 or swap["before"]["rows"] != m:
        raise ValueError("unexpected document counts in swap")
    stages = {}

    def record(name, sample, pages, floor=0, publication=None):
        if sample["samples"] < 2 or sample["sampled_peak_bytes"] <= 0:
            raise ValueError(f"{name} lacks storage samples")
        writer = (publication or {}).get("publication_peak_bytes", 0)
        observed = max(sample["sampled_peak_bytes"], floor, writer)
        stages[name] = dict(pages=pages, sampled_bytes=sample["sampled_peak_bytes"],
                            overlap_floor_bytes=floor, writer_bytes=writer,
                            bytes=observed, bytes_per_page=observed / pages,
                            below_1000=observed < 1000 * pages)

    workspace = web["workspace"]
    for phase in ("initial_import", "packing", "first_publication"):
        publication = web["builds"]["current"]["report"] if phase == "first_publication" else None
        record(phase, workspace[phase], n, publication=publication)
    changes = web["updates"]["current"]
    writer_peak = max(changes[k]["report"].get("publication_peak_bytes", 0)
                      for k in ("idle", "edit", "remove"))
    record("recrawl_and_removal", workspace["recrawl_and_removal"], m,
           publication={"publication_peak_bytes": writer_peak})

    # All old files survive until the single new file is durable. Summing
    # every old and new file would be wrong for rolling or shared snapshots.
    if swap["report"]["compacted_buckets"] != 1:
        raise ValueError("overlap calculation requires a single replacement")
    floor = swap["before"]["snapshot_bytes"] + swap["settled"]["snapshot_bytes"]
    if swap["report"].get("rolling"):
        shared = swap["shared_bytes"]
        if not (0 < shared < min(swap[k]["snapshot_bytes"] for k in ("before", "settled"))
                and swap["shared_files"] + 1 == swap["settled"]["files"]
                and floor - shared == swap["report"]["max_snapshot_overlap_bytes"]):
            raise ValueError("invalid rolling generation overlap")
        floor -= shared
    elif swap["settled"]["files"] != 1:
        raise ValueError("incomplete full replacement")
    if swap["snapshot_overlap_lower_bound"] != floor:
        raise ValueError("inconsistent overlap floor")
    record("swap", swap["monitor"], m, floor, swap["report"])
    checks = {
        "sampled_bootstrap_below_1000": all(stages[k]["below_1000"] for k in
            ("initial_import", "packing", "first_publication")),
        "sampled_updates_below_1000": stages["recrawl_and_removal"]["below_1000"],
        "swap_below_1000_including_overlap": stages["swap"]["below_1000"],
    }
    return dict(stages=stages, checks=checks)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("--require-all", action="store_true", help="exit 1 for any failed check")
    args = parser.parse_args()
    audit = audit_peaks(json.loads(args.report.read_text())["web"])
    print(json.dumps(audit, indent=2, allow_nan=False))
    if args.require_all and not all(audit["checks"].values()):
        raise SystemExit(1)
