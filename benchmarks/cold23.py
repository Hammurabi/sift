"""Measure recovery of the same v4 store with and without a fresh source stream.

Only temporary benchmark selectors and the independent reference have source
material. Delete all selection files before timing recovery. Refetch the
original WET objects over HTTPS, one at a time in memory. An entire original
object can be larger than its selected 20,000 rows. Reject all digest drift.
"""
import argparse
from hashlib import sha256
import io
import json
import os
from pathlib import Path
import resource
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ram23 as r
import replay23 as b
from replay23 import database, g, require, search, wet


def swap():
    with open("/proc/meminfo") as stream:
        values = {row.split(":")[0]: int(row.split()[1]) for row in stream}
    return values["SwapTotal"] - values["SwapFree"]


def rebuild(binary, store, get, proc, archives, record, save, started):
    """Match normalized URL/body pairs against the ledger. Discard each archive."""
    total = record["target"]
    steps = record["downloads"] = []
    previous = 0
    for target in archives:
        tick = time.monotonic()
        with io.BytesIO() as raw:
            digest = wet.download(target["object"], raw)
            require(digest == target["uncompressed_sha256"], "changed source object")
            arrived = time.monotonic()
            size = raw.getbuffer().nbytes
            log = store.parent/"usage"
            cmd = [*b.live17.TIMER, log, binary, "--dir", store, *b.live17.RAM,
                   *b.WRITE, "--replay-positions", "import", "-", *wet.WET]
            reply = json.loads(subprocess.check_output(cmd, input=raw.getbuffer(),
                                env=b.live17.ENV | {"LC_ALL":"C"}, timeout=1800))
            usage = b.live17.usage(log)
            log.unlink()
        sent = time.monotonic()
        status = get()["atlas_reader"]
        loaded = status["documents"]
        require(previous <= loaded <= total and status["unverified_pages"] == total-loaded and
                status["exact_phrases"] == (loaded==total), "invalid partial coverage during restore")
        steps.append(dict(uncompressed_sha256=digest, source_bytes=size,
                          download_and_inflate_s=arrived-tick, replay_s=sent-arrived,
                          importer=usage, reader_peak_kib=b.resident(proc.pid),
                          offered=reply["replayed"], rejected=reply["not_current"],
                          verified=loaded, swap_used_kib=swap()))
        print("Recovered",loaded,"of",total,flush=True)
        previous=loaded
        save()
    require(previous == total, "some source pages could not be restored")
    record["restored"] = r.exact(get,total)
    record["complete_coverage_s"] = time.monotonic()-started
    record["source_bytes"] = sum(d["source_bytes"] for d in steps)
    record["download_and_inflate_s"] = sum(d["download_and_inflate_s"] for d in steps)
    record["replay_s"] = sum(d["replay_s"] for d in steps)
    record["replay_peak_kib"] = max(d["importer"]["peak_rss_kib"] for d in steps)
    record["recovery_reader_peak_kib"] = b.resident(proc.pid)
    record["driver_peak_kib"] = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    record["at_coverage"] = r.store_size(store)
    save()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline",type=Path)
    parser.add_argument("candidate",type=Path)
    parser.add_argument("previous",type=Path)
    parser.add_argument("--suite",choices=["frozen","global-million"],required=True)
    parser.add_argument("--workspace",type=Path,required=True)
    parser.add_argument("--output",type=Path,required=True)
    args = parser.parse_args()
    root = args.workspace.resolve()
    prior = args.baseline.resolve(strict=True)
    engines = {"full":args.previous.resolve(strict=True),"current":args.candidate.resolve(strict=True)}
    versions = {k:sha256(v.read_bytes()).hexdigest() for k,v in (engines|{"prior":prior}).items()}
    old = b.previous(args.suite)
    require(not root.exists() and not args.output.exists() and len(set(versions.values()))==3
            and old["baseline_revision"] == b.PREVIOUS, "use a fresh directory with distinct binaries")
    root.mkdir(parents=True)
    frozen = args.suite=="frozen"
    n = 20_955 if frozen else 1_000_000
    store = root/"current"
    binary = engines["current"]
    data = dict(target=n, suite=args.suite, complete=False, versions=versions, objects=[],
                revision=os.environ.get("GITHUB_SHA"), binary_revision=os.environ.get("TESTED_REVISION"),
                baseline21=b.BASELINE21, control22=b.CONTROL22, flags=b.WRITE, ram_positions_mib=r.CAP)

    def save():
        r.save_file(args.output,data)

    save()
    if frozen:
        old=old["web"]
        path=root/"original.wet"
        with path.open("w+b") as output:
            digest=wet.download(b.OBJECT,output)
        data["ingest"]=b.ingest(root,engines,path,n=n)
        path.unlink()
        _,identity=wet.source(root/"full")
        del _
        require(identity==b.EXPANDED, "different original corpus")
        data["expanded_sha256"]=identity
        archives=[dict(object=b.OBJECT,uncompressed_sha256=digest)]
        probes=b.live17.PROBES
    else:
        b.build_global(root,engines,data,old,save)
        archives=[a for a in data["objects"] if a.get("indexed")]
        probes=g.questions(root,data)
        # Keep a compact sequence of identities in the recovery report.
        data["objects"]=[{k:a[k] for k in ("indexed","expanded_sha256","selection_sha256",
                                           "uncompressed_sha256","source_bytes")} for a in archives]
    r.release()
    summary = data["sizes"] = {}
    report = g.call(binary,store,"check")
    require(report["integrity"]=="ok" and report["draft_documents"]==n and
            report["draft_identity"]==data["expanded_sha256"]==old["expanded_sha256"], "wrong pre-restart store")
    data["before"]=r.store_size(store)
    # Force a new process for each startup. The kernel's file cache may be warm.
    for name,exe in (("prior",prior),("disk",binary)):
        started=time.monotonic()
        with g.serve(exe,store,True) as (get,proc):
            row=summary[name]=dict(health_s=time.monotonic()-started)
            row["reader"]=b.ready(get,n)
            row["ready_s"]=time.monotonic()-started
            result=search(get,probes[0])
            require(result["engine"]=="atlas-balanced","disk fallback")
            row["first_search_s"]=time.monotonic()-started
            row["reader_peak_kib"]=b.resident(proc.pid)
            row["serving"]=r.store_size(store)
            save()
    data["audit"],data["long_phrases"]={},{}
    samples,reference={"ordinary":probes,"strict":probes},{}
    with database(root/"full") as db:
        source=g.Lookup(db)
        with g.serve(engines["full"],root/"full",False) as (get,proc):
            b.probe(get,n,"full",source,samples,reference,data,old,save)
        recover(binary,store,n,archives,report,data,old,save,source,samples,reference,probes)


