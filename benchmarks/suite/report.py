"""Validate matched trials and render the comparison from JSON. Python 3.12, stdlib."""
import argparse
from html import escape
import json
from math import ceil, floor, isclose, log10
from pathlib import Path
from statistics import median


GROUPS = {
    "Local readers": ("sift09", "sift", "tokens", "sqlite", "lucene", "tantivy"),
    "Static, no positions": ("pisa",),
    "Loopback HTTP": ("elastic", "meili", "typesense", "vespa"),
    "Sparse coverage": ("discovery",),
}
LABEL = {
    "sift09": "SIFT 0.9", "sift": "SIFT 0.10", "tokens": "SIFT + tokens",
    "discovery": "SIFT discovery", "sqlite": "SQLite FTS5", "lucene": "Lucene",
    "tantivy": "Tantivy", "pisa": "PISA + fields", "elastic": "Elasticsearch",
    "meili": "Meilisearch", "typesense": "Typesense", "vespa": "Vespa",
}
KEYS = [key for group in GROUPS.values() for key in group]
SETS = ("web", "scifact", "arabic")
RAW = "measurements-suite.json"
SCHEMA = 1
SPARSE = ("discovery",)
ROTATIONS = 8


def read(path):
    return json.loads(path.read_text(encoding="utf8"))


def load(source):
    if source.is_file():
        return read(source)
    data = {}
    for path in sorted(source.rglob("meta.json")):
        meta = read(path)
        name = meta["dataset"]
        if name in data:
            raise ValueError(f"duplicate {name} fixture")
        host = path.with_name("host.txt")
        results = {}
        for item in sorted(path.parent.glob(f"{name}-*.json")):
            row = read(item)
            key = row["engine"]
            if key in results:
                raise ValueError(f"duplicate {name}/{key}")
            results[key] = row
        data[name] = {"meta": meta, "results": results,
                      "host": host.read_text().splitlines() if host.exists() else []}
        recovery = path.with_name("recovery.json")
        if recovery.exists() and name == "web":
            data[name]["recovery"] = read(recovery)
        steady = path.with_name("steady.txt")
        if steady.exists() and name == "web":
            runs = [json.loads(s[7:]) for s in steady.read_text().splitlines() if s.startswith("STEADY ")]
            if len(runs) != ROTATIONS:
                raise ValueError("incomplete set of rotated readers")
            data[name]["steady"] = {r["engine"]: r for r in runs}
    return {"schema": SCHEMA, "corpora": data}


def check_steady(rows, web):
    expected = set(KEYS) - set(GROUPS["Loopback HTTP"])
    if set(rows) != expected:
        raise ValueError("incomplete rotation")
    for key, r in rows.items():
        ref = web[key]
        if (key != r["engine"] or r["version"] != ref["version"]
                or r["docs_sha256"] != ref["raw"]["docs_sha256"]
                or r["queries_sha256"] != ref["queries_sha256"]
                or r["n"] != ref["n"] or r["queries"] != ref["queries"]
                or r["cpu"] != rows["sift"]["cpu"] or r["warmup"] != 10080
                or len(r["runs"]) != ROTATIONS or r["timings"]["n"] != ROTATIONS*1200
                or r["qps"] != median(t["qps"] for t in r["runs"])
                or any(t["n"] != 1200 or t["hits"] != ref["warm"]["hits"] * 5 for t in r["runs"])):
            raise ValueError(f"{key} invalid long warm-up or unmatched inputs")


def rotated(rows):
    lines = ["### Local readers after 10,080 warm-up searches", "",
             "An independent replay keeps all eight local readers open. Each reader occupies every timing slot once. "
             "Each round uses the same shuffled 1,200 probes for all eight readers. "
             "Rates show the median and range across eight rounds. Percentiles pool 9,600 calls per reader. "
             "The fixture and hit counts match the short run. Compare within this table. "
             "Its machine, memory pressure and warm-up can differ from the sequential run.", "",
             "| Reader | Median/s | Range/s | p50 ms | p95 ms | p99 ms |",
             "| --- | ---: | ---: | ---: | ---: | ---: |"]
    for key in KEYS:
        if key in rows:
            r = rows[key]
            rates = [s["qps"] for s in r["runs"]]
            cells = [LABEL[key], f"{r['qps']:,.1f}", f"{min(rates):,.0f}–{max(rates):,.0f}",
                     *[f"{r['timings'][p]:.3f}" for p in ("p50_ms", "p95_ms", "p99_ms")]]
            lines.append("| " + " | ".join(cells) + " |")
    return [*lines, ""]


