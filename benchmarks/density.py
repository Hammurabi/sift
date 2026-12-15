"""Offline experiments on URL layout and byte-budgeted display retention.

python -I benchmarks/density.py
python -I benchmarks/density.py --input local.jsonl --documents 10000

No SIFT store is opened. SQLite URL-only stores live in memory. Inputs must
already have canonical HTTP(S) URLs. The optional local sample stays local.
The display experiment uses stdlib DEFLATE as a proxy and accounts for frame
bytes alone. The illustrative web projection is separate from both trials.
"""
import argparse
from collections import Counter
from contextlib import closing
import hashlib
import json
import math
from pathlib import Path
import random
import runpy
import sqlite3
import statistics
import time
from urllib.parse import urlsplit
import zlib


ROOT = Path(__file__).resolve().parents[1]
MIB = 1 << 20


def emit(label, **data):
    print(label, json.dumps(data, sort_keys=True, allow_nan=False), flush=True)


def local_rows(path):
    with path.open("rb") as source:
        line = 0
        while raw := source.readline(4 * MIB + 1):
            line += 1
            if len(raw) > 4 * MIB:
                raise ValueError(f"oversized JSON line {line}")
            if raw.strip():
                yield json.loads(raw)


def synthetic(n, entropy):
    rng = random.Random(1984)
    for i in range(n):
        slug = rng.randbytes(16).hex()
        if entropy:
            yield f"https://{slug}.example/{rng.randbytes(24).hex()}/{i}"
        else:
            host = f"https://site{i % 271}.example"
            section = ("news/world", "papers/physics", "docs/v3", "tech/معالجة")[i % 4]
            tail = ("?src=home&lang=ar", ".html", "?x=7&x=3", "/")[(i // 4) % 4]
            yield f"{host}/{section}/{2010 + i % 15}/{slug[:10]}-{i}{tail}"


def prefixes(url):
    # Exact byte slices. The scheme, percent escapes, path case, query order,
    # trailing slashes, non-ASCII text and fragment bytes must round-trip.
    start = url.index(b"://") + 3
    end = min((p for p in (url.find(b"?"), url.find(b"#")) if p >= 0), default=len(url))
    for _ in range(8):
        slash = url.find(b"/", start, end)
        if slash < 0:
            return
        start = slash + 1
        yield url[:start]


def integer(n):
    data = bytearray()
    while n >= 128:
        data.append(128 | (n & 127))
        n >>= 7
    data.append(n)
    return bytes(data)


def encode(urls):
    counts = Counter(p for url in urls for p in prefixes(url))
    ids, nodes, packed = {}, [], []
    for url in urls:
        parent = end = 0
        for prefix in prefixes(url):
            part = prefix[end:]
            if counts[prefix] < 3 or (len(part) - 2) * counts[prefix] < len(part) + 12:
                continue
            if prefix not in ids:
                nodes.append((parent, part))
                ids[prefix] = len(nodes)
            parent, end = ids[prefix], len(prefix)
        packed.append(integer(parent) + url[end:])
    return nodes, packed


def decode(blob, dictionary):
    key = 0
    for i, b in enumerate(blob[:5]):
        key |= (b & 127) << (7 * i)
        if b < 128:
            return dictionary[key] + blob[i+1:]
    raise ValueError("invalid URL prefix")


def fingerprint(url):
    return hashlib.blake2b(url, digest_size=8).digest()


def store_size(db):
    return db.execute("PRAGMA page_count").fetchone()[0] * 4096


def measure(urls, layout, probes):
    with closing(sqlite3.connect(":memory:")) as db:
        db.execute("PRAGMA page_size=4096")
        assert db.execute("PRAGMA page_size").fetchone()[0] == 4096
        dictionary = [b""]
        dictionary_bytes = 0
        packed = urls
        if layout == "hierarchy":
            nodes, packed = encode(urls)
            db.execute("CREATE TABLE dict(id INTEGER PRIMARY KEY, parent INTEGER, part BLOB)")
            db.executemany("INSERT INTO dict(parent,part) VALUES(?,?)", nodes)
            dictionary_bytes = store_size(db) - 4096  # exclude shared schema page
            for parent, part in db.execute("SELECT parent,part FROM dict ORDER BY id"):
                dictionary.append(dictionary[parent] + part)

        if layout == "raw_unique":
            db.execute("CREATE TABLE urls(id INTEGER PRIMARY KEY, url TEXT NOT NULL UNIQUE)")
            db.executemany("INSERT INTO urls(url) VALUES(?)", ((u.decode(),) for u in urls))

            def find(url):
                row = db.execute("SELECT id FROM urls WHERE url=?", (url.decode(),)).fetchone()
                return row[0] if row else None

        else:
            db.execute("CREATE TABLE urls(id INTEGER PRIMARY KEY, fp BLOB NOT NULL, payload BLOB NOT NULL)")
            db.execute("CREATE INDEX by_fp ON urls(fp)")
            db.executemany("INSERT INTO urls(fp,payload) VALUES(?,?)",
                           ((fingerprint(u), value) for u, value in zip(urls, packed)))

            def find(url):
                for idx, value in db.execute("SELECT id,payload FROM urls WHERE fp=?", (fingerprint(url),)):
                    if (decode(value, dictionary) if layout == "hierarchy" else value) == url:
                        return idx
                return None

        db.commit()
        if any(find(url) != idx for idx, url in enumerate(urls, 1)):
            raise AssertionError("round-trip lookup mismatch")
        total = store_size(db)
        # Force a false positive into a real bucket. The first row is a
        # decoy, the correct row must still be found, and a miss must stay a miss.
        if layout != "raw_unique":
            decoy = b"https://probe.invalid/"
            while decoy in urls:
                decoy += b"x"
            db.execute("UPDATE urls SET fp=? WHERE id=1", (fingerprint(decoy),))
            if find(decoy) is not None:
                raise AssertionError("fingerprint-only lookup accepted a foreign URL")
            if len(urls) > 1:
                db.execute("UPDATE urls SET fp=? WHERE id=1", (fingerprint(urls[1]),))
                if find(urls[1]) != 2:
                    raise AssertionError("collision hid another URL")
            db.rollback()

        times = []
        for _ in range(3):
            start = time.perf_counter_ns()
            answers = [find(url) for url, _ in probes]
            times.append((time.perf_counter_ns() - start) / len(probes) / 1000)
            if answers != [value for _, value in probes]:
                raise AssertionError("mixed lookup mismatch")
        return dict(layout=layout, sqlite_bytes=total, bytes_per_url=round(total / len(urls), 2),
                    lookup_us=round(statistics.median(times), 3), dictionary_bytes=dictionary_bytes,
                    dictionary_entries=len(dictionary)-1, expanded_prefix_bytes=sum(map(len, dictionary)),
                    forced_collision_checked=layout != "raw_unique")


def compare_urls(sample, urls):
    assert urls and len(set(urls)) == len(urls)
    rng = random.Random(97)
    seen = set(urls)
    probes = []
    for i in range(min(5000, len(urls))):
        idx = rng.randrange(len(urls))
        url = urls[idx]
        if i % 5 == 4:
            while url in seen:
                url += b"x"
            probes.append((url, None))
        else:
            probes.append((url, idx+1))
    layouts = [measure(urls, mode, probes) for mode in ("raw_unique", "raw_hash", "hierarchy")]
    best = min(layouts, key=lambda r: r["sqlite_bytes"])
    emit("URL_LAYOUT", sample=sample, documents=len(urls), layouts=layouts, selected=best["layout"],
         savings_pct=round(100 * (1 - best["sqlite_bytes"] / layouts[0]["sqlite_bytes"]), 2),
         selected_bytes=best["sqlite_bytes"], probes_per_round=len(probes), lookup_rounds=3)
    return best


def allocate(plans, budget, rank_by_gain=True):
    # Each page starts with its minimum representation. The upper concave
    # envelope removes dominated choices and gives diminishing marginal gain.
    # Greedy allocation is a heuristic for indivisible upgrades.
    chosen = {}
    upgrades = []
    used = 0
    for idx, plan in enumerate(plans):
        hull = []
        for b, utility, label in sorted(plan, key=lambda p: (p[0], -p[1])):
            if hull and (b == hull[-1][0] or utility <= hull[-1][1]):
                continue
            while len(hull) > 1:
                x, u, _ = hull[-2]
                y, v, _ = hull[-1]
                if (v-u)*(b-y) > (utility-v)*(y-x):
                    break
                hull.pop()
            hull.append((b, utility, label))
        chosen[idx] = hull[0]
        used += hull[0][0]
        for low, high in zip(hull, hull[1:]):
            gain = (high[1] - low[1]) / (high[0] - low[0])
            upgrades.append((-gain if rank_by_gain else 0, idx, low, high))
    if used > budget:
        return dict(feasible=False, minimum_bytes=used, budget=budget)
    for _, idx, low, high in sorted(upgrades):
        if chosen[idx] == low and used + high[0] - low[0] <= budget:
            chosen[idx] = high
            used += high[0] - low[0]
    assert used == sum(row[0] for row in chosen.values()) <= budget
    assert len(chosen) == len(plans)
    return dict(feasible=True, budget=budget, used_bytes=used, documents=len(chosen),
                tiers=dict(Counter(row[2] for row in chosen.values())),
                utility_proxy=round(sum(row[1] for row in chosen.values()), 4))


def display_plan(body, quality):
    payload = body.encode()
    plan = []
    previous = 0
    for label, limit in (("compact", 240), ("passage", 1536), ("full", len(payload))):
        n = min(limit, len(payload))
        if n == previous:
            continue
        previous = n
        part = payload[:n].decode(errors="ignore").encode()
        frame_bytes = 1 + min(len(part), len(zlib.compress(part, 1)))
        value = (0.1 + quality) * math.sqrt(len(part) / len(payload))
        plan.append((frame_bytes, value, "full" if n == len(payload) else label))
    return plan


def web_projection(qualities, target, disk):
    # Exact operating budget before page rounding. No guessed benefit from
    # URL experiments is credited to the independent measured web sample.
    rows = json.loads((ROOT / "docs/measurements-0.8.json").read_text())["larger_replay"]["measurements"]
    web = next(r for r in rows if r["tag"] == "SCALE packed" and r["documents"] == 20955)
    pool = disk * 70 * 94 // 10000
    index_bytes = math.ceil(web["index_bytes"] * target / web["documents"])
    expected = math.ceil(web["used_bytes"] * target / web["documents"])
    # Counterfactual coverage tradeoff. The low tiers are deliberately
    # labelled as partial, never counted as fully indexed web pages.
    plans = [[(500, 0.25*w, "partial_500"), (1200, 0.55*w, "partial_1200"),
              (4049, w, "full_4049")] for w in qualities]
    mix = allocate(plans, pool * len(plans) // target)
    if mix["feasible"]:
        mix["full_coverage_fraction"] = mix["tiers"].get("full_4049", 0) / len(plans)
    emit("WEB_PROJECTION", target_pages=target, disk_bytes=disk, usable_bytes=pool,
         max_bytes_per_page=round(pool / target, 3), index_only_bytes_at_sample_density=index_bytes,
         live_bytes_at_sample_density=expected, full_sample_density_fits=expected <= pool,
         hypothetical_partial_tiers_unmeasured=mix)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--documents", type=int, default=50_000)
    parser.add_argument("--input", type=Path, help="optional local JSONL containing canonical url, text and optional quality")
    parser.add_argument("--target-pages", type=int, default=1_500_000_000)
    parser.add_argument("--disk-bytes", type=int, default=2_000_000_000_000)
    args = parser.parse_args()
    if not 1 <= args.documents <= 250_000 or not 1 <= args.target_pages <= 10**12 or not 1 <= args.disk_bytes <= 2*10**12:
        parser.error("use 1..250000 records, positive page target up to 1 trillion and 1..2 TB in bytes")
    rows = (local_rows(args.input) if args.input else
            runpy.run_path(str(ROOT / "tools/benchmark.py"))["documents"](args.documents))
    urls, qualities, plans, seen = [], [], [], set()
    duplicates = 0
    for line, row in enumerate(rows, 1):
        url, body, quality = row["url"], row["text"], float(row.get("quality", 0.5))
        if not isinstance(url, str) or len(url.encode()) > 2048 or any(c.isspace() for c in url):
            parser.error(f"invalid URL on record {line}")
        parsed = urlsplit(url)
        if (parsed.scheme not in ("http", "https") or not parsed.hostname or "://" not in url
                or not isinstance(body, str) or not body or len(body.encode()) > 512*1024
                or not 0 <= quality <= 1):
            parser.error(f"expected HTTP URL, nonempty text up to 512 KiB and quality between zero and one on record {line}")
        encoded = url.encode()
        if encoded in seen:
            duplicates += 1
        else:
            seen.add(encoded)
            urls.append(encoded)
            qualities.append(0.1 + quality)
            plans.append(display_plan(body, quality))
        if line == args.documents:
            break
    if not urls:
        parser.error("no usable rows")
    sample = "local" if args.input else "benchmark"
    emit("DENSITY", sqlite=sqlite3.sqlite_version, sample=sample, documents=len(urls), duplicate_urls=duplicates)
    compare_urls(sample, urls)
    if not args.input:
        for name, entropy in (("varied", False), ("high_entropy", True)):
            best = compare_urls(name, [u.encode() for u in synthetic(args.documents, entropy)])
            if entropy and best["layout"] == "hierarchy":
                raise AssertionError("high-entropy fallback failed")

    floor = sum(min(item[0] for item in plan) for plan in plans)
    full = sum(plan[-1][0] for plan in plans)
    budget = (floor + full) // 2
    emit("DISPLAY_ONLY", codec="raw or zlib-1, one mode byte", all_full_bytes=full, floor_bytes=floor,
         by_input_order=allocate(plans, budget, False), by_marginal_value=allocate(plans, budget))
    web_projection(qualities, args.target_pages, args.disk_bytes)


if __name__ == "__main__":
    main()
