"""One engine, one input, one fresh process. Python 3.12 on Linux."""
import argparse
import concurrent.futures
from contextlib import closing
import hashlib
import importlib
import json
import math
import os
from pathlib import Path
import random
import sqlite3
from statistics import mean, median
import subprocess
import sys
import tempfile
import threading
from time import monotonic, sleep
import zlib

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
SIFT = ("sift", "sift09", "sift10", "sift11", "impact", "exact", "balanced", "mapped", "direct", "uncached", "tokens", "discovery")
SERVERS = ("elastic", "meili", "typesense", "vespa")
NAMES = (*SIFT, *SERVERS, "lucene", "tantivy", "sqlite", "pisa")


def summary(values):
    data = sorted(values)
    def p(n):
        return round(1000 * data[math.ceil(n * len(data) / 100) - 1], 5)
    return dict(n=len(data), p50_ms=p(50), p95_ms=p(95), p99_ms=p(99))


def metrics(retrieved, labels):
    """Linear-gain nDCG, truncated reciprocal rank, and recall over judged positives."""
    if not labels:
        raise ValueError("no positive judgments")
    def dcg(scores):
        return sum(score / math.log2(i + 2) for i, score in enumerate(scores[:10]))
    gains = [labels.get(str(k), 0) for k in retrieved]
    best = dcg(sorted(labels.values(), reverse=True))
    return (dcg(gains)/best, next((1/i for i,g in enumerate(gains[:10],1) if g), 0),
            sum(g > 0 for g in gains[:100])/len(labels))


def ask(engine, words, k, n):
    hits = engine.query(words, k)
    if len(hits)>k or len(set(hits))!=len(hits) or any(type(i)!=int or not 1<=i<=n for i in hits):
        raise ValueError("duplicate or invalid external document IDs")
    return hits


def workload(engine, queries, n, repeats):
    # A new reader is open. Its files may still be in the operating system page cache.
    def run(indices, fetch=False):
        times, counts = [], []
        start = monotonic()
        for j in indices:
            t = monotonic()
            ids = ask(engine, queries[j]["words"], 10, n)
            if fetch and ids:
                engine.get(ids[0])
            times.append(monotonic()-t)
            counts.append(len(ids))
        elapsed = monotonic()-start
        return dict(**summary(times), qps=round(len(times)/elapsed,2),
                    hits=sum(counts), nonempty=sum(bool(c) for c in counts)), times

    order = list(range(len(queries)))
    first, _ = run(order)
    trials, timings = [], []
    for i in range(repeats):
        random.Random(423 + i).shuffle(order)
        values, times = run(order)
        trials.append(values)
        timings.extend(times)
    warm = dict(**summary(timings), qps=median(r["qps"] for r in trials),
                runs=[r["qps"] for r in trials], hits=trials[0]["hits"],
                nonempty=trials[0]["nonempty"])
    display, _ = run(order, fetch=True)
    scores = []
    for q in queries:
        if "relevant" in q:
            hits = ask(engine, q["words"], 100, n)
            scores.append(metrics(hits, q["relevant"]))
    quality = None
    if scores:
        if len(scores) != len(queries):
            raise ValueError("partial judgments")
        quality = dict(zip(("ndcg10","mrr10","recall100"), map(mean,zip(*scores))))
    return dict(first=first, warm=warm, display=display, quality=quality)


class PISADisplay:
    """Give the postings-only system an exact, separately priced display copy."""
    def __init__(self, base, root):
        self.base = base
        self.path = root / "fields.sqlite3"
        self.reader = None

    def __getattr__(self, attr):
        return getattr(self.base, attr)

    def build(self, path):
        self.base.build(path)
        with closing(sqlite3.connect(self.path)) as db, path.open("rb") as stream:
            db.execute("CREATE TABLE docs(id INTEGER PRIMARY KEY, data BLOB)")
            def rows():
                for line in stream:
                    key, content = line.rstrip(b"\n").split(b"\t", 1)
                    yield int(key), zlib.compress(content, level=3)
            db.executemany("INSERT INTO docs VALUES (?,?)", rows())
            db.commit()

    def cold_restart(self):
        self.base.cold_restart()
        self.reader = sqlite3.connect(self.path.as_uri()+"?mode=ro",uri=True)

    def storage(self):
        sizes = self.base.storage()
        sizes["fields_bytes"] = self.path.stat().st_size
        sizes["total_bytes"] += sizes["fields_bytes"]
        return sizes

    def get(self, key):
        raw, = self.reader.execute("SELECT data FROM docs WHERE id=?", (key,)).fetchone()
        return tuple(zlib.decompress(raw).decode().split("\t"))

    def close(self):
        if self.reader is not None:
            self.reader.close()
        self.base.close()