def validate(bundle):
    data = bundle["corpora"]
    if bundle["schema"] != SCHEMA or set(data) != set(SETS):
        raise ValueError("expected web, scifact and arabic")
    reference = data["web"]["results"]
    if set(reference) != set(KEYS):
        raise ValueError("missing or unrecognized web engines")
    if "steady" in data["web"]:
        check_steady(data["web"]["steady"], reference)
    if "recovery" in data["web"]:
        controls = data["web"]["recovery"]["controls"]
        if set(controls) != {"sift", "elastic"}:
            raise ValueError("missing recovery controls")
        for key, row in controls.items():
            if row["version"] != reference[key]["version"] or row["cpu"] != reference["typesense"]["cpu"]:
                raise ValueError("recovery control mismatch")
        subset = dict(data["web"], results={**reference, **controls})
        del subset["recovery"]
        validate({"schema": SCHEMA, "corpora": {**data, "web": subset}})
    for name, trial in data.items():
        meta, rows = trial["meta"], trial["results"]
        if meta["dataset"] != name or set(rows) != set(KEYS):
            raise ValueError(f"{name} incomplete or unexpected runs: {set(rows) ^ set(KEYS)}")
        n, q = meta["documents"], meta["queries"]
        raw = rows["sift"]["raw"]
        if raw["docs_sha256"] != meta["docs_sha256"] or raw["body_bytes"] != meta["body_bytes"]:
            raise ValueError(f"{name} source mismatch")
        for key, r in rows.items():
            tag = f"{name}/{key}"
            if (r["engine"] != key or r["version"] != reference[key]["version"]
                    or r["dataset"] != name or r["n"] != n or r["queries"] != q
                    or r["raw"] != raw or r["queries_sha256"] != meta["queries_sha256"]
                    or r["cpu"] != rows["sift"]["cpu"]):
                raise ValueError(f"{tag} inputs, CPU or version differ")
            s, warm, check = r["storage"], r["warm"], r["check"]
            if (s["total_bytes"] <= 0 or not isclose(s["total_bytes"]/n, s["bytes_per_doc"])
                    or not isclose(n/r["build_s"], r["documents_s"])
                    or not isclose(raw["input_bytes"]/s["total_bytes"], s["input_to_store"])):
                raise ValueError(f"{tag} invalid totals")
            if (not 0 <= check["exact"] <= check["tested"] or check["tested"] < min(n, 64)
                    or (key not in SPARSE and check["tested"] != check["exact"])):
                raise ValueError(f"{tag} field checks failed")
            if (warm["n"] != 3*q or len(warm["runs"]) != 3 or warm["qps"] != median(warm["runs"])
                    or r["first"]["n"] != q or r["display"]["n"] != q):
                raise ValueError(f"{tag} incomplete passes or wrong median")
            for timing in (r["first"], warm, r["display"]):
                if not (0 <= timing["p50_ms"] <= timing["p95_ms"] <= timing["p99_ms"]
                        and timing["qps"] > 0 and 0 <= timing["nonempty"] <= q):
                    raise ValueError(f"{tag} invalid timings")
            if name == "web":
                if r["quality"] is not None or "mixed_error" in r:
                    raise ValueError(f"{tag} invalid web trial")
                if n >= 2048 and key != "pisa" and (r.get("mixed") or {}).get("appended") != 2048:
                    raise ValueError(f"{tag} missing mixed workload")
            elif not all(0 <= r["quality"][k] <= 1 for k in ("ndcg10", "mrr10", "recall100")):
                raise ValueError(f"{tag} invalid quality")


