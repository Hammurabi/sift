"""Sequential, disjoint Common Crawl holdout for SIFT 0.20a.

Run after evaluate19.py --phase audit, using its same --workspace. Select five
20,000-document stores before drawing any probes. Every timed comparison and
top ten is local to one store. Agreement with a full positional reader measures
retrieval changes, not relevance. Only hashes, counts and measurements leave CI.
"""
import argparse
from collections import Counter
from contextlib import ExitStack
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
import gzip
from hashlib import sha256
import http.client
import json
import os
from pathlib import Path
import re
from statistics import median
import sys
from tempfile import TemporaryDirectory
import time
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parent))
from evaluate19 import (EXPANDED, PREVIOUS, call, database, monitor, rankings, ready,
                        require, sampled_queries, serve, storage, swap, update)
from live17 import PROBES, overlap
from peaks19 import audit_peaks
from web import OBJECT

CRAWL = OBJECT.split("/segments/")[0]
MANIFEST = CRAWL + "/wet.paths.gz"
PATH = re.compile(re.escape(CRAWL) + r"/segments/\d+\.\d+/wet/"
                  r"CC-MAIN-\d{14}-\d{14}-\d{5}\.warc\.wet\.gz")
PAGES, SHARDS = 20_000, 5
FLAGS = ("--balanced", "--snapshot-swap")
EPOCH = 946684800
WET = ("--format", "wet", "--tier", "auto")


def download(path, target):
    """Retry entire gzip streams. No partial stream ever reaches an importer."""
    require(path == MANIFEST or PATH.fullmatch(path), "unexpected archive path")
    for attempt in range(4):
        delay = 15 * (2 ** attempt)
        target.seek(0)
        target.truncate()
        digest = sha256()
        conn = http.client.HTTPSConnection("data.commoncrawl.org", timeout=120)
        try:
            conn.request("GET", "/" + path, headers={
                "User-Agent": "Sift-WET/1.0", "Accept-Encoding": "identity"})
            with conn.getresponse() as response:
                if response.status == 200:
                    with gzip.GzipFile(fileobj=response) as wet:
                        while block := wet.read(1024 * 1024):
                            digest.update(block)
                            target.write(block)
                    if response.length or not target.tell():
                        raise EOFError("short archive")
                    target.seek(0)
                    return digest.hexdigest()
                if response.status in (403, 404, 410):
                    raise FileNotFoundError("unavailable archive")
                require(response.status in (429, 500, 502, 503, 504),
                        f"archive HTTP {response.status}")
                if attempt == 3 and response.status >= 500:
                    raise ConnectionError("archive server unavailable")
                hint = response.getheader("Retry-After", "0")
                wait = int(hint) if hint.isdigit() else parsedate_to_datetime(hint).timestamp() - time.time()
                delay = max(delay, wait)
        except (http.client.HTTPException, EOFError, ConnectionError, TimeoutError,
                gzip.BadGzipFile, zlib.error):
            if attempt == 3:
                raise
        finally:
            conn.close()
        require(attempt < 3 and delay <= 180, "archive retry limit")
        print(f"Retrying archive in {delay:.0f} seconds", flush=True)
        time.sleep(delay)


def paths(manifest):
    pool = {line.decode("ascii").strip() for line in manifest}
    require(OBJECT in pool, "pinned object missing from crawl manifest")
    choices = [p for p in pool if PATH.fullmatch(p) and not p.endswith("-00739.warc.wet.gz")]
    require(len(choices) >= SHARDS, "insufficient WET paths")
    return sorted(choices, key=lambda p: sha256(("sift-020a/" + p).encode()).digest())


def records(stream):
    """Yield the original header and bytes of each bounded conversion."""
    while version := stream.readline(33):
        require(version.rstrip(b"\r\n") in (b"WARC/1.0", b"WARC/1.1"), "invalid WET boundary")
        header, length, conversion = bytearray(version), None, False
        while True:
            line = stream.readline(16384)
            require(line and len(header) < 65536, "truncated or excessive WET header")
            header.extend(line)
            if line in (b"\r\n", b"\n"):
                break
            key, sep, value = line.partition(b":")
            require(sep, "invalid WET header")
            if key.lower() == b"content-length":
                require(length is None and re.fullmatch(rb"\d{1,9}", value.strip()), "invalid length")
                length = int(value)
            if key.lower() == b"warc-type":
                conversion = value.strip().lower() == b"conversion"
        require(length is not None, "missing length")
        if conversion and 0 < length <= 512 * 1024:
            body = stream.read(length)
            require(len(body) == length, "short conversion")
            yield bytes(header), body
        else:
            stream.seek(length, 1)
        require(stream.read(4) == b"\r\n\r\n", "invalid record terminator")


