"""Generate the README figure and the 0.22 replay tables from verified reports."""
from html import escape
from pathlib import Path
import sys
import json
sys.path.insert(0, str(Path(__file__).resolve().parent))
from verify22 import DOCS, SUITES, GROUPS, LONG, read, verify

NAMES = ("Original 20,955", "5 × 20,000", "Global 100k", "Global 1M")


def counts(run):
    if run["suite"] == "matched":
        return run["agreement"]
    return {k: v["agreement"] for k, v in (run["audit"] | run["long_phrases"]).items()}


def hit(a):
    return f'{a["common_hits"]}/{a["baseline_hits"]}'


def lists(a):
    return f'{a["identical_lists"]}/{a["queries"]}'


def figure(new, old):
    """The main comparison uses exactly the same four groups, including the RSS samples."""
    parts = ['<svg viewBox="0 0 1100 580" width="1100" height="580" xmlns="http://www.w3.org/2000/svg" role="img" aria-labelledby="label desc">',
             '<title id="label">One million Common Crawl pages</title>',
             '<desc id="desc">Ordinary and phrase hits shared with positional search, total published bytes per page, reader memory and ordinary search speed.</desc>']
    navy = "#14273b"
    teal = "#087d70"
    blue = "#5169b2"
    ink = "#465569"

    def rect(x,y,w,h,color,r=4):
        parts.append(f'<rect x="{x}" y="{y}" width="{w:.2f}" height="{h}" rx="{r}" fill="{color}"/>')

    def label(x,y,text,size=18,color=navy,bold=400,anchor="start"):
        parts.append(f'<text x="{x}" y="{y}" text-anchor="{anchor}" font-family="DejaVu Sans, sans-serif" font-size="{size}" fill="{color}" font-weight="{bold}">{escape(str(text))}</text>')

    rect(0,0,1100,580,"#f0f4f8",18)
    label(32,43,"SIFT   /   One million Common Crawl pages",27,navy,700)
    for x, name, color in [(777,"0.21a",blue),(925,"0.22a",teal)]:
        rect(x,25,20,20,color)
        label(x+30,42,name,19,navy,700)
    for i,group in enumerate(("ordinary","phrases")):
        x = 26+531*i
        rect(x,69,517,173,"#ffffff",12)
        label(x+20,102,("Ordinary hit overlap","Phrase hit overlap")[i],21,navy,700)
        for j,r in enumerate((old,new)):
            a = r["audit"][group]["agreement"]
            y=123+54*j
            color=(blue,teal)[j]
            rect(x+20,y,281,24,"#e8edf3")
            rect(x+20,y,281*a["fraction"],24,color)
            label(x+314,y+19,f'{a["fraction"]:.2%}',18,color,700)
            label(x+495,y+19,hit(a),17,ink,400,"end")
    for i, (name, unit, field) in enumerate((
        ("Published store","bytes per page",lambda d:d["published_bytes_per_page"]),
        ("Reader peak","MiB across original probes",lambda d:d["sizes"]["current"]["reader_peak_kib"]/1024),
        ("Ordinary queries","requests/s over loopback",lambda d:d["sizes"]["current"]["loopback_http"]["requests_per_second"]))):
        x=26+354*i
        rect(x,257,340,222,"#ffffff",12)
        label(x+18,294,name,21,navy,700)
        label(x+18,320,unit,16,ink)
        scale=max(field(old),field(new))
        for j,r in enumerate((old,new)):
            y = 349+61*j
            color=(blue,teal)[j]
            rect(x+18,y,198,23,"#e8edf3")
            rect(x+18,y,198*field(r)/scale,23,color)
            label(x+322,y+19,f'{field(r):,.1f}',19,color,700,"end")
    label(32,517,"Reference hits in the top ten for 64 ordinary queries and 16 sampled phrases. Each panel has its own scale.",17,ink)
    label(32,550,"Both readers used the same pages and probes. Timing includes HTTP and JSON. Runs used separate hosts.",17,ink)
    parts.append("</svg>")
    (DOCS / "snapshot22.svg").write_text("\n".join(parts)+"\n", encoding="utf-8")


def tables(runs):
    pairs = list(zip(NAMES,runs,strict=True))
    out = ["| Collection | Published B/page | Peak B/page | Ordinary lists | Strict lists | Term hits | Phrase hits |",
           "|---|---:|---:|---:|---:|---:|---:|"]
    for name,r in pairs:
        a = counts(r)
        out.append(f'| {name} | {r["published_bytes_per_page"]:,.2f} | {r["peak_bytes_per_page"]:,.2f} | '
                   f'{lists(a["ordinary"])} | {lists(a["strict"])} | {hit(a["terms"])} | {hit(a["phrases"])} |')
    yield "\n".join(out)
    out = ["| Collection | Ordinary | Strict | Terms | Phrases | 4 words | 8 words | 12 words |",
           "|---|---:|---:|---:|---:|---:|---:|---:|"]
    for name,r in pairs:
        a = counts(r)
        out.append("| " + name + " | " + " | ".join(f"{lists(a[k])} · {hit(a[k])}" for k in GROUPS+LONG) + " |")
    yield "\n".join(out)
    rows = [(f"Holdout {i+1}",s) for i,s in enumerate(runs[1]["shards"])]
    rows = [pairs[0],*rows,*pairs[2:]]
    out = ["| Collection | Positional B/page | Exact B/page | Peak B/page | Worst batch B/page | Shared ranges | Reader MiB | Import MiB |",
           "|---|---:|---:|---:|---:|---:|---:|---:|"]
    for name,r in rows:
        a = r["sizes"]["current"]
        reader = a["reader"]
        out.append(f'| {name} | {r["sizes"]["full"]["directory_bytes"]/r["target"]:,.2f} | '
                   f'{r["published_bytes_per_page"]:,.2f} | {r["peak_bytes_per_page"]:,.2f} | '
                   f'{r["max_batch_peak_bytes_per_page"]:,.2f} | {reader["grammar_segments"]}/{reader["segments"]} | '
                   f'{a["peak_with_long_kib"]/1024:,.1f} | {r["import_peak_kib"]/1024:,.1f} |')
    yield "\n".join(out)
    out = ["| Collection | Positional req/s | Exact req/s | Exact p50 ms | Exact p95 ms | Exact p99 ms | Searches during updates | Edit visible ms |",
           "|---|---:|---:|---:|---:|---:|---:|---:|"]
    for name,r in rows:
        a = r["sizes"]["current"]["loopback_http"]
        old = r["sizes"]["full"]["loopback_http"]
        out.append(f'| {name} | {old["requests_per_second"]:,.1f} | {a["requests_per_second"]:,.1f} | '
                   f'{a["p50_ms"]:.2f} | {a["p95_ms"]:.2f} | {a["p99_ms"]:.2f} | '
                   f'{r["updates"]["continuity"]} | {r["updates"]["edit_visible_s"]*1000:.1f} |')
    yield "\n".join(out)


if __name__ == "__main__":
    result = verify()
    runs = [read(k) for k in SUITES]
    figure(runs[-1],read("global-million","0.21a"))
    (DOCS / "gates-0.22a.json").write_text(json.dumps(result,indent=2)+"\n")
    for table in tables(runs):
        print(table, end="\n\n")
