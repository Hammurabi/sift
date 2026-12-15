"""Verify the stored Atlas measurements and rebuild the README figure.

Usage: python3 -I benchmarks/report16.py [--write] [measurements.json]
The counts inside diagnostics are sufficient to recompute all overlap metrics
without distributing crawl URLs. Ranking hashes are checked for consistency.
"""
import argparse
import json
from math import isclose
from pathlib import Path
from xml.sax.saxutils import escape

DOCS = Path(__file__).resolve().parents[1] / "docs"
LABELS = dict(full="Positional", layered="0.15 Layered", passages="Passages",
              complete="Complete", balanced="Balanced", focus="Focus",
              compact="Compact", dense="Dense")


def require(ok, message):
    if not ok:
        raise ValueError(message)


def verify_lists(row, subset, offset):
    cells = [record[offset:offset+4] for record in subset]
    for ref, returned, shared, exact in cells:
        require(0 <= shared <= min(ref, returned) <= max(ref, returned) <= 10,
                "invalid top ten counts")
        require(exact in (0, 1) and (not exact or shared == returned == ref), "invalid order")
    for field, column in (("baseline_hits", 0), ("hits", 1), ("common_hits", 2),
                          ("identical_lists", 3)):
        require(row[field] == sum(x[column] for x in cells), field)
    require(row["queries"] == len(cells), "query count")
    require(row["queries_with_hits"] == sum(x[1] > 0 for x in cells), "nonempty count")
    base = row["baseline_hits"]
    require(row["fraction"] == (row["common_hits"]/base if base else None), "overlap fraction")


def verify(data):
    web = data["web"]
    runs = web["runs"]
    docs = web["ingest"]["indexed"]
    require(docs == 20955 and set(runs) == set(LABELS), "incomplete replay")
    families = {"original": web["queries"], **web["probes"], **web["new_queries"]}
    require(list(families) == web["diagnostic_order"], "inconsistent query order")
    ref = runs["full"]
    require(len(ref["diagnostics"]) == 106, "incomplete query set")
    require(ref["all"]["lexical"]["hits"] == 1045 and ref["all"]["strict"]["hits"] == 967,
            "reference drift")
    for name, row in runs.items():
        records = row["diagnostics"]
        require(row["documents"] == docs and
                row.get("expanded_sha256", row["docs_sha256"]) == web["expanded_sha256"],
                "different document identity")
        require(isclose(row["used_bytes"]/docs, row["bytes_per_document"]), "page cost")
        require(all((a[0], a[4]) == (b[0], b[4]) for a, b in zip(
            records, ref["diagnostics"], strict=True)), "baseline mismatch")
        if name in web["profiles"]:
            c = row["compiler"]
            require(row["file_bytes"] == row["directory_bytes"] == row["used_bytes"] == c["bytes"],
                    "inconsistent file size")
            require(c["document_bytes"] == min(c["geometric_frame_bytes"], c["source_frame_bytes"]),
                    "wrong document frame")
            require(sum(c["coding"]["modes"].values()) == c["verified_operands"]
                    == c["policy"]["retained_keys"], "uncounted operands")
            require(c["bytes"] == c["document_bytes"] + c["posting_bytes"] + 79,
                    "framing mismatch for 20,955 pages")
        start = 0
        for family, probes in families.items():
            batch = records[start:start+len(probes)]
            start += len(probes)
            if family == "original":
                l, s = row["overlap"]["lexical"], row["overlap"]["strict"]
            elif family in web["probes"]:
                l, s = row["probe_overlap"][family], row["strict_probe"][family]
            else:
                l, s = row["new_queries"][family], row["strict_new_queries"][family]
            verify_lists(l, batch, 0)
            verify_lists(s, batch, 4)
            if name in web["profiles"]:
                require(row["missing"][family] == dict(queries=sum(a[8] > 0 for a in batch),
                                                       operands=sum(a[8] for a in batch)),
                        "operand diagnostics")
        require(start == len(records), "diagnostic length")
        for mode, offset in (("lexical", 0), ("strict", 4)):
            total = row["all"][mode]
            verify_lists(total, records, offset)
            same = total["ordered_sha256"] == ref["all"][mode]["ordered_sha256"]
            require(same == (total["identical_lists"] == len(records)), "ranking hash")
    require(len({runs[k]["compiler"]["columns_blake3"] for k in
                 ("passages", "complete", "balanced")}) == 1, "different full vocabularies")
    judged = data["judged"]
    require(judged["meta"]["documents"] == 5183 and judged["meta"]["queries"] == 300,
            "SciFact sample")
    controls = judged["runs"]
    for row in controls.values():
        sizes = row["storage"]
        require(sizes["docs_sha256"] == controls["full"]["storage"]["docs_sha256"]
                and isclose(sizes["live_bytes"]/5183, sizes["live_bpp"]), "paper identity or size")
    for name in ("complete", "numbers"):
        for split in ("clean", "typo"):
            m = controls[name][split]
            diff = m["ndcg10"] - controls["full"][split]["ndcg10"]
            require(isclose(m["ndcg10_vs_full"]["delta"], diff, abs_tol=1e-12), "paired delta")
            require(m["queries"] == 300 and m["top10"]["reference_hits"] == 3000, "test depth")
            same = m["ordered_sha256"] == controls["full"][split]["ordered_sha256"]
            require(same == (m["top100"]["identical_lists"] == m["queries"]), "top 100 hash")
            for key in ("top10", "top100"):
                a = m[key]
                require(0 <= a["identical_lists"] <= m["queries"]
                        and 0 <= a["shared"] <= min(a["reference_hits"], a["hits"]), "judged overlap")