def source(store):
    """The full positional control uses plaintext canonical URLs."""
    digest = sha256()
    rows = {}
    with database(store) as db:
        for i, url, body in db.execute("SELECT id,url,digest FROM docs ORDER BY id"):
            require(url.startswith(("https://", "http://")) and len(body) == 32, "invalid source row")
            digest.update(i.to_bytes(8, "little") + url.encode() + b"\0" + body)
            rows[i] = (url, body.hex())
    return rows, digest.hexdigest()


def select(previous, directory, archive, seen_urls, seen_bodies, stats):
    """Let SIFT itself canonicalize URLs and compute normalized body digests.

    A disposable selector carries file ordinals in its timestamp column. This
    side channel survives rejection, duplicate suppression and URL replacement.
    Both benchmark engines consume the unmodified original records. Verify their
    resulting identities against these exact URL and digest pairs after import.
    """
    marked = directory / "selector.wet"
    stamp = re.compile(rb"(?im)^warc-date:[^\r\n]*")
    positions = []
    with marked.open("wb") as out:
        for header, body in records(archive):
            date = datetime.fromtimestamp(EPOCH + len(positions), timezone.utc).isoformat()
            tagged, count = stamp.subn(b"WARC-Date: " + date.encode(), header)
            require(count == 1, "expected one WARC-Date")
            size = len(header) + len(body) + 4
            positions.append((archive.tell() - size + 4, size))
            out.write(tagged + body + b"\r\n\r\n")
    store = directory / "selector"
    report = call(previous, store, "--balanced", "--staged", "import", marked, *WET)
    require(report["records"] == len(positions) and report["stop"] == "complete", "short selector import")
    stats.update(conversions=len(positions), selected=0, excluded=0)
    with database(store) as db:
        prefixes = {}
        if db.execute("SELECT 1 FROM sqlite_schema WHERE name='url_prefixes'").fetchone():
            prefixes = dict(db.execute("SELECT id,prefix FROM url_prefixes"))
        for ts, url, digest in db.execute("SELECT timestamp,url,digest FROM docs ORDER BY timestamp"):
            if url.startswith("@"):
                code, path = url[1:].split("/", 1)
                url = prefixes[int(code)] + path
            if url in seen_urls or digest.hex() in seen_bodies:
                stats["excluded"] += 1
                continue
            seen_urls.add(url)
            seen_bodies.add(digest.hex())
            offset = ts - EPOCH
            require(0 <= offset < len(positions), "invalid selector ordinal")
            start, size = positions[offset]
            archive.seek(start)
            raw = archive.read(size)
            require(len(raw) == size, "short selected record")
            stats["selected"] += 1
            yield raw, (url, digest.hex())


def prepare(root, previous, pinned, result, save):
    seen_urls = {url for url, _ in pinned.values()}
    seen_bodies = {body for _, body in pinned.values()}
    n = len(pinned)
    require(n == len(seen_urls) == len(seen_bodies) == 20_955, "invalid pinned corpus")
    with (root / "manifest").open("w+b") as manifest:
        result["manifest_sha256"] = download(MANIFEST, manifest)
        pool = paths(manifest)
    folds = [[] for _ in range(SHARDS)]
    with ExitStack() as stack:
        files = [stack.enter_context((root / f"{i}.wet").open("xb")) for i in range(SHARDS)]
        i = 0
        for path in pool[:12]:
            stats = {"object": path}
            result["objects"].append(stats)
            with TemporaryDirectory(dir=root) as staging:
                directory = Path(staging)
                with (directory / "archive").open("w+b") as archive:
                    try:
                        stats["uncompressed_sha256"] = download(path, archive)
                    except (FileNotFoundError, ConnectionError, TimeoutError, EOFError,
                            gzip.BadGzipFile, zlib.error, http.client.HTTPException) as exc:
                        stats["unavailable"] = type(exc).__name__
                        save()
                        continue
                    for raw, pair in select(previous, directory, archive, seen_urls, seen_bodies, stats):
                        files[i].write(raw)
                        folds[i].append(pair)
                        if len(folds[i]) == PAGES:
                            i += 1
                            if i == SHARDS:
                                break
            result["selected"] = len(seen_urls) - n
            print("HOLDOUT20 selected", result["selected"], flush=True)
            save()
            if i == SHARDS:
                break
    require(all(len(f) == PAGES for f in folds)
            and len(seen_urls) == len(seen_bodies) == n + 100_000, "incomplete holdout")
    return folds


