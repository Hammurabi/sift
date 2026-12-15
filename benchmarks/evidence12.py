"""Validate the 0.12 evidence bundle and redraw the storage and coverage chart.

Usage: python3 -I benchmarks/evidence12.py docs/evidence-0.12.json output
"""
import argparse
from html import escape
import json
from math import isclose, log2
from pathlib import Path


def require(condition, label):
    if not condition:
        raise ValueError(label)


def validate(bundle):
    controls = {"0.11-full", "0.12-full"}
    expect = {
        "wet": controls | {"0.12-direct", "0.12-tokens", "0.11-balanced", "0.12-balanced",
                           "0.11-discovery", "0.12-discovery", "0.12-exact", "0.12-impact",
                           "0.12-impact512"},
        "sweep": controls | {f"0.12-postings-{n}" for n in (0,384,512,768,1024)}
                          | {f"0.12-{w}256" for w in ("discovery","impact","balanced")},
        "quality": controls | {"balanced", "discovery", "impact-exact", "impact", "distilled"},
        "budgets": controls | {f"excerpt-{n}" for n in (64,256,512,768)}
                            | {f"postings-{n}" for n in (384,512,768,1024)},
    }
    for name, keys in expect.items():
        require(set(bundle[name]["runs"]) == keys, f"missing or extra {name} rows")
    require(set(bundle["vectors"]) == {"0.11", "0.12", "packed128", "packed256", "packed512",
                                      "residual"}, "vector controls")
    wet = bundle["wet"]
    sha = wet["runs"]["0.11-full"]["docs_sha256"]
    for experiment in (wet, bundle["sweep"]):
        meta = experiment["meta"]
        require(meta["full_object"] and meta["queries"] == wet["meta"]["queries"] and
                meta["archive"] == wet["meta"]["archive"] and
                meta["binary_sha256"] == wet["meta"]["binary_sha256"], "WET controls")
        for key, row in experiment["runs"].items():
            require(row["documents"] == 20955 and row["docs_sha256"] == sha and
                    row["ingest"]["stop"] == "complete" and not row["index"]["pending_documents"] and
                    isclose(row["bytes_per_document"] * 20955, row["used_bytes"]), key)
            score = row["overlap"]["0.11-full"]["lexical"]
            require(score["queries"] == 10 and score["baseline_hits"] == 100 and
                    0 <= score["common_hits"] <= min(100, score["hits"]), key)
            if key.endswith(("-full", "-exact", "-direct", "-tokens", "-postings-0")):
                require(score["identical_lists"] == 10 and score["common_hits"] == 100, key)
    ref = bundle["quality"]
    for version, digest in wet["meta"]["binary_sha256"].items():
        require(ref["meta"]["binaries"][version+".0"] == digest, "page and passage binaries")
    for experiment in (ref, bundle["budgets"]):
        meta = experiment["meta"]
        for field in ("input_hashes", "test_inputs_sha256", "test_queries_sha256", "binaries"):
            require(meta[field] == ref["meta"][field], field)
        require(meta["queries"] == 10240 and meta["docs"] == 16240, "probe sizes")
        for key, row in experiment["runs"].items():
            web = row["metrics"]["web"]
            require(web["n"] == 10000 and row["metrics"]["arabic"]["n"] == 240 and
                    row["strict_n"] == 500 and 0 <= row["strict_source_hits"] <= 500 and
                    isclose(row["bytes_per_doc"], (row["directory_bytes"] + row["model_bytes"]) /
                            meta["docs"], abs_tol=0.00001), key)
            require(isclose(web["overlap10"], web["common10"] / web["reference10"],
                            abs_tol=0.000001), key)
            if key.endswith("-full") or key == "impact-exact" or key.startswith("excerpt-"):
                require(row["results_sha256"] == ref["runs"]["0.11-full"]["results_sha256"] and
                        web["ordered10"] == 10000 and row["metrics"]["arabic"]["ordered10"] == 240, key)
    parity = bundle["parity"]
    require(parity["queries"] == 2048 and len(parity["readers"]) == 4 and
            len({r["sha256"] for r in parity["readers"].values()}) == 1 and
            all(r["returned"] == 43520 and r["differences"] == 0
                for r in parity["readers"].values()), "reader parity")
    for key, row in bundle["vectors"].items():
        require(row["database_bytes"] == sum(row["layout"].values()) and
                isclose(row["total_per_vector"] * bundle["vector_info"]["n"],
                        row["database_bytes"] + row["model_bytes"]) and
                0 <= row["recall10"] <= row["float_top10_in_100"] <= 1, key)
    cross = bundle["cross"]
    require(set(cross["runs"]) == {"ar-ar", "ar-en", "en-ar", "en-en"} and
            len(cross["ranks"]) == 4 and {row[0] for row in cross["ranks"]} == set(cross["runs"]),
            "XQuAD directions")
    for direction, rows, columns in cross["ranks"]:
        require(len(rows) == len({row[0] for row in rows}) == 100, direction)
        require(set(columns) == {"id", "cosine", "lexical", "lexical_or", "vector", "hybrid",
                                 "adaptive", "packed", "residual"} and
                set(cross["runs"][direction]["metrics"]) == set(columns) - {"id"}, direction)
        for key, metrics in cross["runs"][direction]["metrics"].items():
            ranks = [r[columns.index(key)] for r in rows]
            require(all(0 <= r <= 100 for r in ranks), key)
            top = [r for r in ranks if 1 <= r <= 10]
            expected = dict(n=100, recall1=ranks.count(1)/100, recall10=len(top)/100,
                            mrr10=sum(1/r for r in top)/100, ndcg10=sum(1/log2(r+1) for r in top)/100)
            require(all(isclose(metrics[k], v) for k,v in expected.items()), direction + " " + key)
    hybrid = bundle["hybrid"]
    require(hybrid["documents"] == hybrid["vectors"] == 20955 and hybrid["docs_sha256"] == sha and
            hybrid["payload_bytes"] == 64 * hybrid["vectors"] and
            hybrid["hits"] == [10]*10 and all(hybrid["semantic"]), "hybrid coverage")
    require(hybrid["vector_index"]["layout"] == "packed" and
            hybrid["vector_index"]["pending"] == 0 and
            hybrid["encoder"]["model_sha256"] == cross["meta"]["encoder"]["model_sha256"] and
            len(hybrid["semantic"]) == 10 and
            isclose(hybrid["bytes_per_document"] * 20955, hybrid["used_bytes"]), "hybrid layout")
    require(hybrid["queries"] == wet["meta"]["queries"] and
            hybrid["hybrid_vs_full"]["baseline_hits"] == 100 and
            hybrid["lexical_vs_full"]["baseline_hits"] == 100 and
            hybrid["full_bytes"] == wet["runs"]["0.12-full"]["used_bytes"], "hybrid controls")
    for name in ("hybrid_vs_full", "lexical_vs_full", "strict_vs_full"):
        counts = hybrid[name]
        require(counts["queries"] == 10 and
                0 <= counts["common_hits"] <= min(counts["baseline_hits"], counts["hits"]) and
                isclose(counts["fraction"], counts["common_hits"] / counts["baseline_hits"]), name)