def chart(title, sub, footer, left, right, replay=False):
    """Use zero-based bars for bounded scores and log dots for skewed timings and sizes."""
    out = []
    def text(x, y, value, size=16, color="#eff5ff", weight=510, anchor="start"):
        out.append(f'<text x="{x}" y="{y}" fill="{color}" font-size="{size}" '
                   f'font-weight="{weight}" text-anchor="{anchor}">{escape(value)}</text>')
    text(28, 42, title, 26, weight=700)
    text(28, 71, sub, 16, "#b9cae4")
    groups = GROUPS.copy()
    if replay:
        groups["Loopback HTTP"] = ("elastic", "meili", "vespa")
        groups["Separate run"] = ("sift2", "elastic2", "typesense")
    scales = []
    for x, (head, values, _, ceiling) in zip((226, 595), (left, right)):
        text(x, 111, head, 16, "#c5d7f0", 640)
        if not ceiling:
            low = floor(log10(min(values.values()))*2)/2
            high = max(low+1, ceil(log10(max(values.values()))*2)/2)
            scales.append((low, high))
            for tick in range(ceil(low), floor(high)+1):
                xpos = round(x + 243*(tick-low)/(high-low))
                suffix = f"{10**tick:,.0f}" if tick >= 0 else f"{10**tick:g}"
                text(xpos, 137, suffix, 13, "#aabedb", 500, "middle")
    y = 149 if scales else 122
    for group, engines in groups.items():
        out.append(f'<path d="M28 {y}H932" stroke="#2b405c"/>')
        text(28, y+21, group.upper(), 13, "#9cb4d3", 700)
        y += 44
        for key in engines:
            color = {"sift": "#56dcc4", "tokens": "#56dcc4", "sift09": "#9fb0c8",
                     "discovery": "#ffc478", "balanced": "#ffd999", "sift10": "#9fb0c8",
                     "direct": "#51dec1", "mapped": "#51dec1", "pisa": "#c1b3ff"}.get(key, "#87b3f6")
            original = {"sift2": "sift", "elastic2": "elastic"}.get(key, key)
            if key == "sift2":
                color = "#56dcc4"
            text(28, y+5, LABEL[original], 16, color if key.startswith("sift") or
                 key in ("discovery", "tokens") else "#eff5ff", 650)
            for i, (x, (_, values, fmt, ceiling)) in enumerate(zip((226, 595), (left, right))):
                if ceiling:
                    for w, c in ((243, "#1d314b"), (243*values[key]/ceiling, color)):
                        out.append(f'<rect x="{x}" y="{y-8}" width="{w:.2f}" height="16" rx="3" fill="{c}"/>')
                else:
                    low, high = scales[i]
                    dot = x + 243 * (log10(values[key])-low)/(high-low)
                    out.append(f'<path d="M{x} {y}h243" stroke="#334765" stroke-width="2"/>')
                    for tick in range(ceil(low), floor(high)+1):
                        mark = round(x + 243*(tick-low)/(high-low))
                        out.append(f'<path d="M{mark} {y-5}v10" stroke="#607795"/>')
                    out.append(f'<circle cx="{dot:.2f}" cy="{y}" r="6" fill="{color}"/>')
                text(x+335, y+5, format(values[key], fmt), 16, anchor="end")
            y += 33
        y -= 10
    text(28, y+24, footer, 15, "#b9cae4")
    height = y + 46
    return "\n".join([
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 960 {height}" width="960" '
        f'height="{height}" role="img" aria-labelledby="t d">',
        f'<title id="t">{escape(title)}</title><desc id="d">{escape(sub+" "+footer)}</desc>',
        f'<rect width="960" height="{height}" rx="18" fill="#0d192e"/>',
        '<g font-family="system-ui,sans-serif" style="font-variant-numeric:tabular-nums">',
        *out, "</g></svg>", ""
    ])


