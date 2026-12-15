"""Long warm-up and balanced measurement order on one Linux host."""
from contextlib import closing, ExitStack
from hashlib import sha256
from importlib import import_module
import json
import os
from pathlib import Path
import random
from statistics import median
import sys
from tempfile import TemporaryDirectory
from time import monotonic

sys.path.insert(0, str(Path(__file__).resolve().parent))
from run import ask, inspect_source, PISADisplay, SIFT, summary, verify_fields


def steady(folder):
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    meta = json.loads((folder / "meta.json").read_bytes())
    source = folder / "docs.tsv"
    n = meta["documents"]
    checks, raw = inspect_source(source, n)
    payload = (folder / "queries.json").read_bytes()
    if (meta["dataset"] != "web" or meta["docs_sha256"] != raw["docs_sha256"]
            or meta["queries_sha256"] != sha256(payload).hexdigest()):
        raise ValueError("fixture mismatch")
    queries = [q["words"] for q in json.loads(payload)]
    if len(queries) != 240:
        raise ValueError("expected 240 web probes")
    keys = ["pisa", "tantivy", "lucene", "discovery", "tokens", "sift", "sift09", "sift10", "balanced", "direct", "uncached", "mapped", "sqlite"]
    rng = random.Random(9185)
    with ExitStack() as stack:
        readers = {}
        for key in keys:
            print("BUILD", key, flush=True)
            home = Path(stack.enter_context(TemporaryDirectory()))
            if key in SIFT:
                engine = import_module("sift").Engine(home, cpu, key)
            else:
                engine = import_module(key).Engine(home, cpu)
            if key == "pisa":
                engine = PISADisplay(engine, home)
            stack.enter_context(closing(engine))
            engine.build(source)
            engine.cold_restart()
            if engine.count() != n:
                raise ValueError("document count mismatch")
            verify_fields(engine, checks, key in ("discovery", "balanced"))
            readers[key] = engine

        warm = queries * 42
        rng.shuffle(warm)
        for key in keys:
            for words in warm:
                ask(readers[key], words, 10, n)
            print("WARMED", key, len(warm), flush=True)
        runs = {key: [] for key in keys}
        times = {key: [] for key in keys}
        for step in range(len(keys)):
            probes = queries * 5
            rng.shuffle(probes)
            for key in keys[step:] + keys[:step]:
                engine = readers[key]
                elapsed = []
                hits = 0
                start = monotonic()
                for words in probes:
                    t = monotonic()
                    hits += len(ask(engine, words, 10, n))
                    elapsed.append(monotonic()-t)
                duration = monotonic()-start
                times[key].extend(elapsed)
                runs[key].append(dict(qps=len(probes)/duration, hits=hits, **summary(elapsed)))
        for key in keys:
            row = dict(engine=key, version=readers[key].version, cpu=cpu, n=n, queries=len(queries),
                       docs_sha256=raw["docs_sha256"], queries_sha256=meta["queries_sha256"],
                       warmup=len(warm), runs=runs[key], timings=summary(times[key]),
                       qps=median(r["qps"] for r in runs[key]))
            print("STEADY", json.dumps(row, allow_nan=False), flush=True)


if __name__ == "__main__":
    steady(Path(sys.argv[1]).resolve())
