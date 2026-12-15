"""Check independent 0.11 replays and render the WET comparison."""
from math import isclose
from pathlib import Path
from statistics import median
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import report


def verify(data):
    wet = data["wet"]
    digest = wet["runs"]["0.11-full"]["docs_sha256"]
    for test in [wet, data["sweep"]]:
        if (test["archive"] != wet["archive"] or test["queries"] != wet["queries"] or
                test["binary_sha256"] != wet["binary_sha256"] or not test["full_object"]):
            raise ValueError("WET source, binaries or queries differ")
        for name, row in test["runs"].items():
            n = row["documents"]
            if (row["docs_sha256"] != digest or n != 20955 or row["ingest"]["stop"] != "complete" or
                not isclose(row["bytes_per_document"]*n, row["used_bytes"]) or
                row["host_output_bytes"] != row["ingest"]["oublock_bytes"]+row["pack"]["oublock_bytes"] or
                row["lexical"]["queries_per_second"] != median(x["queries_per_second"] for x in row["rounds"]) or
                len(row["rounds"]) != test["rounds"]):
                raise ValueError(f"{name} input, size or timing mismatch")
            for metric in row["overlap"]["0.11-full"].values():
                if not isclose(metric["common_hits"]/metric["baseline_hits"], metric["fraction"]):
                    raise ValueError(f"{name} invalid overlap")
    if len({row["score_sha256"] for row in data["graph"]["runs"].values()}) != 1:
        raise ValueError("PageRank mismatch")
    replay = data["synthetic"]
    for row in replay["medians"]:
        rates = [x["queries_per_second"] for x in replay["trials"] if x["engine"]==row["engine"]]
        if len(rates)!=6 or not isclose(row["queries_per_second"], median(rates)):
            raise ValueError("incomplete rotation")


def render(data, out):
    verify(data)
    out.mkdir(exist_ok=True, parents=True)
    report.GROUPS = {"Full postings": ("0.10-full", "sift", "direct"),
                     "Reduced coverage": ("0.10-discovery", "balanced", "discovery")}
    report.LABEL.update({"0.10-full":"0.10 staged", "sift":"0.11 staged", "direct":"0.11 direct",
                         "0.10-discovery":"0.10 discovery", "balanced":"0.11 balanced", "discovery":"0.11 discovery"})
    rows = {k.removeprefix("0.11-") if k!="0.11-full" else "sift":r for k,r in data["wet"]["runs"].items()}
    title = "What fits on disk and what changes in search?"
    top = report.chart(title,
        "20,955 Common Crawl pages  ·  one complete WET object  ·  ten queries  ·  four 200-search passes",
        "Bars start at zero. URL overlap compares top tens against 0.11 full postings. It does not measure relevance.",
        ("Live bytes per page  ↓", {k:r["bytes_per_document"] for k,r in rows.items()}, ",.0f", 4500),
        ("Top-ten URLs retained  ↑", {k:r["overlap"]["0.11-full"]["lexical"]["fraction"]
                                       for k,r in rows.items()}, ".0%", 1))
    writes = report.chart("How much data did the writer send to storage?",
        "20,955 pages  ·  import and final pack  ·  decimal MB  ·  Linux process output counters",
        "Bars start at zero. File sizes include free pages. Host writes cannot predict flash wear or drive life.",
        ("Final directory in MB  ↓", {k:r["directory_bytes"]/1e6 for k,r in rows.items()}, ",.2f", 90),
        ("Host writes in MB  ↓", {k:r["host_output_bytes"]/1e6 for k,r in rows.items()}, ",.1f", 900))
    for name, svg in [("retention", top), ("writes", writes)]:
        (out/f"suite11-{name}.svg").write_text(svg, encoding="utf8", newline="\n")
    print("Validated the WET inputs, transfer counters, graph scores, and synthetic reader medians.")


if __name__ == "__main__":
    render(report.read(Path(sys.argv[1])), Path(sys.argv[2]))
