"""Rebuild the 0.12 comparison from matched measurements or the saved JSON bundle."""
import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import report as base


GROUPS = {
    "SIFT releases": ("sift10", "sift11", "sift"),
    "Full postings": ("tokens", "exact"),
    "Local readers": ("sqlite", "lucene", "tantivy"),
    "Static, no positions": ("pisa",),
    "Loopback HTTP": base.GROUPS["Loopback HTTP"],
    "Sparse coverage": ("balanced", "impact", "discovery"),
}
LABELS = dict(base.LABEL, sift10="SIFT 0.10", sift11="SIFT 0.11", sift="SIFT 0.12",
              exact="SIFT exact + excerpt", balanced="SIFT balanced", impact="SIFT impact")
# The rotation used persistent pipe readers only, excluding SQLite and HTTP.
ROTATED = {g: tuple(k for k in keys if k != "sqlite")
           for g, keys in GROUPS.items() if g != "Loopback HTTP"}
N = sum(map(len, ROTATED.values()))


@contextmanager
def layout(groups):
    """Reuse the original renderer without changing the historical reports."""
    saved = base.GROUPS, base.KEYS, base.LABEL, base.ROTATIONS, base.SCHEMA, base.SPARSE
    try:
        base.GROUPS, base.LABEL = groups, LABELS
        base.KEYS = [k for keys in groups.values() for k in keys]
        base.ROTATIONS, base.SCHEMA = N, 3
        # This allowlist governs display shortening. Check complete postings separately.
        base.SPARSE = (*GROUPS["Sparse coverage"], "exact")
        yield
    finally:
        base.GROUPS, base.KEYS, base.LABEL, base.ROTATIONS, base.SCHEMA, base.SPARSE = saved


def validate(bundle):
    data = bundle["corpora"]
    # Validate the wider sequential trial and narrower rotation independently.
    web = dict(data["web"])
    steady = web.pop("steady", None)
    base.validate(dict(bundle, corpora=dict(data, web=web)))
    for dataset, trial in data.items():
        rows = trial["results"]
        for key in ("sift10", "sift11", "sift", "tokens", "exact", "impact", "balanced", "discovery"):
            expected = {"sift10": "0.10.0", "sift11": "0.11.0"}.get(key, "0.12.0")
            if rows[key]["version"] != expected:
                raise ValueError(f"{dataset}/{key} unexpected reader version")
        if rows["exact"]["storage"]["sparse_documents"] != 0:
            raise ValueError(f"{dataset} exact writer dropped postings")
        for key in ("sift11", "tokens", "exact"):
            if (rows[key]["quality"] != rows["sift"]["quality"] or
                    any(rows[key]["warm"][k] != rows["sift"]["warm"][k] for k in ("hits", "nonempty"))):
                raise ValueError(f"{dataset}/{key} full coverage metrics differ")
    if "steady" in data["web"]:
        with layout(ROTATED | {"Loopback HTTP": ()}):
            base.check_steady(steady, web["results"])
            for key, row in steady.items():
                if (any(t["qps"] <= 0 for t in row["runs"]) or
                        any(not 0 <= t["p50_ms"] <= t["p95_ms"] <= t["p99_ms"]
                            for t in [*row["runs"], row["timings"]])):
                    raise ValueError(f"{key} invalid rotation timings")


def render(bundle):
    data = bundle["corpora"]
    web = data["web"]["results"]
    chart_files = {k.replace("suite-", "suite12-"):
                   v.replace("Discovery drops terms.", "Sparse modes drop terms.")
                   for k, v in base.charts(data)}
    full, exact = (web[k]["storage"]["bytes_per_doc"] for k in ("sift", "exact"))
    sample = web["exact"]["check"]
    overview = (
        f"**Full postings with shorter excerpts.** SIFT exact + excerpt used {exact:,.1f} bytes per "
        f"web passage ({exact/full:.1%} of the default’s {full:,.1f}). It kept every indexed position "
        f"and shortened {sample['tested']-sample['exact']} of {sample['tested']} sampled bodies. "
        "It matched the default’s aggregate scores on both labeled tests. A matching term can lie "
        "outside the saved text. [Citation and ranking checks](quality12.md)\n\n"
        "The exact row uses `--impact` with `SIFT_IMPACT_POSTINGS_BYTES=0`. The ordinary "
        "[impact policy](impact12.md), balanced and discovery can drop occurrences. "
        "The tokens row keeps the entire display text. All five variants enable the token codec. "
        "The web speed probes carry no relevance judgments.\n\n"
    )
    summary = (base.tables(data)
               .replace("# Search engine measurements", "# SIFT 0.12 and other search engines")
               .replace("measurements-suite.json", "measurements-0.12.json")
               .replace("../README.md#earlier-comparison-of-08-and-09", "comparison11.md")
               .replace("(suite-", "(suite12-")
               .replace("## Web storage", overview + "## Web storage")
               .replace("Discovery can return shorter passages.",
                        "A shortened body counts as a field mismatch even when every term remains indexed.")
               .replace("Discovery omits many input terms.", "Sparse policies may omit input terms.")
               .replace("Adapted QA retrieval, not exhaustive relevance judgments.",
                        "Other relevant paragraphs can go uncredited.")
               .replace("- Scifact ran", "- SciFact ran")
               .replace("An independent replay keeps all eight local readers open.",
                        f"![Long warm-up](suite12-steady.svg)\n\nThe rotation keeps {N} pipe readers open.")
               .replace("all eight readers", f"all {N} readers")
               .replace("across eight rounds", f"across {N} rounds")
               .replace("9,600 calls", f"{N*1200:,} calls"))
    if "steady" in data["web"]:
        rows = data["web"]["steady"]
        host = data["web"].get("steady_host", data["web"]["host"])
        model = next((l.partition(":")[2].strip() for l in host if l.startswith("Model name:")), None)
        if model:
            summary += f"- The long warm-up ran on {model}.\n"
        with layout(ROTATED):
            chart_files["suite12-steady.svg"] = base.chart(
                "Local retrieval after 10,080 warm-up searches",
                f"{N} readers  ·  {N} rotations  ·  {N*1200:,} timed searches per reader  ·  one logical CPU",
                "Log scales  ·  Each reader takes each slot once. Rates use round medians. Latencies pool all calls.",
                ("Median queries per second  ↑", {k:r["qps"] for k,r in rows.items()}, ",.0f", None),
                ("95th percentile in ms  ↓", {k:r["timings"]["p95_ms"] for k,r in rows.items()}, ".3f", None))
    return {"measurements-0.12.json": json.dumps(bundle, indent=2, sort_keys=True,
                                                 ensure_ascii=False, allow_nan=False)+"\n",
            "comparison12.md": summary, **chart_files}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    with layout(GROUPS):
        bundle = base.load(args.source)
        validate(bundle)
        files = render(bundle)
        args.out.mkdir(exist_ok=True, parents=True)
        for name, content in files.items():
            (args.out/name).write_text(content, encoding="utf8", newline="\n")
        print(f"Validated {len(base.KEYS)*len(base.SETS)} trials and generated {len(files)} files.")


if __name__ == "__main__":
    main()
