"""One global Common Crawl index with a positional control and a live update trial.

Use a private working directory. Every selected URL and normalized body digest
is disjoint from the 20,955 original and 100,000 previous holdout documents.
One unmodified 20,000-page WET batch at a time feeds both persistent stores.
Only the aggregate JSON may be published. A smaller run can be continued by
pointing the same binaries at the same workspace and raising --pages.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from hashlib import sha256
import gzip
import zlib
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import unseen20 as wet
from evaluate19 import (EXPANDED, PREVIOUS, RUNTIME, call, database, monitor,
                        rankings, require, sampled_queries, search)
from live17 import overlap
from web import OBJECT

BATCH = 20_000
FLAGS = wet.FLAGS
PRIOR = HERE.parent / "docs" / "unseen-0.20a.json"


def fold(digest, i, url, body):
    digest.update(i.to_bytes(8, "little") + url.encode() + b"\0" + bytes.fromhex(body))


def identity(pairs):
    digest = sha256()
    for i, (url, body) in enumerate(pairs, 1):
        fold(digest, i, url, body)
    return digest.hexdigest()


def exclusions(root, previous):
    """Regenerate, fingerprint and exclude the exact two older populations."""
    old = json.loads(PRIOR.read_text(encoding="utf-8"))
    require(old["complete"] and old["documents"] == 100_000, "missing previous control")
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        tmp = Path(tmp)
        with (tmp / "original.wet").open("w+b") as f:
            wet.download(OBJECT, f)
        call(previous, tmp / "original", "--staged", "import", tmp / "original.wet", *wet.WET)
        docs, fingerprint = wet.source(tmp / "original")
        require(fingerprint == EXPANDED and len(docs) == 20_955, "original digest mismatch")
    urls, bodies = map(set, zip(*docs.values()))
    selected = []
    for row in old["objects"]:
        if not row.get("selected"):
            continue
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            tmp = Path(tmp)
            with (tmp / "older").open("w+b") as archive:
                require(wet.download(row["object"], archive) == row["uncompressed_sha256"],
                        "older WET changed")
                for i, (_, pair) in enumerate(wet.select(previous, tmp, archive, urls, bodies, {}), 1):
                    selected.append(pair)
                    if i == row["selected"]:
                        break
    require(len(urls) == len(bodies) == 120_955 and len(selected) == 100_000,
            "prior populations incomplete")
    for j, store in enumerate(old["shards"]):
        require(identity(selected[BATCH*j:BATCH*(j+1)]) == store["expanded_sha256"],
                "older holdout digest mismatch")
    return urls, bodies, {OBJECT, *(s["object"] for s in old["objects"])}


def objects(stream, denied):
    choices = set(wet.paths(stream)).difference(denied)
    return sorted(choices, key=lambda x: sha256(("sift-021a-global/" + x).encode()).digest())


def choose(root, previous, path, urls, bodies, target, info):
    """Take a bounded prefix. Do not retain excluded text, URL lists or probes."""
    pairs = []
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        tmp = Path(tmp)
        with (tmp / "archive").open("w+b") as f:
            try:
                info["uncompressed_sha256"] = wet.download(path, f)
            except (FileNotFoundError, ConnectionError, EOFError, http.client.HTTPException,
                    TimeoutError, gzip.BadGzipFile, zlib.error) as exc:
                info["unavailable"] = type(exc).__name__
                return []
            with target.open("wb") as out:
                for raw, pair in wet.select(previous, tmp, f, urls, bodies, info):
                    pairs.append(pair)
                    out.write(raw)
                    if len(pairs) == BATCH:
                        break
    if len(pairs) < BATCH:
        for url, digest in pairs:
            urls.remove(url)
            bodies.remove(digest)
        info["too_short"] = len(pairs)
        info["selected"] = 0
        return []
    info.update(source_bytes=target.stat().st_size, selection_sha256=identity(pairs))
    return pairs


def rows(db, after=0):
    for i, url, digest in db.execute("SELECT id,url,digest FROM docs WHERE id>? ORDER BY id", (after,)):
        require(url.startswith(("https://", "http://")) and len(digest) == 32, "invalid document")
        yield i, url, digest.hex()


def check_rows(db, after, pairs):
    actual = list(rows(db, after))
    require(len(actual) == BATCH and all(item == (i, *pair)
            for i, (item, pair) in enumerate(zip(actual, pairs, strict=True), after+1)),
            "positional import altered the selected rows")


def resume(root, result, urls, bodies, candidate):
    """Only resume at a certified pair of store boundaries. No destructive repair."""
    batches = [item for item in result["objects"] if item.get("indexed")]
    n = len(batches)*BATCH
    digest = sha256()
    if not n:
        require(not (root / "current").exists() and not (root / "full").exists(),
                "unexpected data, use a fresh workspace")
    else:
        with database(root / "full") as db:
            for i, url, body in rows(db):
                require(url not in urls and body not in bodies, "resume duplicate")
                urls.add(url)
                bodies.add(body)
                fold(digest, i, url, body)
        require(len(urls) == len(bodies) == 120_955+n and
                digest.hexdigest() == batches[-1]["expanded_sha256"], "positional prefix mismatch")
        check = call(candidate, root / "current", "check")
        require(check["integrity"] == "ok" and check["draft_documents"] == n
                and check["draft_identity"] == digest.hexdigest(), "candidate prefix mismatch")
    return n, digest


def directory(store):
    files = [p.stat() for p in store.rglob("*") if p.is_file()]
    return dict(directory_bytes=sum(s.st_size for s in files),
                allocated_bytes=sum(s.st_blocks*512 for s in files), files=len(files))


def import_pair(root, engines, wet_file, pairs, n, info):
    def ingest(name):
        binary = engines[name]
        store = root / name
        start = time.monotonic()
        extra = ("--publish-pages", str(BATCH)) if name == "current" else ()
        flags = FLAGS if name == "current" else ()
        row = call(binary, store, *flags, "--staged", "import", wet_file, *wet.WET, *extra)
        require(row["stop"] == "complete" and row["indexed"] == row["records"] ==
                row["submitted"] == BATCH and row["updated"] == row["duplicate"] == 0,
                "incomplete global batch")
        report = {"indexed": row["indexed"]}
        if name == "full":
            call(binary, store, "pack")
            with database(store) as db:
                check_rows(db, n, pairs)
        else:
            report.update(publications=row["publications"], writer_peak_bytes=row["publication_peak_bytes"])
            require(report["publications"] > 0 and report["writer_peak_bytes"] > 0,
                    "no committed publication")
            require(call(binary, store, "stats")["documents"] == n+BATCH, "incomplete snapshot")
        report.update(seconds=time.monotonic()-start, **directory(store))
        return report

    with monitor(root / "current", .025) as sampled, ThreadPoolExecutor(2) as pool:
        jobs = {name: pool.submit(ingest, name) for name in engines}
        for name, job in jobs.items():
            info[name] = job.result()
    actual = info["current"]
    info["peak_bytes"] = max(actual["directory_bytes"], actual["writer_peak_bytes"],
                             sampled["sampled_peak_bytes"])
    info["monitor"] = sampled


def build(root, engines, result, save):
    urls, bodies, denied = exclusions(root, engines["full"])
    n, digest = resume(root, result, urls, bodies, engines["current"])
    with (root / "manifest").open("w+b") as stream:
        manifest = wet.download(wet.MANIFEST, stream)
        pool = objects(stream, denied)
    require(manifest == result.setdefault("manifest_sha256", manifest), "changed WET manifest")
    require([s["object"] for s in result["objects"]] == pool[:len(result["objects"])],
            "object selection drift")
    for path in pool[len(result["objects"]):100]:
        if n == result["target"]:
            break
        require(shutil.disk_usage(root).free > (2 << 30), "insufficient benchmark workspace")
        info = {"object": path}
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            f = Path(tmp) / "batch.wet"
            pairs = choose(root, engines["full"], path, urls, bodies, f, info)
            if pairs:
                import_pair(root, engines, f, pairs, n, info)
                for url, body in pairs:
                    n += 1
                    fold(digest, n, url, body)
                # Derive a private probe pool only after both writers have consumed this input.
                # Keep the words in the private workspace, never the CI artifact.
                batch_terms = json.dumps(wet.questions(f, info["selection_sha256"])).encode()
                (root / f"pool-{n}.json").write_bytes(batch_terms)
                info.update(indexed=n, expanded_sha256=digest.hexdigest(),
                            pool_sha256=sha256(batch_terms).hexdigest())
        result["objects"].append(info)
        result["ingested"] = n
        save()
        print("GLOBAL21 ingested", n, "pages", flush=True)
    require(n == result["target"] and len(urls) == len(bodies) == n+120_955, "incomplete corpus")
    return digest.hexdigest()


def questions(root, result):
    """Choose globally after both stores are complete, from every input batch."""
    pool = set()
    for obj in result["objects"]:
        if n := obj.get("indexed"):
            raw = (root / f"pool-{n}.json").read_bytes()
            require(sha256(raw).hexdigest() == obj["pool_sha256"], "changed query pool")
            pool.update(json.loads(raw))
    require(len(pool) >= 64, "insufficient global probe terms")
    return sorted(pool, key=lambda w: sha256((result["expanded_sha256"]+w).encode()).digest())[:64]


class Lookup:
    """Verify returned IDs against the positional index without a second copy in RAM."""
    def __init__(self, db):
        self.db = db

    def get(self, i):
        row = self.db.execute("SELECT url,digest FROM docs WHERE id=?", (i,)).fetchone()
        return (row[0], row[1].hex()) if row else None


@contextmanager
def serve(binary, store, snapshot, *, reader_env=None):
    port = RUNTIME["free_port"]()
    host = RUNTIME["HOST"]
    args = [binary, "--dir", store, "--ram-mib", "4096", *(FLAGS if snapshot else ()),
            "serve", "--query-cache-mib", "0", "--bind", f"{host}:{port}"]
    p = subprocess.Popen(args, env=RUNTIME["ENV"] if reader_env is None else reader_env)

    def get(path="/api/stats"):
        conn = http.client.HTTPConnection(host, port, timeout=360)
        try:
            conn.request("GET", path)
            response = conn.getresponse()
            body = response.read()
            require(response.status == 200, "HTTP reader failure")
            return json.loads(body)
        finally:
            conn.close()

    try:
        until = time.monotonic() + 360
        while p.poll() is None and time.monotonic() < until:
            try:
                if get("/health")["ok"]:
                    break
            except ConnectionRefusedError:
                time.sleep(.1)
        else:
            raise RuntimeError("global reader failed to start")
        yield get, p
    finally:
        if p.poll() is None:
            p.kill()
        p.wait(timeout=15)


def ready(get, count):
    def synced(stats):
        atlas, reader = stats["atlas"], stats.get("atlas_reader") or {}
        return (not atlas["pending_ranges"] and reader.get("documents") == count and
                reader.get("publication") == atlas["publication"] > 0)
    return RUNTIME["wait_until"](get, synced, "global publication", seconds=360)


def http_timing(get, probes, snapshot):
    """Ordinary pass already warmed this reader. Time two opposite-order passes.

    One connection and JSON decode per request. Include loopback and connection
    setup time. Only compare with this same method on the same global workload.
    """
    ns = []
    for query in (*probes, *reversed(probes)):
        start = time.perf_counter_ns()
        page = search(get, query)
        ns.append(time.perf_counter_ns()-start)
        require(not snapshot or page["engine"] == "atlas-balanced", "global timing fallback")
    ns.sort()
    percentiles = {f"p{p}_ms": ns[(p*len(ns)+99)//100-1]/1e6 for p in (50, 95, 99)}
    return dict(warmup=len(probes), requests=len(ns), requests_per_second=1e9*len(ns)/sum(ns),
                maximum_ms=max(ns)/1e6, **percentiles)


def audit(root, engines, result, save):
    n = result["target"]
    for name in ("full", "current"):
        check = json.loads(subprocess.check_output([engines[name], "--dir", root / name,
            "--ram-mib", "4096", "check"], timeout=1800, env=RUNTIME["ENV"]))
        require(check["integrity"] == "ok", "integrity failure")
        if name == "current":
            require(check["draft_documents"] == n and check["draft_identity"] == result["expanded_sha256"],
                    "global candidate ID, URL or body mismatch")
    result["verified"] = n
    result["sizes"] = {name: directory(root / name) for name in engines}
    result["published_bytes_per_page"] = result["sizes"]["current"]["directory_bytes"]/n
    result["bootstrap_peak_bytes_per_page"] = max(x["peak_bytes"] for x in result["objects"]
                                                  if x.get("indexed"))/n
    save()
    with database(root / "full") as db:
        source = Lookup(db)
        probes = questions(root, result)
        groups = {"ordinary": probes, "strict": probes}
        audit, reference = {}, {}
        for name in ("full", "current"):
            with serve(engines[name], root / name, name == "current") as (get, process):
                if name == "current":
                    ready(get, n)
                for mode in ("ordinary", "strict", "terms", "phrases"):
                    queries = groups[mode]
                    snippets = [] if name == "full" and mode == "ordinary" else None
                    hits, profile = rankings(get, queries, source, strict=mode == "strict", snippets=snippets)
                    if mode == "ordinary":
                        result["sizes"][name]["loopback_http"] = http_timing(get, probes, name == "current")
                    if snippets is not None:
                        groups.update(sampled_queries(text for text, _, _ in snippets))
                        require(len(groups["terms"]) == 32 and len(groups["phrases"]) == 16,
                                "incomplete global probes")
                    if name == "full":
                        reference[mode] = hits
                        audit[mode] = dict(full=profile,
                            query_sha256=sha256(json.dumps(queries).encode()).hexdigest())
                    else:
                        require(profile["atlas_queries"] == len(queries), "fallback during global probe")
                        audit[mode].update(current=profile, agreement=overlap(reference[mode], hits))
                peak = re.search(r"^VmHWM:\s+(\d+)", Path(f"/proc/{process.pid}/status").read_text(), re.M)
                result["sizes"][name]["reader_peak_kib"] = int(peak.group(1))
    result["audit"] = audit
    save()
    return probes


def updates(root, candidate, probes, n):
    """Keep the original appendable for continuation. Mutate a byte-for-byte copy."""
    with database(root / "full") as db:
        url, ts = db.execute("SELECT url,timestamp FROM docs ORDER BY id DESC LIMIT 1").fetchone()
    marker = "zircolumina"
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        path = Path(tmp)
        store = path / "trial"
        require(shutil.disk_usage(root).free > directory(root / "current")["allocated_bytes"] + (1 << 30),
                "insufficient space for isolated update trial")
        shutil.copytree(root / "current", store)
        patch = path / "edit.jsonl"
        patch.write_text(json.dumps(dict(url=url, timestamp=ts+1, title="Iridescent morning",
            text="Luminous aurora and zircolumina light the northern sky.", quality=.9, lang="en")) + "\n")
        with serve(candidate, store, True) as (get, _):
            ready(get, n)
            require(not search(get, marker)["results"], "marker existed before edit")
            query = next(q for q in probes
                if (rows := search(get, q)["results"]) and all(item["url"] != url for item in rows))
            with monitor(store, .01) as observed, ThreadPoolExecutor(1) as pool:
                report = dict(continuity=0, maximum_search_ms=0, peak_bytes=0)
                for stage in ("edit", "remove", "compact"):
                    if stage == "edit":
                        edit = call(candidate, store, *FLAGS, "import", patch, "--tier", "auto")
                        require(edit["updated"] == 1, "failed recrawl")
                    if stage == "remove":
                        require(call(candidate, store, "remove", url)["removed"], "failed removal")
                        require(not search(get, marker)["results"], "withdrawal not masked")
                    extra = ("--compact-atlas",) if stage == "compact" else ()
                    start = time.monotonic()
                    job = pool.submit(call, candidate, store, "--snapshot-timeout", "300", *extra,
                                      "atlas", "refresh")
                    while True:
                        t = time.monotonic()
                        page = search(get, query)
                        require(page["engine"] == "atlas-balanced" and page["results"],
                                "search interrupted during refresh")
                        report["continuity"] += 1
                        report["maximum_search_ms"] = max(report["maximum_search_ms"], (time.monotonic()-t)*1000)
                        if job.done():
                            break
                        time.sleep(.025)
                    row = job.result()
                    ready(get, n if stage == "edit" else n-1)
                    report[stage + "_visible_s"] = time.monotonic()-start
                    report["peak_bytes"] = max(report["peak_bytes"], row["publication_peak_bytes"])
                    require([item["url"] for item in search(get, marker)["results"]] ==
                            ([url] if stage == "edit" else []), "incorrect replacement or removal")
                    if stage == "compact":
                        require(row["compacted_buckets"] > 0, "missing replacement")
                        report["compacted_buckets"] = row["compacted_buckets"]
            report["observed"] = observed
            report["peak_bytes"] = max(report["peak_bytes"], observed["sampled_peak_bytes"])
            report["peak_bytes_per_page"] = report["peak_bytes"]/(n-1)
        check = call(candidate, store, "check")
        require(check["integrity"] == "ok" and check["draft_documents"] == n-1, "update check failed")
        return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("previous", type=Path)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--pages", type=int, choices=(100_000, 1_000_000), required=True)
    args = parser.parse_args()
    root = args.workspace.resolve()
    root.mkdir(parents=True, exist_ok=True)
    engines = {"full": args.previous.resolve(strict=True), "current": args.candidate.resolve(strict=True)}
    versions = {k: sha256(v.read_bytes()).hexdigest() for k,v in engines.items()}
    require(os.getenv("PREVIOUS", PREVIOUS) == PREVIOUS and versions["current"] != versions["full"],
            "invalid control or candidate")
    revision = os.environ.get("GITHUB_SHA")
    if args.output.exists():
        result = json.loads(args.output.read_text())
        require(versions == result["versions"] and revision == result["revision"] and
                result["target"] <= args.pages, "cannot change revisions or truncate on resume")
        for key in ("audit", "updates", "expanded_sha256", "sizes", "verified", "peak_bytes_per_page",
                    "published_bytes_per_page", "bootstrap_peak_bytes_per_page"):
            result.pop(key, None)
    else:
        result = dict(revision=revision, versions=versions, baseline_revision=PREVIOUS,
            objects=[], ingested=0, sampling="64 hashed body prefix terms, 32 terms and 16 phrases from positional snippets",
            scope="global top tens from a single store, update trial on its clone",
            prior_excluded=120_955, batch_pages=BATCH)
    result.update(target=args.pages, complete=False, merge_eligible=False)

    def save():
        tmp = args.output.with_suffix(".tmp")
        tmp.write_text(json.dumps(result, indent=2, allow_nan=False) + "\n")
        tmp.replace(args.output)

    save()
    result["expanded_sha256"] = build(root, engines, result, save)
    save()
    probes = audit(root, engines, result, save)
    result["updates"] = updates(root, engines["current"], probes, args.pages)
    result["peak_bytes_per_page"] = max(result["published_bytes_per_page"],
        result["bootstrap_peak_bytes_per_page"], result["updates"]["peak_bytes_per_page"])
    result["complete"] = True
    save()
    print("GLOBAL21 verified", result["verified"], result["published_bytes_per_page"],
          result["peak_bytes_per_page"], flush=True)


if __name__ == "__main__":
    try:
        main()
    except (subprocess.SubprocessError, http.client.HTTPException) as exc:
        raise SystemExit(f"Global benchmark interrupted ({type(exc).__name__})") from None
