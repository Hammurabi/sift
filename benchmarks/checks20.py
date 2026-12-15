"""Measure against absolute 0.20a targets. No automatic ref updates."""
import json
import sys
from pathlib import Path


def pinned(result):
    checks = result["checks"]
    # Balanced and positional disagree on a phrase. Report both, gate on
    # actual positional order. Preserve the 0.19a checks unmodified above.
    result["legacy_checks"] = dict(checks)
    del checks["phrases_match_prior"]
    checks.update({k: result["diagnostics"][k] for k in
                   ("terms_match_positional", "phrases_match_positional")})
    web = result["web"]
    checks["published_at_most_650"] = all(
        item["directory_bytes"] <= 650 * item["rows"] for item in
        (web["sizes"]["current"], web["sizes_after_search"]["current"],
         web["updates"]["current"]["after_edit"], web["updates"]["current"]["after_removal"],
         web["swap"]["settled"]))
    checks["peak_at_most_850"] = all(item["bytes"] <= 850 * item["pages"]
                                     for item in result["peaks"]["stages"].values())
    checks["dynamic_budget"] = web["budget"]["dynamic"] is True
    targets = {"queries_per_second": 25000, "p50_us": 30, "p95_us": 80,
               "p99_us": 150, "peak_rss_kib": 150 * 1024, "ingest_peak_rss_kib": 100 * 1024,
               "initial_publish_s": 15, "edit_publish_s": .008}
    result["targets"] = targets
    for name, goal in targets.items():
        value = result["comparison"][name]["current"]
        checks[name] = value >= goal if name == "queries_per_second" else value <= goal
    result["pinned_passed"] = all(checks.values())
    result["merge_eligible"] = False  # Independent results are mandatory.


def combine(frozen, independent):
    checks = dict(frozen["checks"])
    checks["independent_complete"] = independent.get("complete") is True
    checks["independent_count"] = independent.get("documents") == independent.get("selected") == 100_000
    checks["same_binaries"] = all(frozen["versions"][k] == independent.get("versions", {}).get(k)
                                   for k in ("full", "current"))
    checks["same_revision"] = bool(frozen["revision"]) and frozen["revision"] == independent.get("revision")
    checks["independent_passed"] = independent.get("merge_eligible") is True
    checks.update({"unseen_" + k: v for k, v in independent.get("checks", {}).items()})
    return dict(revision=frozen["revision"], checks=checks,
                merge_eligible=all(v is True for v in checks.values()))


if __name__ == "__main__":
    original, unseen, output = map(Path, sys.argv[1:])
    report = combine(json.loads(original.read_text()), json.loads(unseen.read_text()))
    output.write_text(json.dumps(report, indent=2, allow_nan=False) + "\n")
    print(report)
    if not report["merge_eligible"]:
        sys.exit("Release targets missed. Keep this commit off main.")