def proc_rss(pid):
    try:
        return int(Path("/proc", str(pid), "statm").read_text().split()[1])*os.sysconf("SC_PAGE_SIZE")
    except (OSError, IndexError, ValueError):
        return 0


def cgroup(container):
    if not container:
        return None
    pid = subprocess.check_output(["docker","inspect","-f","{{.State.Pid}}",container],
                                  text=True).strip()
    for line in Path("/proc",pid,"cgroup").read_text().splitlines():
        if line.startswith("0::/"):
            return Path("/sys/fs/cgroup") / line[4:]
    return None


class Resources:
    """Linux host I/O counters and sampled resident memory. No system cache drops."""
    def __init__(self, engine):
        self.container = getattr(engine,"container",None)
        self.group = cgroup(self.container)
        self.peak = 0
        self.done = threading.Event()
        self.thread = threading.Thread(target=self.sample,daemon=True)

    def bytes_written(self):
        try:
            if self.container and not self.group:
                return None
            # /proc/self/io aggregates reaped writers. Live Docker workers
            # are outside the process tree, add their block-device writes.
            count = int(Path("/proc/self/io").read_text().split("\nwrite_bytes: ")[1].split()[0])
            if self.group:
                count += sum(int(word[7:]) for word in (self.group/"io.stat").read_text().split()
                             if word.startswith("wbytes="))
            return count
        except (OSError, ValueError, IndexError):
            return None

    def rss(self):
        ids = {os.getpid()}
        if self.group:
            try:
                ids.update(map(int,(self.group / "cgroup.procs").read_text().split()))
            except OSError:
                return None
        elif self.container:
            return None
        for children in Path("/proc/self/task").glob("*/children"):
            try:
                ids.update(map(int, children.read_text().split()))
            except OSError:
                pass
        return sum(proc_rss(pid) for pid in ids)

    def sample(self):
        while not self.done.is_set():
            self.peak = max(self.peak, self.rss() or 0)
            self.done.wait(.15)

    def start(self):
        self.before = self.bytes_written()
        self.thread.start()

    def stop(self):
        self.done.set()
        self.thread.join()
        after = self.bytes_written()
        return dict(sampled_peak_rss=self.peak or None, host_output_bytes=(
            after-self.before if self.before is not None and after is not None and after>self.before else None))


def inspect_source(path, n):
    sample = {1,n,*random.Random(4432).sample(range(1,n+1),min(n,64))}
    checks = {}
    body_bytes = positions = pairs = count = 0
    sha = hashlib.sha256()
    with path.open("rb") as source:
        for line in source:
            sha.update(line)
            count += 1
            identity, url, title, body = line.rstrip(b"\n").split(b"\t")
            if int(identity)!=count or not body:
                raise ValueError("invalid fixture row")
            body_bytes += len(body)
            words = body.split()
            positions += len(words)
            pairs += len(set(words))
            if count in sample:
                checks[count] = (url.decode(),title.decode(),body.decode())
    if count!=n:
        raise ValueError("incomplete fixture")
    return checks, dict(body_bytes=body_bytes, tokens=positions, term_doc_pairs=pairs,
                        input_bytes=path.stat().st_size, docs_sha256=sha.hexdigest())


def verify_fields(engine, checks, sparse):
    same = 0
    for key, row in checks.items():
        url,title,text = engine.get(key)
        if url!=row[0] or title!=row[1] or not text or text not in row[2]:
            raise ValueError(f"stored field mismatch at {key}")
        same += text==row[2]
    if not sparse and same!=len(checks):
        raise ValueError("unexpected lossy field")
    return dict(tested=len(checks), exact=same)


def mixed(engine, fixture, delta, n, queries):
    if not getattr(engine,"supports_mixed",hasattr(engine,"append")):
        return None
    # Same additional records for every mutable engine. A disjoint first
    # word guarantees uniqueness even after Unicode normalization.
    with fixture.open(encoding="utf8") as source, delta.open("w",encoding="utf8") as target:
        for i in range(1,2049):
            words = next(source).rstrip("\n").split("\t")[3].split()
            body = " ".join(words[:128]).encode()[:1400].decode("utf8","ignore")
            target.write(f"{n+i}\thttps://bench.example/{n+i}\trecord\tzzappend{i} {body}\n")
    elapsed = []
    def ingest():
        start = monotonic()
        engine.append(delta)
        return monotonic()-start
    with concurrent.futures.ThreadPoolExecutor(1) as writer:
        job = writer.submit(ingest)
        start = monotonic()
        while not job.done():
            now = monotonic()
            ask(engine,queries[len(elapsed)%len(queries)]["words"],10,n+2048)
            elapsed.append(monotonic()-now)
        wall = monotonic()-start
        build_s = job.result()
    if engine.count()!=n+2048:
        raise RuntimeError("append count mismatch")
    return dict(**summary(elapsed), qps=round(len(elapsed)/wall,2), append_s=build_s,
                appended=2048) if elapsed else None


