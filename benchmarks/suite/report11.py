"""Rebuild the 0.11 comparison. Keep the original 0.10 renderer reproducible."""
import argparse
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import report as base


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("source", type=Path)
    p.add_argument("out", type=Path)
    args = p.parse_args()
    base.SCHEMA = 2
    base.SPARSE = ("balanced", "discovery")
    base.GROUPS = {
        "SIFT releases": ("sift09", "sift10", "sift"),
        "Full coverage options": ("tokens", "direct", "uncached", "mapped"),
        "Local readers": ("sqlite", "lucene", "tantivy"),
        "Static, no positions": ("pisa",),
        "Loopback HTTP": base.GROUPS["Loopback HTTP"],
        "Sparse coverage": base.SPARSE,
    }
    base.LABEL.update(sift10="SIFT 0.10", sift="SIFT 0.11", direct="Direct packing",
                      uncached="Cache disabled", mapped="Mapped snapshot", balanced="SIFT balanced")
    base.KEYS = [k for group in base.GROUPS.values() for k in group]
    base.ROTATIONS = len(base.KEYS) - len(base.GROUPS["Loopback HTTP"])
    bundle = base.load(args.source)
    base.validate(bundle)
    data = bundle["corpora"]
    web = data["web"]["results"]
    for name in ("sift09", "sift10", "sift", "tokens", "balanced", "discovery", "uncached", "mapped", "direct"):
        version = {"sift09":"0.9.0", "sift10":"0.10.0"}.get(name, "0.11.0")
        if web[name]["version"] != version:
            raise ValueError(f"unexpected {name} version")
    for corpus in data.values():
        results = corpus["results"]
        for name in ("uncached", "mapped", "tokens", "direct"):
            if (results[name]["quality"] != results["sift"]["quality"] or
                    results[name]["warm"]["hits"] != results["sift"]["warm"]["hits"]):
                raise ValueError(f"check score parity for {name}")
    charts = {k.replace("suite-", "suite11-"): v.replace("Discovery drops terms.", "Sparse modes drop terms.")
              for k,v in base.charts(data)}
    summary = (base.tables(data).replace("measurements-suite.json", "measurements-0.11.json")
               .replace("(suite-", "(suite11-").replace("Discovery can", "Both sparse policies can")
               .replace("Discovery omits", "Sparse coverage omits")
               .replace("all eight", "all thirteen").replace("across eight", "across thirteen")
               .replace("9,600 calls", "15,600 calls")
               .replace("## Web storage", "The 0.11 rows include several writer and reader configurations. Direct uses 4,096-row "
                        "batches instead of 512. Mapped includes the extra snapshot in total bytes. Cache disabled "
                        "means only the immutable segment cache. [Configuration details](release11.md)\n\n## Web storage"))
    if "steady" in data["web"]:
        steady = data["web"]["steady"]
        host = data["web"].get("steady_host", data["web"]["host"])
        model = next((line.partition(":")[2].strip() for line in host if line.startswith("Model name:")), None)
        if model:
            summary += f"- Long warm-up ran on {model}.\n"
        summary = summary.replace("An independent replay keeps",
                                  "![Long warm-up](suite11-steady.svg)\n\nThe rotation keeps")
        groups = base.GROUPS
        base.GROUPS = {k:v for k,v in groups.items() if k != "Loopback HTTP"}
        charts["suite11-steady.svg"] = base.chart(
            "Local retrieval after 10,080 warm-up searches",
            "13 readers  ·  13 rotations  ·  15,600 measured searches per reader  ·  one logical CPU",
            "Log scales  ·  Each reader takes each slot once. Medians use all rotations. Latencies pool all calls.",
            ("Median queries per second  ↑", {k:r["qps"] for k,r in steady.items()}, ",.0f", None),
            ("95th percentile in ms  ↓", {k:r["timings"]["p95_ms"] for k,r in steady.items()}, ".3f", None))
        base.GROUPS = groups
    files = {"measurements-0.11.json":json.dumps(bundle, indent=2, sort_keys=True, ensure_ascii=False,
                                                 allow_nan=False)+"\n",
             "comparison11.md":summary, **charts}
    args.out.mkdir(exist_ok=True, parents=True)
    for name, content in files.items():
        (args.out/name).write_text(content, encoding="utf8", newline="\n")
    print(f"Validated {len(base.KEYS)*len(data)} trials and generated {len(files)} files.")


if __name__ == "__main__":
    main()