def questions(path, salt):
    """Sample by document frequency in body prefixes after building both readers."""
    frequencies = Counter()
    words = re.compile(r"\b[^\W\d_]{5,24}\b")
    with path.open("rb") as stream:
        for _, body in records(stream):
            frequencies.update(set(words.findall(body[:1024].decode("utf-8", "ignore").lower())))
    minimum = max(10, PAGES // 500)
    pool = [q for q, n in frequencies.items() if n >= minimum and q not in PROBES]
    require(len(pool) >= 64, "insufficient independent terms")
    return sorted(pool, key=lambda q: sha256((salt + q).encode()).digest())[:64]


def quality(root, engines, docs, probes):
    groups = {"ordinary": probes, "strict": probes}
    audit, reference = {}, {}
    for name, (binary, flags) in engines.items():
        with serve(binary, root / name, flags) as get:
            if flags:
                ready(get, PAGES)
            for mode in ("ordinary", "strict", "terms", "phrases"):
                queries = groups[mode]
                snippets = [] if name == "full" and mode == "ordinary" else None
                hits, profile = rankings(get, queries, docs, strict=mode == "strict", snippets=snippets)
                if snippets is not None:
                    groups.update(sampled_queries(text for text, _, _ in snippets))
                    require(len(groups["terms"]) == 32 and len(groups["phrases"]) == 16,
                            "insufficient reference snippets")
                if name == "full":
                    reference[mode] = hits
                    audit[mode] = dict(full=profile,
                        query_sha256=sha256(json.dumps(queries).encode()).hexdigest())
                else:
                    require(profile["atlas_queries"] == len(queries), "candidate fallback")
                    agreement = overlap(reference[mode], hits)
                    require(agreement["baseline_hits"] > 0, "empty reference group")
                    agreement["nonempty_reference_lists"] = sum(map(bool, reference[mode]))
                    agreement["identical_nonempty_lists"] = sum(bool(a) and a == b
                        for a, b in zip(reference[mode], hits, strict=True))
                    audit[mode].update(current=profile, agreement=agreement)
    return audit


def timing(root, engines, probes):
    """Four interleaved rounds per store, preserving the same reader workload."""
    count = len(probes) * 10
    args = ("bench", "--iterations", str(count),
            *(a for query in probes for a in ("--query", query)))
    samples = {name: [] for name in engines}
    for i in range(4):
        for name in (engines if i % 2 == 0 else reversed(engines)):
            row = call(engines[name][0], root / name, *args)
            require(row["queries"] == probes and row["warmup"] == len(probes)
                    and row["iterations"] == count, "reader workload drift")
            if name == "current":
                require(row["atlas_queries"] == count, "timed candidate fallback")
            sample = {key: row[key] for key in ("queries_per_second", "p50_us", "p95_us",
                                                 "p99_us", "iterations", "results_returned")}
            samples[name].append(sample)
    return {name: {key: median(r[key] for r in rows) for key in rows[0]}
            for name, rows in samples.items()}


def trial(root, path, engines, expected, out, save):
    workspace = {}
    out.update(documents=PAGES, source_wet_bytes=path.stat().st_size, sizes={}, build_seconds={})
    for name, (binary, flags) in engines.items():
        store = root / name
        start = time.monotonic()
        extra = ("--ram-bootstrap",) if flags else ()
        with monitor(store) as peak:
            row = call(binary, store, *flags, *extra, "--staged", "import", path, *WET)
        require(row["indexed"] == row["submitted"] == row["records"] == PAGES
                and row["stop"] == "complete" and row["duplicate"] == row["updated"] == 0
                and not row["direct_pack"], "incomplete or altered shard ingest")
        with monitor(store) as packing:
            call(binary, store, "pack")
        out["build_seconds"][name] = time.monotonic() - start
        out["sizes"][name] = storage(store, PAGES, binary if flags else None)
        check = call(binary, store, "check")
        require(check["integrity"] == "ok", "integrity failure")
        if name == "full":
            docs, identity = source(store)
            require(list(docs.values()) == expected, "selected URL or body drift")
            out["expanded_sha256"] = identity
        else:
            require(check["draft_identity"] == identity and check["draft_documents"] == PAGES
                    and row["bootstrap"]["report"]["compiled_documents"] == PAGES,
                    "candidate identity drift")
            workspace.update(initial_import=peak, first_publication=peak, packing=packing)
            build = row["bootstrap"]
    save()
    probes = questions(path, identity)
    out["audit"] = quality(root, engines, docs, probes)
    out["timing"] = timing(root, engines, probes)
    save()
    with monitor(root / "current") as changes:
        edits = update(root, "current", engines["current"], PAGES)
    workspace["recrawl_and_removal"] = changes
    rebuilt = swap(root, engines["current"], PAGES - 1, probes, engines["full"][0], out["audit"])
    out["peaks"] = audit_peaks(dict(documents=PAGES, workspace=workspace,
        builds={"current": build}, updates={"current": edits}, swap=rebuilt))
    states = {k: edits[k] for k in ("serving", "pending_edit", "serving_edit", "after_edit",
                                     "serving_removal", "after_removal")}
    states.update(initial=out["sizes"]["current"], swapped=rebuilt["serving"], final=rebuilt["settled"])
    out["bytes_per_page"] = {k: m["directory_bytes_per_page"] for k, m in states.items()}
    out["publication"] = dict(visible_s=rebuilt["visible_s"], requests=rebuilt["samples"],
        maximum_reader_ms=rebuilt["maximum_reader_ms"], shared_bytes=rebuilt["shared_bytes"],
        overlap_floor_bytes=rebuilt["snapshot_overlap_lower_bound"],
        edit_s=edits["edit"]["seconds"], removal_s=edits["remove"]["seconds"])
    stages = out["peaks"]["stages"].values()
    out["peak_bytes_per_page"] = max(*out["bytes_per_page"].values(),
                                     *(stage["bytes_per_page"] for stage in stages))
    out["checks"] = dict(
        **out["peaks"]["checks"],
        total_at_most_650=all(m["directory_bytes"] <= 650 * m["rows"] for m in states.values()),
        peak_at_most_850=out["peak_bytes_per_page"] <= 850,
        below_1000=out["peak_bytes_per_page"] < 1000,
        **{mode + "_matches_full": a["agreement"]["identical_lists"] == a["agreement"]["queries"]
           for mode, a in out["audit"].items()})
    save()


def summarize(result):
    runs = result["shards"]
    n = sum(row["documents"] for row in runs)
    require(len(runs) == SHARDS and n == result["selected"] == 100_000, "partial trial")
    result["documents"] = n
    result["initial_bytes_per_page"] = sum(row["sizes"]["current"]["directory_bytes"]
                                           for row in runs) / n
    result["max_peak_bytes_per_page"] = max(row["peak_bytes_per_page"] for row in runs)
    result["checks"] = {key: all(row["checks"][key] for row in runs) for key in runs[0]["checks"]}
    result["agreement"] = {}
    for mode in runs[0]["audit"]:
        counts = Counter()
        for row in runs:
            counts.update({k: v for k, v in row["audit"][mode]["agreement"].items() if k != "fraction"})
        counts["fraction"] = counts["common_hits"] / counts["baseline_hits"]
        result["agreement"][mode] = dict(counts)
    result["complete"] = True
    result["merge_eligible"] = all(result["checks"].values())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("previous", type=Path)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    result = dict(complete=False, merge_eligible=False, revision=os.environ.get("GITHUB_SHA"),
                  baseline_revision=PREVIOUS, ram_mib=4096, selected=0, objects=[], shards=[],
                  query_scope="independent top tens per 20,000-page store",
                  sampling="64 hashed body prefix terms, 32 terms and 16 phrases from positional snippets",
                  measurement="logical store bytes plus sampled and writer publication peaks",
                  pinned_sha256=EXPANDED, manifest=MANIFEST)

    def save():
        tmp = args.output.with_suffix(".tmp")
        tmp.write_text(json.dumps(result, indent=2, allow_nan=False) + "\n")
        tmp.replace(args.output)

    save()
    candidate = args.candidate.resolve(strict=True)
    previous = args.previous.resolve(strict=True)
    engines = {"full": (previous, ()), "current": (candidate, FLAGS)}
    versions = {name: sha256(binary.read_bytes()).hexdigest() for name, (binary, _) in engines.items()}
    require(os.getenv("PREVIOUS", PREVIOUS) == PREVIOUS and versions["full"] != versions["current"],
            "unexpected comparison binaries")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    result.update(cpu=cpu, versions=versions)
    pinned, fingerprint = source(args.workspace.resolve() / "wet" / "full")
    require(fingerprint == EXPANDED, "missing or altered 00739 control")
    save()
    with TemporaryDirectory(dir=args.workspace) as temporary:
        root = Path(temporary).resolve()
        folds = prepare(root, previous, pinned, result, save)
        for i, expected in enumerate(folds):
            row = {"index": i}
            result["shards"].append(row)
            path = root / f"{i}.wet"
            with TemporaryDirectory(dir=root) as work:
                trial(Path(work), path, engines, expected, row, save)
            path.unlink()
            print("SHARD20", i, row["bytes_per_page"]["initial"], row["peak_bytes_per_page"],
                  row["checks"], flush=True)
    summarize(result)
    save()
    print("HOLDOUT20", result["documents"], result["initial_bytes_per_page"],
          result["max_peak_bytes_per_page"], result["checks"], flush=True)
    for mode, counts in result["agreement"].items():
        print("AGREEMENT20", mode, counts, flush=True)


if __name__ == "__main__":
    # A failed child command may contain private probes or an indexed URL.
    import subprocess
    try:
        main()
    except (subprocess.SubprocessError, http.client.HTTPException) as exc:
        raise SystemExit(f"Holdout interrupted ({type(exc).__name__})") from None