def recover(binary,store,n,archives,report,data,old,save,source,samples,reference,probes):
    r.release()
    data["swap_before_kib"]=swap()
    with b.monitor(store,.05) as usage:
        started=time.monotonic()
        with r.serve(binary,store) as (get,proc):
            data["health_s"]=time.monotonic()-started
            row=search(get,samples["phrases"][0])
            data["first_partial_search_s"]=time.monotonic()-started
            require(row["partial"] and row["unverified_pages"]==n and not row["phrase_exact"]
                    and not row["results"], "empty proof cache reported an exact answer")
            data["before_replay"]=get()["atlas_reader"]
            data["pending_reader_peak_kib"]=b.resident(proc.pid)
            save()
            rebuild(binary,store,get,proc,archives,data,save,started)
            verified=r.exact_get(get)
            t=time.monotonic()
            search(verified,samples["phrases"][0])
            data["first_exact_query_ms"]=1000*(time.monotonic()-t)
            data["first_exact_s"]=time.monotonic()-started
            b.probe(verified,n,"current",source,samples,reference,data,old,save)
            data["loopback_http"]=g.http_timing(verified,probes,True)
            data["reader_peak_kib"]=b.resident(proc.pid)
    data["storage_monitor"]=usage
    after = g.call(binary,store,"check")
    require(after["integrity"]=="ok" and after["draft_identity"]==report["draft_identity"],"changed snapshot")
    data["after"]=r.store_size(store)
    data["all_ordered_lists_exact"]=all(a["agreement"]["identical_lists"]==a["agreement"]["queries"]
        and not a["current"]["partial"] for a in (data["audit"]|data["long_phrases"]).values())
    data["complete"]=True
    save()


if __name__=="__main__":
    main()