def chart(bundle):
    full = bundle["wet"]["runs"]
    rows = [(title, full[name]["bytes_per_document"],
             full[name]["overlap"]["0.11-full"]["lexical"]["common_hits"])
            for title, name in (("0.11 full", "0.11-full"), ("0.12 full", "0.12-full"),
                                ("Exact + excerpt", "0.12-exact"), ("Balanced", "0.12-balanced"),
                                ("Impact", "0.12-impact"), ("Discovery", "0.12-discovery"),
                                ("Impact · 512 target", "0.12-impact512"))]
    budgets = bundle["budgets"]["runs"]
    clips = [(label, budgets[key]["bytes_per_doc"], budgets[key]["strict_source_hits"])
             for label, key in [("Default", "0.12-full")] +
             [(f"{n} B budget", f"excerpt-{n}") for n in (768, 512, 256, 64)]]
    out = ['<svg xmlns="http://www.w3.org/2000/svg" width="1000" height="800" viewBox="0 0 1000 800" role="img" aria-labelledby="title desc">',
           '<title id="title">Storage, ranking and retained evidence in SIFT 0.12</title>',
           '<desc id="desc">The top panel compares URL overlap on whole pages. '
           'The lower panel measures supporting text on separate short passages with full postings.</desc>',
           '<rect width="1000" height="800" rx="18" fill="#0d192e"/>',
           '<g font-family="Segoe UI,Arial,sans-serif" style="font-variant-numeric:tabular-nums">']
    def text(x, y, value, size=17, fill="#ecf4ff", weight=500, anchor="start"):
        out.append(f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-size="{size}" '
                   f'font-weight="{weight}" fill="{fill}">{escape(value)}</text>')
    def bar(x, y, value, maximum, color):
        for w, c in ((252, "#243751"), (252*value/maximum, color)):
            out.append(f'<rect x="{x}" y="{y-11}" width="{w:.2f}" height="12" rx="4" fill="{c}"/>')
    def panel(top, title, caption, left, right, samples, maximum, total):
        text(32, top, title, 26, weight=700)
        text(32, top+30, caption, 17, "#b8cce4")
        text(226, top+70, left, 16, "#87bbff", 650)
        text(618, top+70, right, 16, "#6de3cd", 650)
        for i, (name, cost, hits) in enumerate(samples):
            y = top+107+i*39
            text(32, y, name, 17)
            bar(226, y, cost, maximum, "#77afff")
            text(552, y, f"{cost:,.0f}", 18, anchor="end")
            bar(618, y, hits, total, "#52d6bb")
            text(965, y, f"{hits}/{total}", 18, anchor="end")
    panel(43, "How much of the original top ten survives?",
          "20,955 whole pages  ·  10 queries  ·  Each URL counts once per query, regardless of rank.",
          "Live database bytes per page", "URLs shared with 0.11 full", rows, 4200, 100)
    out.append('<path d="M32 418 H968" stroke="#36506b"/>')
    panel(465, "How often can you still quote the source?",
          "16,240 short passages  ·  All five settings preserved the ordered results on 10,240 ordinary queries.",
          "Directory bytes per passage", "Source in top ten with evidence", clips, 1600, 500)
    text(32, 777, "Different collections and byte accounting in each panel. Bars start at zero. Smaller excerpts can omit a match.",
         16, "#b8cce4")
    return "\n".join(out+['</g></svg>', ''])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    data = json.loads(args.source.read_bytes())
    validate(data)
    args.out.mkdir(parents=True, exist_ok=True)
    (args.out/"coverage12.svg").write_text(chart(data), encoding="utf8", newline="\n")
    print("Validated storage, coverage, ranking, vector and multilingual measurements.")