def bench(name, folder, root, repeats=3, updates=True):
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    source = folder/"docs.tsv"
    meta = json.loads((folder/"meta.json").read_bytes())
    queries = (folder/"queries.json").read_bytes()
    if hashlib.sha256(queries).hexdigest()!=meta["queries_sha256"]:
        raise ValueError("query hash mismatch")
    queries = json.loads(queries)
    n = meta["documents"]
    checks, raw = inspect_source(source,n)
    if raw["docs_sha256"]!=meta["docs_sha256"] or raw["body_bytes"]!=meta["body_bytes"]:
        raise ValueError("document hash mismatch")
    home = root/"data"
    home.mkdir()
    started = monotonic()
    if name in SIFT:
        engine = importlib.import_module("sift").Engine(home,cpu,name)
    else:
        engine = importlib.import_module(name).Engine(home,cpu)
    if name=="pisa":
        engine = PISADisplay(engine,home)
    init = monotonic()-started
    try:
        monitor = Resources(engine)
        monitor.start()
        start = monotonic()
        try:
            engine.build(source)
            build = monotonic()-start
        finally:
            monitor.done.set()
        os.sync()
        usage = monitor.stop()
        if engine.count()!=n:
            raise RuntimeError(f"document count {engine.count()} differs from {n}")
        start = monotonic()
        if hasattr(engine,"cold_restart"):
            engine.cold_restart()
        reopen = monotonic()-start
        if engine.count()!=n:
            raise RuntimeError("count mismatch after reopening")
        # Avoid warming any stored page with verification before search.
        scores = workload(engine,queries,n,repeats)
        fields = verify_fields(engine,checks,name in ("discovery","balanced","impact","exact"))
        sleep(.25)
        usage["idle_rss"] = Resources(engine).rss()
        sizes = engine.storage()
        if sizes["total_bytes"]<=0:
            raise ValueError("invalid file accounting")
        sizes["bytes_per_doc"] = sizes["total_bytes"]/n
        sizes["input_to_store"] = raw["input_bytes"]/sizes["total_bytes"]
        index = sizes.get("index_bytes")
        sizes["bits_per_token"] = (8*index/raw["tokens"]) if index else None
        sizes["bits_per_pair"] = (8*index/raw["term_doc_pairs"]) if index else None
        output = usage["host_output_bytes"]
        usage["write_to_input"] = output/raw["input_bytes"] if output else None
        report = dict(engine=name,version=engine.version,notes=engine.notes,
                      dataset=meta["dataset"], n=n, queries=len(queries),
                      queries_sha256=meta["queries_sha256"], cpu=cpu, raw=raw,
                      init_s=init, build_s=build, documents_s=n/build, reopen_s=reopen,
                      resources=usage, storage=sizes, check=fields, **scores)
        if meta["dataset"]=="web" and updates and n>=2048:
            try:
                report["mixed"] = mixed(engine,source,root/"append.tsv",n,queries)
            except Exception as error:
                print("APPEND FAILED", name, type(error).__name__, str(error)[:250], flush=True)
                report["mixed_error"] = type(error).__name__
        return report
    finally:
        engine.close()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("engine",choices=NAMES)
    p.add_argument("fixture",type=Path)
    p.add_argument("output",type=Path)
    p.add_argument("--repeats",type=int,default=3)
    p.add_argument("--no-updates",action="store_true")
    cfg = p.parse_args()
    if cfg.repeats<1:
        p.error("--repeats must be positive")
    print("START",cfg.engine,cfg.fixture.name,flush=True)
    cfg.output.mkdir(parents=True,exist_ok=True)
    with tempfile.TemporaryDirectory() as directory:
        result = bench(cfg.engine,cfg.fixture.resolve(),Path(directory),cfg.repeats,not cfg.no_updates)
    line = json.dumps(result,allow_nan=False,separators=(",",":"))
    (cfg.output/f"{result['dataset']}-{cfg.engine}.json").write_text(line+"\n", encoding="utf8")
    print("RESULT",line,flush=True)
    if result.get("mixed_error"):
        raise SystemExit(1)


if __name__=="__main__":
    main()
