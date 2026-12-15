"""Reproduce the 0.13 controls and measure exact Boolean and proof budgets.
One immutable WET input, identical document fingerprints. Aggregate output only.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import time

sys.path.insert(0,str(Path(__file__).resolve().parent))
import web13 as old
from web13 import (DEPTHS, DOCS_SHA256, ENV, EXPECTED, EXTRA, QUERIES, compare,
                   ingest, overlap, probes, rankings, survival)

# Fixed before any measurements. No queries are supplied to the compiler.
MORE = {
    "or": ["art OR design", "election OR government", "work OR education",
           "weather OR climate", "car OR truck", "software OR hardware",
           "business OR finance", "bank OR money", "sports OR games", "buy OR sell"],
    "and": ["new world", "language school", "free software", "public health", "home page",
            "web site", "hotel room", "power supply", "high school", "social media"],
    "minus": ["water -energy", "food -health", "online -store", "news -sports",
              "business -money", "school -education", "home -page", "city -travel"],
}


def strict_probe(call, baseline):
    result = {}
    for family,queries in EXTRA.items():
        current=[]
        for q in queries:
            hits=call("search",q,"--lexical","--evidence-only")["results"]
            assert all(h["evidence"]["spans_cover_query"] and h["evidence"]["spans"]
                       and h["evidence"]["match_field"]=="body" for h in hits)
            current.append([h["url"] for h in hits])
        result[family]=overlap(baseline.setdefault(family,current),current)
    return result


def trial(root,binary):
    old.PLANS.pop("improved",None)
    stores = {name: root / name for name in old.PLANS}
    archive, seconds = ingest(root, binary, stores)
    runs, hits, extra, strict, more = {}, {}, {}, {}, {}
    def call(*args):
        return json.loads(subprocess.check_output([binary,"--dir",store,*args],
                                                  env=env,timeout=600))
    def record(name,compiled=None):
        assert call("check")["integrity"]=="ok"
        info=compare["inspect"](store,call("stats"))
        assert info["docs_sha256"]==DOCS_SHA256 and info["documents"]==EXPECTED["indexed"]
        assert not info["index"]["pending_documents"]
        row={key:info[key] for key in ("documents","index_bytes","used_bytes","bytes_per_document",
                                      "file_bytes","directory_bytes")}
        current=hits[name]=rankings(call)
        full=hits["full"]
        row.update(compiler=compiled,probe_overlap=probes(call,extra),strict_probe=strict_probe(call,strict),
                   overlap={k:overlap(full[k],v) for k,v in current.items()},
                   **survival(call,full["lexical"],current["lexical"]))
        row["strict_shared"]=[len(set(a)&set(b)) for a,b in zip(full["strict"],current["strict"],strict=True)]
        row["new_queries"]={}
        for family,qs in MORE.items():
            top=[[h["url"] for h in call("search",q,"--lexical")["results"]] for q in qs]
            row["new_queries"][family]=overlap(more.setdefault(family,top),top)
        runs[name]=row
        print("ROW14",name,row["used_bytes"],row["overlap"]["lexical"]["common_hits"],
              row["overlap"]["strict"]["common_hits"],flush=True)

    for name,store in stores.items():
        env=ENV
        call("pack")
        record(name)
    store=stores["impact512"]
    for variant,opts in (
        ("prior",["--membership-bytes","1200000"]),
        ("small",["--joint-bytes","1200000"]),
        ("joint",["--joint-bytes","12000000"]),
        ("proofs",["--joint-bytes","12000000","--evidence-bytes","3145728"]),
        ("phrases",["--joint-bytes","12000000","--phrase-bytes","750000","--evidence-bytes","3145728"]),
        ("lean",["--joint-bytes","12000000","--phrase-bytes","250000","--evidence-bytes","524288"]),
        ("wide",["--joint-bytes","12000000","--phrase-bytes","750000","--evidence-bytes","3145728"]),
    ):
        env=ENV | {"SIFT_CHAMPIONS":"1"}
        start=time.monotonic()
        term_count="8192" if variant=="wide" else "4096"
        keep="2" if variant in ("lean","wide") else "32"
        compiled=call("champions",stores["full"],"--terms",term_count,"--keep",keep,
                      "--reference-scores",*opts)
        compiled["seconds"]=time.monotonic()-start
        for key in ["joint","proofs","phrases"]:
            if compiled[key]:
                assert compiled[key]["payload_bytes"]<=compiled[key]["budget_bytes"]
        before=rankings(call)
        assert before["strict"]==hits["impact512"]["strict"]
        if variant not in ("prior","small"):
            env=env | {"SIFT_PROOFS":"1"}
        record(variant,compiled)
        assert before["lexical"]==hits[variant]["lexical"]
        if variant=="proofs":
            assert hits["joint"]["lexical"]==hits["proofs"]["lexical"]
            env=ENV
            assert rankings(call)==hits["impact512"]
    print("WEB14_VERIFIED",len(runs),flush=True)
    # Refuse to re-index incomplete excerpts as complete originals.
    snap=root/"tensor"
    guard=subprocess.run([binary,"--dir",snap,"tensor","build",stores["full"]],
                         env=ENV,capture_output=True,timeout=240)
    assert guard.returncode and b"incomplete source text" in guard.stderr
    # Bound peak RAM and include the duplicated dictionaries in the file
    # total. Each partition has its own term statistics. No global ranking
    # or mixed-shard timing is inferred from this storage-only comparison.
    parts=[]
    size=4096
    for start in range(0,EXPECTED["indexed"],size):
        path=root/("tensor-"+str(start))
        data=json.loads(subprocess.check_output([binary,"--dir",path,"tensor","build",
              stores["verbatim"],"--source-offset",str(start),"--source-count",str(size),
              "--steps","1800","--bits","255"],env=ENV,timeout=600))
        assert data["verified_bodies"]==min(size,EXPECTED["indexed"]-start)
        assert data["bytes"]==(path/"tensor.sft").stat().st_size
        check=json.loads(subprocess.check_output([binary,"--dir",path,"tensor","check"],env=ENV,timeout=600))
        assert check["integrity"]=="ok" and check["snapshot"]==data["snapshot"]
        parts.append(data)
        print("PART14",start,data["bytes"],data["verified_bodies"],flush=True)
    if sum(p["verified_bodies"] for p in parts) != EXPECTED["indexed"]:
        raise RuntimeError("incomplete reversible control")
    total=sum(p["bytes"] for p in parts)
    tensor=dict(parts=parts,bytes=total,bytes_per_document=total/EXPECTED["indexed"],
                verified_bodies=sum(p["verified_bodies"] for p in parts),
                resident_score_bytes=sum(p["snapshot"]["resident_score_bytes"] for p in parts))
    return dict(tensor=tensor,archive=archive, fanout_seconds=seconds, ingest=EXPECTED, docs_sha256=DOCS_SHA256,
                binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                queries=QUERIES, probes=EXTRA, new_queries=MORE, depths=DEPTHS, runs=runs)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    with TemporaryDirectory() as tmp:
        report = trial(Path(tmp), args.binary.resolve(strict=True))
    print("WET14", json.dumps(dict(cpu=cpu, **report), allow_nan=False, separators=(",", ":")),
          flush=True)


if __name__ == "__main__":
    main()
