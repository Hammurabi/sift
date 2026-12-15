"""0.11 vs 0.12 whole pages. Share a single WET stream, verify every store."""
import argparse
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parent))
from validation11 import trial, BALANCED, DISCOVERY


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--old", type=Path, required=True)
    p.add_argument("--new", type=Path, required=True)
    p.add_argument("--full-object", action="store_true")
    p.add_argument("--output", type=Path)
    p.add_argument("--sweep", action="store_true", help="vary whole-page posting budgets and minimum targets")
    args = p.parse_args()
    a, b = (path.resolve(strict=True) for path in (args.old, args.new))
    if a.samefile(b):
        p.error("expected two builds")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    plans = {
        "0.11-full": (a, (), False),
        "0.12-full": (b, (), False),
        "0.12-direct": (b, (), True),
        "0.12-tokens": (b, ("--token-compression",), False),
        "0.11-balanced": (a, BALANCED, False),
        "0.12-balanced": (b, BALANCED, False),
        "0.11-discovery": (a, DISCOVERY, False),
        "0.12-discovery": (b, DISCOVERY, False),
        "0.12-exact": (b, ("--impact",), False),
        "0.12-impact": (b, ("--impact",), False),
        "0.12-impact512": (b, ("--impact", "--target-page-bytes", "512"), False),
    }
    if args.sweep:
        plans = {k:plans[k] for k in ("0.11-full", "0.12-full")}
        for amount in (0, 384, 512, 768, 1024):
            flags = ("--impact", "--target-page-bytes", "800", "--premium-percent", "3",
                     "--display-budget-bytes", "64")
            plans[f"0.12-postings-{amount}"] = (b, flags, False)
        for mode in ("discovery","impact","balanced"):
            flags = ("--"+mode, "--target-page-bytes", "256", "--premium-percent", "0")
            plans[f"0.12-{mode}256"] = (b, flags, False)
    with TemporaryDirectory() as tmp:
        result = trial(Path(tmp), a, b, args.full_object, custom=plans, versions=("0.11","0.12"))
    result["cpu"] = cpu
    if args.output:
        args.output.write_text(json.dumps(result, indent=2, allow_nan=False)+"\n", encoding="utf8")
    rows = result.pop("runs")
    print("WETMETA", json.dumps(result, allow_nan=False))
    for key, row in rows.items():
        print("WETROW", json.dumps([key,row], separators=(",",":"), allow_nan=False))
    for key in ("0.12-full", "0.12-tokens", "0.12-direct", "0.12-exact", "0.12-postings-0"):
        if key not in rows:
            continue
        score = rows[key]["overlap"]["0.11-full"]["lexical"]
        if score["identical_lists"] != score["queries"]:
            raise ValueError(f"full index ranking drift in {key}")


if __name__=="__main__":
    main()