def charts(data):
    web = data["web"]["results"].copy()
    replay = data["web"].get("recovery")
    if replay:
        web.update({key+"2": row for key,row in replay["controls"].items()})
    n, q = web["sift"]["n"], web["sift"]["queries"]
    def values(section, field, corpus="web"):
        rows = web if corpus == "web" else data[corpus]["results"]
        return {k: r[section][field] for k, r in rows.items()}
    yield "suite-storage.svg", chart(
        "Storage and indexing", f"{n:,} Common Crawl passages  ·  one logical CPU  ·  all persistent data files",
        "Log scales  ·  Each tick is 10× the previous value. Typesense rebuilds its RAM index. Discovery drops terms.",
        ("Bytes per passage  ↓", values("storage", "bytes_per_doc"), ",.0f", None),
        ("Passages indexed per second  ↑", {k: r["documents_s"] for k,r in web.items()}, ",.0f", None), replay)
    yield "suite-search.svg", chart(
        "Retrieval on a warm index", f"{q:,} queries × 3 passes  ·  one client  ·  up to ten ranked IDs  ·  {n:,} passages",
        "Log scales  ·  Each tick is 10× the previous value. Client overhead is included. Compare within each group.",
        ("Queries per second  ↑", values("warm", "qps"), ",.0f", None),
        ("95th percentile in ms  ↓", values("warm", "p95_ms"), ".3f", None), replay)
    a, b = (data[k]["meta"]["queries"] for k in SETS[1:])
    yield "suite-quality.svg", chart(
        "How high did a relevant passage rank?", f"nDCG at 10  ·  {a} science claims and {b} Arabic questions  ·  both scales run from 0 to 1",
        "Higher is better. These adapted tests use shortened queries and passages. Small differences can reflect ties.",
        ("SciFact  ·  English", values("quality", "ndcg10", "scifact"), ".3f", 1),
        ("XQuAD  ·  Arabic", values("quality", "ndcg10", "arabic"), ".3f", 1))


def recovery_table(web, recovery):
    lines = ["## Post-restart rerun", "",
             f"The three configurations below ran on {recovery['cpu_model']} in the order shown. "
             "The control results appear only in this table, the separate chart group and the raw data. "
             "The main tables retain the original SIFT and Elasticsearch results.", "",
             "| Engine | B/doc | Docs/s | Reopen s | Warm/s | p95 ms | With fields/s | Mixed/s | Idle MiB |",
             "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"]
    for k in ("typesense", "sift", "elastic"):
        r = web[k] if k == "typesense" else recovery["controls"][k]
        lines.append(f"| {LABEL[k]} | {r['storage']['bytes_per_doc']:,.1f} | {r['documents_s']:,.0f} | "
                     f"{r['reopen_s']:.3f} | {r['warm']['qps']:,.1f} | {r['warm']['p95_ms']:.3f} | "
                     f"{r['display']['qps']:,.1f} | {r['mixed']['qps']:,.1f} | {r['resources']['idle_rss']/2**20:,.1f} |")
    return [*lines, ""]


