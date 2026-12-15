"""End-to-end binary index test on a controlled, noisy latent subspace.
Linux with numpy. Uses actual release executables, persisted B-trees and
a separately trained model. Query latency includes opening a fresh process.
"""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import sqlite3
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import monotonic

import numpy as np


ENV = {k: v for k,v in os.environ.items() if not k.startswith("SIFT_")}
SEED = 1207
N = 10000
Q = 128


def fixture(tmp):
    rng = np.random.default_rng(SEED)
    transform = np.linalg.qr(rng.standard_normal((512,96)))[0].T
    def sample(n):
        x = rng.standard_normal((n,96)) @ transform + .09*rng.standard_normal((n,512))
        x = np.round(x,5).astype("float32")
        return x
    train, docs, queries = sample(4096),sample(N),sample(Q)
    np.save(tmp/"train.npy",train)
    source = tmp/"source.jsonl"
    with source.open("w") as f:
        for i,v in enumerate(docs):
            print(json.dumps(dict(url=f"https://bench.example/id{i}", title="record",
                                  text=f"document number {i}", quality=.5, timestamp=1790000000,
                                  embedding=[round(float(x),5) for x in v]), separators=(",",":")), file=f)
    def unit(x):
        return x / np.linalg.norm(x,axis=1,keepdims=True)
    reference = np.argsort(-(unit(queries) @ unit(docs).T),axis=1,kind="stable")[:,:10]
    return source, queries, reference


def run(root, binary, name, options, source, queries, expected):
    env = ENV | options
    store = root / name
    model = Path(options["SIFT_VECTOR_PROJECTION"]).stat().st_size if "SIFT_VECTOR_PROJECTION" in options else 0

    def call(*args):
        return json.loads(subprocess.check_output([binary,"--dir",store,*args],env=env,timeout=180))
    started = monotonic()
    result = call("import",source,"--direct-pack")
    call("pack")
    duration = monotonic()-started
    if result["indexed"] != N or call("check")["integrity"] != "ok":
        raise RuntimeError("incomplete vector ingest")
    with closing(sqlite3.connect((store/"sift.sqlite3").as_uri()+"?mode=ro", uri=True)) as db:
        sizes = dict(db.execute("SELECT d.name,sum(d.pgsize) FROM dbstat d JOIN sqlite_schema s "
                                "ON d.name=s.name WHERE s.tbl_name GLOB 'vector_*' GROUP BY d.name"))
        count, payload = db.execute("SELECT count(*),sum(length(code)) FROM vector_codes").fetchone()
        if count != N or not sizes:
            raise ValueError("missing vector structures")
    overlap, elapsed, covered = [],[],[]
    for vec, gold in zip(queries, expected, strict=True):
        t = monotonic()
        response = call("search","","--vector",json.dumps(vec.tolist()),"--limit","100")
        elapsed.append(monotonic()-t)
        if not response["semantic"]:
            raise RuntimeError("no semantic results")
        ids = [int(r["url"].split("/id")[-1]) for r in response["results"]]
        if len(set(ids)) != len(ids):
            raise ValueError("duplicate match")
        overlap.append(len(set(gold)&set(ids[:10]))/10)
        covered.append(len(set(gold)&set(ids))/10)
    return dict(policy=name, database_bytes=sum(sizes.values()), bytes_per_vector=sum(sizes.values())/N,
                code_bytes=payload/N, model_bytes=model, total_per_vector=(model+sum(sizes.values()))/N,
                layout=sizes, build_seconds=duration, recall10=float(np.mean(overlap)),
                float_top10_in_100=float(np.mean(covered)), cli_p50_ms=median(elapsed)*1000)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--old", type=Path, required=True)
    parser.add_argument("--new", type=Path, required=True)
    args = parser.parse_args()
    os.sched_setaffinity(0,{min(os.sched_getaffinity(0))})
    with TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        source, queries, expected = fixture(tmp)
        meta = dict(n=N, queries=Q, seed=SEED, numpy=np.__version__,
                    digest=hashlib.sha256(source.read_bytes()).hexdigest())
        print("VECTORINFO",json.dumps(meta),flush=True)
        model = tmp/"geometry.json"
        tool = Path(__file__).resolve().parents[1]/"tools"/"projections.py"
        subprocess.run([sys.executable,"-I",tool,"fit",tmp/"train.npy",model,"--model","manual",
                        "--bits","256","--residual","--clusters","32","--iterations","6"], check=True)
        packed = dict(SIFT_VECTOR_INDEX="packed")
        for name, binary, config in [
            ("0.11",args.old,{}), ("0.12",args.new,{}),
            ("packed512",args.new,packed),
            ("packed256",args.new,packed|dict(SIFT_VECTOR_BITS="256")),
            ("packed128",args.new,packed|dict(SIFT_VECTOR_BITS="128")),
            ("residual",args.new,packed|dict(SIFT_VECTOR_PROJECTION=str(model))),
        ]:
            row = run(tmp,binary.resolve(),name,config,source,queries,expected)
            print("VECTOR12",json.dumps(row,allow_nan=False),flush=True)


if __name__=="__main__":
    main()