def chart(web):
    runs = web["runs"]
    svg = ['<svg xmlns="http://www.w3.org/2000/svg" width="1040" height="604" '
           'viewBox="0 0 1040 604" role="img" aria-labelledby="title description">',
           '<title id="title">Web storage and agreement across 106 queries</title>',
           '<desc id="description">Bars show bytes per page. Counts show shared top ten '
           'URLs and the number of identical ordinary rankings. Strict results require '
           'body evidence.</desc>',
           '<rect width="1040" height="604" rx="18" fill="#101c2b"/>',
           '<g font-family="DejaVu Sans, Arial, sans-serif">']
    ink, muted, green = "#f3f6fb", "#b3c5db", "#5fddbe"

    def label(x, y, value, size=17, fill=ink, weight=400, anchor="start"):
        svg.append(f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-weight="{weight}" '
                   f'font-size="{size}" fill="{fill}">{escape(str(value))}</text>')

    label(32, 45, "Web storage and ranking agreement", 27, ink, 700)
    label(32, 77, "20,955 Common Crawl pages   /   106 queries   /   top ten results per query", 17, muted)
    for x, name in [(32, "INDEX"), (605, "BYTES / PAGE"), (744, "SHARED"), (871, "IN ORDER"), (1004, "STRICT")]:
        label(x, 122, name, 13, muted, 700, "start" if x == 32 else "end")
    for i, (name, title) in enumerate(LABELS.items()):
        r = runs[name]
        y = 161 + 46*i
        color = {"full": "#879bb4", "layered": "#9db4d0"}.get(name, green)
        cost = r["bytes_per_document"]
        width = 283*cost / runs["full"]["bytes_per_document"]
        svg.append(f'<path d="M32 {y-28} H1006" stroke="#293b4e"/>')
        label(32, y, title, 17, ink, 600)
        svg.append(f'<rect x="186" y="{y-13}" width="{width:.2f}" height="13" rx="3" fill="{color}"/>')
        label(605, y, f"{cost:,.2f}", 17, color, 700, "end")
        for x, count in [(744, "common_hits"), (871, "identical_lists")]:
            a = r["all"]["lexical"]
            n = a["baseline_hits" if count == "common_hits" else "queries"]
            label(x, y, f'{a[count]}/{n}', 16, ink, 400, "end")
        a = r["all"]["strict"]
        label(1004, y, f'{a["common_hits"]}/{a["baseline_hits"]}', 16, ink, 400, "end")
    svg.extend(['<path d="M32 507 H1006" stroke="#374961"/>',
                '<rect x="32" y="528" width="13" height="13" rx="2" fill="#9db4d0"/>',
                '<rect x="278" y="528" width="13" height="13" rx="2" fill="#5fddbe"/>'])
    label(55, 540, "SQLite live storage", 15, muted)
    label(301, 540, "Atlas snapshot file", 15, muted)
    label(32, 574, "Strict counts shared URLs with verified body evidence. In order counts identical ordinary lists.", 15, muted)
    return "\n".join(svg+['</g></svg>', ''])


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("report", type=Path, nargs="?", default=DOCS/"measurements-0.16.json")
    ap.add_argument("--write", action="store_true", help="regenerate coverage16.svg")
    args = ap.parse_args()
    data = json.loads(args.report.read_text(encoding="utf-8"))
    verify(data)
    fig = chart(data["web"])
    target = args.report.with_name("coverage16.svg")
    if args.write:
        target.write_text(fig, encoding="utf-8")
    else:
        require(target.read_text(encoding="utf-8") == fig, "stale chart")
    print("Verified storage, query counts, ranking agreement, SciFact deltas and figure.")