def tables(data):
    web = data["web"]["results"]
    raw = web["sift"]["raw"]
    n, q = web["sift"]["n"], web["sift"]["queries"]
    md = [
        "# Search engine measurements", "",
        "[Method and reproduction](../benchmarks/suite/protocol.md) · "
        "[Source metadata, hashes and raw results](measurements-suite.json) · "
        "[Earlier SIFT comparisons](../README.md#earlier-comparison-of-08-and-09)", "",
        f"One serial client on one logical CPU. Each dataset runs on its own machine. "
        f"The web test uses {n:,} English Common Crawl passages and {q:,} known-hit queries. "
        "The science and Arabic tests use separate, adapted relevance judgments. "
        "The tables group results by architecture and coverage. A dash marks a missing or inapplicable measurement.", "",
        "## Web storage", "",
        f"The uncompressed TSV contains {raw['input_bytes']:,} bytes, including {raw['body_bytes']:,} body bytes, "
        f"{raw['tokens']:,} body tokens and {raw['term_doc_pairs']:,} distinct term–document pairs. "
        "Each passage has a synthetic URL, constant title and at most 1,536 normalized UTF-8 body bytes. "
        "Original HTML, arbitrary URLs and crawler state would change the budget.", "",
        "![Storage and indexing](suite-storage.svg)", "",
        "Logical file lengths include the display copy. Input/store above 1 means the store is smaller than its TSV. "
        "The field check counts exact matches on a deterministic sample after reopening. "
        "Discovery can return shorter passages. PISA includes a separate compressed display database. "
        "Typesense rebuilds a search index in RAM.", "",
    ]

    recovery = data["web"].get("recovery")
    if recovery:
        md[6:6] = [
            "**Web exception.** Typesense passed the health check but failed the post-restart count on the "
            "first VM. The adapter now waits for all documents before issuing searches. The web row marked † "
            "comes from a separate run with the same hashes. Compare it with the SIFT and Elasticsearch "
            "controls on that runner. Both relevance tests completed on their original machines.", "",
        ]

    def table(head, cells, web_only=True):
        md.extend(["| Engine | " + " | ".join(head) + " |", "| --- |" + " ---: |"*len(head)])
        for k in KEYS:
            row = cells(k, web[k])
            marker = " †" if recovery and web_only and k == "typesense" else ""
            md.append("| " + LABEL[k] + marker + " | " + " | ".join(row) + " |")
        md.append("")

    def fmt(number, digits=2, divisor=1):
        return "—" if number is None else f"{number/divisor:,.{digits}f}"

    def mib(number):
        return fmt(number, 2, 2**20)

    table(["MiB", "B/doc", "Input/store", "Index MiB", "Proxy MiB", "Bits/token", "Bits/pair", "Exact fields"],
          lambda k,r: [mib(r["storage"]["total_bytes"]), fmt(r["storage"]["bytes_per_doc"], 1),
                       fmt(r["storage"]["input_to_store"]), mib(r["storage"]["index_bytes"]),
                       mib(r["storage"].get("index_proxy_bytes")), fmt(r["storage"]["bits_per_token"]),
                       fmt(r["storage"]["bits_per_pair"]), f"{r['check']['exact']}/{r['check']['tested']}"])
    p = web["pisa"]["storage"]
    md.extend([
        "Index subtotals count different structures. SIFT includes packed and FTS trees, SQLite its FTS trees, "
        "Vespa its ready index and PISA a static index without positions. Bits use these subtotals divided by "
        "normalized input counts. SIFT also indexes title and URL information. Discovery omits many input terms. "
        "The proxy subtracts identifiable field files and still includes metadata and IDs. Opaque files stay unsplit.", "",
        f"PISA used {mib(p['postings_bytes'])} MiB for postings, {mib(p['lexicon_bytes'])} MiB for the lexicon, "
        f"{mib(p['wand_bytes'])} MiB for WAND data and {mib(p['fields_bytes'])} MiB for fields.", "",
        "## Web retrieval", "", "![Warm retrieval](suite-search.svg)", "",
        "Top ten external IDs, including client overhead. SQLite runs in process. SIFT, Tantivy, Lucene and PISA "
        "use pipes. The four services use loopback HTTP. Lucene and Tantivy read stored IDs. "
        "SIFT uses its packed BM25 reader with no second-stage features. "
        "The three warm rates are separate passes, followed by their median. Latencies pool the three passes. "
        "Hit queries are nonempty responses in the first warm pass.", ""
    ])
    table(["Passes in queries/s", "Median/s", "p50 ms", "p95 ms", "p99 ms", "Hit queries", "IDs"],
          lambda k,r: [" / ".join(fmt(v, 0) for v in r["warm"]["runs"]), fmt(r["warm"]["qps"], 1),
                       *[fmt(r["warm"][f"p{i}_ms"], 3) for i in (50,95,99)],
                       f"{r['warm']['nonempty']}/{q}", str(r["warm"]["hits"])])
    if "steady" in data["web"]:
        md.extend(rotated(data["web"]["steady"]))
    md.extend(["### First pass and display lookup", "",
               "The first pass follows a restart and count check with OS caches intact. PISA warms mappings on open. "
               "The display pass requests IDs then fetches the first stored document if any. "
               "It excludes snippet selection and HTML generation.", ""])
    table(["Open s", "First/s", "First p95 ms", "With fields/s", "Fields p95 ms", "Fields p99 ms"],
          lambda k,r: [fmt(r["reopen_s"], 3), fmt(r["first"]["qps"], 1), fmt(r["first"]["p95_ms"], 3),
                       fmt(r["display"]["qps"], 1), fmt(r["display"]["p95_ms"], 3),
                       fmt(r["display"]["p99_ms"], 3)])
    md.extend(["## Indexing and memory", "",
               "Build includes each adapter’s commit, flush or packing policy. Initialization is separate. "
               "Peak RSS samples the build every 150 ms. Idle RSS follows queries. Both include the client. "
               "Native budgets vary and service containers have a 6 GiB ceiling. Host writes are approximate Linux "
               "process and container counters divided by input bytes in the last column. They cannot establish SSD wear.", ""])
    table(["Init s", "Build s", "Docs/s", "Peak MiB", "Idle MiB", "Writes MiB", "Writes/input"],
          lambda k,r: [fmt(r["init_s"], 3), fmt(r["build_s"], 2), fmt(r["documents_s"], 0),
                       *[mib(r["resources"][i]) for i in ("sampled_peak_rss","idle_rss","host_output_bytes")],
                       fmt(r["resources"]["write_to_input"])])
    md.extend(["## Searching during an append", "",
               "A reader runs during an additional 2,048 writes. The final count is checked. "
               "Readers can see different snapshots. SIFT can switch to full lexical search, SQLite optimizes and vacuums, "
               "Lucene and Tantivy refresh after commit. Durations and query counts vary. "
               "These burst measurements cannot establish equal freshness or sustained throughput.", ""])
    table(["Append s", "Searches", "Queries/s", "p50 ms", "p95 ms", "p99 ms"],
          lambda k,r: [fmt((r.get("mixed") or {}).get(key), digits) for key,digits in (
              ("append_s", 3), ("n", 0), ("qps", 1), ("p50_ms", 3), ("p95_ms", 3), ("p99_ms", 3))])
    if recovery:
        md.extend(recovery_table(web, recovery))
    md.extend(["## Ranking", "", "![Adapted relevance tests](suite-quality.svg)", "",
               "Both tests score a separate top-100 request. Queries keep up to eight filtered terms. "
               "nDCG rewards placing relevant passages near the top, MRR measures the first relevant rank, "
               "and recall measures the fraction of known positives retrieved. "
               "Ties and native scoring differ. Meilisearch and Typesense use unions of per-term searches. "
               "These scores apply only to this adaptation.", ""])
    for dataset, title in (("scifact", "BEIR SciFact"), ("arabic", "XQuAD Arabic")):
        meta = data[dataset]["meta"]
        md.extend([f"### {title}", "", f"{meta['documents']:,} passages and {meta['queries']:,} queries. "
                   + meta["query_policy"], ""])
        table(["nDCG@10", "MRR@10", "Recall@100"], lambda k,r: [
            fmt(data[dataset]["results"][k]["quality"][i], 4) for i in ("ndcg10", "mrr10", "recall100")], web_only=False)
    md.extend(["## Versions and sources", ""])
    table(["Version or revision"], lambda k,r: [r["version"].split("@")[-1][:12]], web_only=False)
    for name in SETS:
        meta = data[name]["meta"]
        md.append(f"- [{meta['attribution']}]({meta['source']}) · {meta['license']}")
    md.extend(["", "### Runner details", ""])
    for name in SETS:
        model = next((s.partition(":")[2].strip() for s in data[name]["host"]
                      if s.startswith("Model name:")), "unrecorded")
        md.append(f"- {name.capitalize()} ran on {model}.")
    return "\n".join(md) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="Downloaded measurements directories or the saved JSON bundle")
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    bundle = load(args.source)
    validate(bundle)
    data = bundle["corpora"]
    files = {RAW: json.dumps(bundle, ensure_ascii=False, allow_nan=False, indent=2, sort_keys=True) + "\n",
             "comparison.md": tables(data), **dict(charts(data))}
    args.destination.mkdir(parents=True, exist_ok=True)
    for name, contents in files.items():
        (args.destination / name).write_text(contents, encoding="utf8", newline="\n")
    print(f"Validated {len(KEYS)*len(SETS)} trials and generated {len(files)} files.")


if __name__ == "__main__":
    main()
