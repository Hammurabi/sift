"""Replay archived pages through a single, continuously running v4 RAM reader.

Linux only. The reader receives positions directly from the candidate's writer.
The independent positional store is a benchmark reference, never a SIFT input.
Keep the temporary workspace private. Publish only aggregate JSON.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import ctypes
import gc
from hashlib import sha256
import http.client
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import replay23 as b
from replay23 import BATCH, EXPANDED, PREVIOUS, database, g, monitor, require, search, wet

CAP = 6000


def save_file(path, data):
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, allow_nan=False, separators=(",", ":"))+"\n")
    tmp.replace(path)


def release():
    gc.collect()
    # Release the selector's temporary arenas before loading the control.
    trim = getattr(ctypes.CDLL(None), "malloc_trim", None)
    if trim is not None:
        trim(0)


@contextmanager
def serve(binary, store):
    host, port = g.RUNTIME["HOST"], g.RUNTIME["free_port"]()
    args = [binary, "--dir", store, *b.WRITE, "--ram-positions-mib", str(CAP),
            "--ram-mib", "4096", "serve", "--query-cache-mib", "0", "--bind", f"{host}:{port}"]
    p = subprocess.Popen(args, env=g.RUNTIME["ENV"])

    def get(path="/api/stats"):
        require(p.poll() is None, "volatile reader exited")
        conn = http.client.HTTPConnection(host, port, timeout=360)
        try:
            conn.request("GET", path)
            response = conn.getresponse()
            body = response.read()
            require(response.status == 200, f"RAM reader HTTP {response.status}")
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
            raise RuntimeError("RAM reader failed to start")
        yield get, p
    finally:
        if p.poll() is None:
            p.kill()
        p.wait(timeout=15)


def exact(get, n):
    def synced(stats):
        a, r = stats["atlas"], stats.get("atlas_reader") or {}
        return (not a["pending_ranges"] and r.get("documents") == n
                and r.get("publication") == a["publication"] > 0
                and r.get("ram_positions") is True and r.get("exact_phrases") is True)
    row = g.RUNTIME["wait_until"](get, synced, "complete volatile coverage", seconds=360)
    reader = row["atlas_reader"]
    return {k: v for k,v in reader.items() if isinstance(v,(bool,int,float))}


def exact_get(get):
    def checked(path="/api/stats"):
        row = get(path)
        if path.startswith("/api/search?"):
            require(row.get("ram_positions") is True and row.get("phrase_exact") is True
                    and row.get("partial") is False, "RAM search fell back or lost coverage")
        return row
    return checked


def store_size(store):
    current = g.directory(store)
    # A running SQLite server retains shared memory and WAL files. Report
    # every byte, and a separate comparison against a checkpointed database.
    for name in ("wal", "shm"):
        file = store / ("sift.sqlite3-"+name)
        meta = file.stat() if file.exists() else None
        current[name+"_bytes"] = meta.st_size if meta else 0
        current[name+"_allocated"] = meta.st_blocks*512 if meta else 0
    current["excluding_sidecars"] = current["directory_bytes"]-current["wal_bytes"]-current["shm_bytes"]
    current["allocated_excluding_sidecars"] = current["allocated_bytes"]-current["wal_allocated"]-current["shm_allocated"]
    return current


def audit(root, engines, get, process, data, old, probes, save):
    n = data["target"]
    for name in ("full","current"):
        report, _ = b.timed(engines[name], root/name, "check")
        require(report["integrity"] == "ok", "integrity failure")
        if name == "current":
            require(report["draft_documents"] == n and report["draft_identity"] == old["expanded_sha256"]
                    == data["expanded_sha256"], "snapshot changed URL, ID or digest")
    data["verified"] = n
    data["sizes"] = {"full":g.directory(root/"full"), "current":store_size(root/"current")}
    current = data["sizes"]["current"]
    current["reader"] = exact(get,n)
    data["published_bytes_per_page"] = current["directory_bytes"]/n
    data["without_sidecars_bytes_per_page"] = current["excluding_sidecars"]/n
    data["audit"], data["long_phrases"] = {}, {}
    samples, reference = {"ordinary":probes,"strict":probes}, {}
    save()
    with database(root/"full") as db:
        source = g.Lookup(db)
        with g.serve(engines["full"],root/"full",False) as (full, control):
            b.probe(full,n,"full",source,samples,reference,data,old,save)
            data["sizes"]["full"]["loopback_http"] = g.http_timing(full,probes,False)
            data["sizes"]["full"]["reader_peak_kib"] = b.resident(control.pid)
        checked = exact_get(get)
        observed = b.probe(checked,n,"current",source,samples,reference,data,old,save)
        current["loopback_http"] = g.http_timing(checked,probes,True)
        current["timing"] = b.measure(checked,samples,True,observed)
        current["reader_peak_kib"] = b.resident(process.pid)
        current["peak_with_long_kib"] = current["reader_peak_kib"]
        current["reader_after"] = exact(get,n)
    save()
    return samples,reference


def append_all(root, engines, get, process, data, old, save, checkpoint, cohort):
    urls,bodies,digest,expected = cohort
    n = 0
    for target in expected:
        require(shutil.disk_usage(root).free > (2<<30), "insufficient benchmark workspace")
        info = {"object":target["object"]}
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            path = Path(tmp)/"batch.wet"
            pairs = g.choose(root, engines["full"], info["object"], urls, bodies, path, info)
            require(bool(pairs) == bool(target.get("indexed")), "archive availability changed")
            if pairs:
                require(all(info[k] == target[k] for k in ("uncompressed_sha256","selection_sha256","source_bytes")),
                        "global WET digest mismatch")
                info.update(b.ingest(root,engines,path,n=BATCH,pairs=pairs,offset=n,append=True))
                for url, body in pairs:
                    n += 1
                    g.fold(digest,n,url,body)
                terms = json.dumps(wet.questions(path,info["selection_sha256"])).encode()
                (root/f"pool-{n}.json").write_bytes(terms)
                info.update(indexed=n,expanded_sha256=digest.hexdigest(),pool_sha256=sha256(terms).hexdigest())
                require(all(info[k] == target[k] for k in ("indexed","expanded_sha256","pool_sha256")),
                        "global index prefix or probe source changed")
                info["reader"] = exact(get,n)
                info["reader_peak_kib"] = b.resident(process.pid)
                info["open"] = store_size(root/"current")
                info["peak_bytes"] = max(info["peak_bytes"],info["open"]["directory_bytes"])
        data["objects"].append(info)
        data["ingested"] = n
        save()
        print("Verified RAM prefix",n,info.get("reader_peak_kib"),flush=True)
        if n == 100_000 and info.get("indexed"):
            first = b.previous("global-100k")
            require(digest.hexdigest() == first["expanded_sha256"], "wrong interim identity")
            interim = dict(data,suite="global-100k",target=n,expanded_sha256=digest.hexdigest(),
                           objects=list(data["objects"]))
            def report():
                save_file(checkpoint,interim)
            audit(root,engines,get,process,interim,first,g.questions(root,interim),report)
            interim["audit_complete"] = True
            summarize(interim,first)
            interim["complete"] = True
            report()
            data["audited_prefix"] = interim["expanded_sha256"]
            save()
    require(n == data["target"] and len(urls) == len(bodies) == n+120_955 and
            digest.hexdigest() == old["expanded_sha256"], "global identity mismatch")
    data["expanded_sha256"] = digest.hexdigest()
    urls.clear()
    bodies.clear()


def global_selection(root, engines, data, old):
    urls,bodies,denied = g.exclusions(root,engines["full"])
    n,digest = g.resume(root,data,urls,bodies,engines["current"])
    require(n == 0,"need a new collection for volatile replay")
    with (root/"manifest").open("w+b") as stream:
        manifest = wet.download(wet.MANIFEST,stream)
        pool = g.objects(stream,denied)
    expected = old["objects"]
    require(manifest == old["manifest_sha256"] and
            [o["object"] for o in expected] == pool[:len(expected)], "global selection drift")
    data.update(manifest_sha256=manifest,prior_excluded=120_955,batch_pages=BATCH)
    return urls,bodies,digest,expected


def updates(root, candidate, get, n, probes, data, save):
    """Edit a published page, mask its replacement, compact and recheck identity."""
    store = root/"current"
    with database(root/"full") as db:
        url, ts = db.execute("SELECT url,timestamp FROM docs ORDER BY id DESC LIMIT 1").fetchone()
    marker = "zircolumina"
    phrase = '"luminous aurora and zircolumina"'
    pair = '"and zircolumina"'
    patch = root/"edit.jsonl"
    patch.write_text(json.dumps(dict(url=url, timestamp=ts+1, title="Iridescent morning",
        text="Luminous aurora and zircolumina light the northern sky.", quality=.9, lang="en"))+"\n")
    checked = exact_get(get)
    require(not search(checked,marker)["results"], "marker existed before edit")
    query = next(q for q in probes if (rows := search(checked,q)["results"])
                 and all(item["url"] != url for item in rows))
    with monitor(store,.01) as observed, ThreadPoolExecutor(1) as pool:
        report = dict(continuity=0, maximum_search_ms=0, transitions_without_coverage=0,
                      peak_bytes=0, clone=False, phrase_checks={})
        data["updates"] = report
        for stage in ("edit","remove","compact"):
            if stage == "edit":
                edit = g.call(candidate, store, *b.WRITE, "import", patch, "--tier", "auto")
                require(edit["updated"] == 1, "failed recrawl")
            if stage == "remove":
                require(g.call(candidate,store,"remove",url)["removed"], "failed removal")
                require(all(not search(get,q)["results"] for q in (marker,pair,phrase)),
                        "withdrawal not masked")
            extra = ("--compact-atlas",) if stage == "compact" else ()
            start = time.monotonic()
            job = pool.submit(b.timed,candidate,store,"--snapshot-timeout","300",*extra,"atlas","refresh")
            while True:
                tick = time.monotonic()
                page = search(get,query)
                require(page["engine"] == "atlas-balanced" and page["results"],
                        "search interrupted during refresh")
                report["continuity"] += 1
                if not page.get("ram_positions") or not page.get("phrase_exact") or page.get("partial"):
                    report["transitions_without_coverage"] += 1
                report["maximum_search_ms"] = max(report["maximum_search_ms"],(time.monotonic()-tick)*1000)
                if job.done():
                    break
                time.sleep(.025)
            row, metrics = job.result()
            report[stage+"_refresh"] = metrics
            report[stage+"_reader"] = exact(get,n if stage == "edit" else n-1)
            report[stage+"_visible_s"] = time.monotonic()-start
            report["peak_bytes"] = max(report["peak_bytes"],row["publication_peak_bytes"])
            expected = [url] if stage == "edit" else []
            for name,q in (("marker",marker),("pair",pair),("four_words",phrase)):
                correct = [item["url"] for item in search(checked,q)["results"]] == expected
                report["phrase_checks"][stage+"_"+name] = correct
                require(correct,"incorrect replacement or removal")
            if stage == "compact":
                require(row["compacted_buckets"] > 0,"missing replacement")
                report["compacted_buckets"] = row["compacted_buckets"]
            save()
    report["observed"] = observed
    report["peak_bytes"] = max(report["peak_bytes"],observed["sampled_peak_bytes"])
    report["peak_bytes_per_page"] = report["peak_bytes"]/(n-1)
    report["open_after_edit"] = store_size(store)
    patch.unlink()
    save()


def summarize(data,old):
    n = data["target"]
    batches = [s for s in data["objects"] if s.get("indexed")] if n >= 100_000 else [data["ingest"]]
    data["bootstrap_peak_bytes_per_page"] = max(s["peak_bytes"] for s in batches)/n
    data["max_batch_peak_bytes_per_page"] = max(s["peak_bytes"]/s["indexed"] for s in batches)
    data["import_peak_kib"] = max(s["current"]["import"]["peak_rss_kib"] for s in batches)
    peak = max(data["published_bytes_per_page"],data["bootstrap_peak_bytes_per_page"],
               data.get("updates",{}).get("peak_bytes_per_page",0))
    if "lifetime" in data:
        peak = max(peak,data["lifetime"]["sampled_peak_bytes"]/n)
    data["peak_bytes_per_page"] = peak
    current = data["sizes"]["current"]
    ceiling = old["sizes"]["current"]
    prior_peak = old["peak_bytes_per_page"] if "peak_bytes_per_page" in old else max(
        row["bytes_per_page"] for row in b.previous("frozen")["peaks"]["stages"].values())
    quality = data["audit"] | data["long_phrases"]
    data["storage_limits"] = dict(directory_bytes=ceiling["directory_bytes"],peak_bytes_per_page=prior_peak)
    checks = data["checks"] = dict(
        below_1000=max(peak,data["max_batch_peak_bytes_per_page"]) < 1000,
        serving_vs_closed_no_growth=current["directory_bytes"] <= ceiling["directory_bytes"],
        excluding_sidecars_no_growth=current["excluding_sidecars"] <= ceiling["directory_bytes"],
        fully_checkpointed=current["wal_bytes"] == 0,
        peak_no_growth=peak <= prior_peak,
        **{k+"_exact": a["agreement"]["identical_lists"] == a["agreement"]["queries"]
           and not a["current"]["partial"] for k,a in quality.items()})
    if n >= 100_000:
        before = [s for s in old["objects"] if s.get("indexed")]
        data["storage_limits"].update(allocated_bytes=ceiling["allocated_bytes"],
            update_bytes=old["updates"]["peak_bytes"],batch_peak_bytes=max(s["peak_bytes"] for s in before))
        checks["allocated_excluding_sidecars_no_growth"] = current["allocated_excluding_sidecars"] <= ceiling["allocated_bytes"]
        for field in ("directory_bytes","writer_peak_bytes","allocated_bytes","peak_bytes"):
            failed = [s["indexed"] for s,o in zip(batches,before,strict=True) if
                      (s if field=="peak_bytes" else s["current"])[field] >
                      (o if field=="peak_bytes" else o["current"])[field]]
            checks["all_batches_"+field+"_no_growth"] = not failed
            data.setdefault("larger_batches",{})[field] = failed
        checks["ordinary_speed_vs_archive"] = (current["loopback_http"]["requests_per_second"] >=
                                               ceiling["loopback_http"]["requests_per_second"])
        if "updates" in data:
            checks["update_no_growth"] = data["updates"]["peak_bytes"] <= old["updates"]["peak_bytes"]
    if "updates" in data:
        checks["update_exact"] = (data["updates"]["transitions_without_coverage"] == 0 and
                                  all(data["updates"]["phrase_checks"].values()))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate",type=Path)
    parser.add_argument("--baseline",type=Path)
    parser.add_argument("--cold",type=Path)
    parser.add_argument("--paired-disk",type=Path,
                        help="also measure the reopened disk reader on the same pre-edit files")
    parser.add_argument("previous",type=Path)
    parser.add_argument("--suite",required=True,choices=["frozen","global-million"])
    parser.add_argument("--workspace",type=Path,required=True)
    parser.add_argument("--output",type=Path,required=True)
    args = parser.parse_args()
    root = args.workspace.resolve()
    checkpoint = args.output.with_name("global23ram.json")
    global_run = args.suite == "global-million"
    require(not root.exists() and not args.output.exists(), "use a fresh workspace and output")
    if args.paired_disk:
        require(global_run and args.baseline and not args.paired_disk.exists() and
                args.paired_disk not in (args.output,checkpoint,args.cold),"need a distinct paired output")
    if global_run:
        require(args.output != checkpoint and not checkpoint.exists(),"need a distinct empty checkpoint path")
    engines = {"full":args.previous.resolve(strict=True),"current":args.candidate.resolve(strict=True)}
    versions = {k:sha256(v.read_bytes()).hexdigest() for k,v in engines.items()}
    old = b.previous(args.suite)
    require(os.getenv("PREVIOUS",PREVIOUS) == old["baseline_revision"] == PREVIOUS and
            len(set(versions.values())) == 2, "wrong control")
    root.mkdir(parents=True)
    n = 1_000_000 if global_run else 20_955
    data = dict(revision=os.environ.get("GITHUB_SHA"),baseline_revision=PREVIOUS,versions=versions,
                compared_with=old["revision"],control22=b.CONTROL22,suite=args.suite,complete=False,
                merge_eligible=False,objects=[],ram_mib=4096,ram_positions_mib=CAP,flags=b.WRITE,
                target=n,continuous_reader=True)

    def save():
        save_file(args.output,data)

    save()
    if global_run:
        cohort = global_selection(root,engines,data,old)
    else:
        cpu = min(os.sched_getaffinity(0))
        os.sched_setaffinity(0,{cpu})
        old = old["web"]
        require(old["archive"] == b.OBJECT and old["expanded_sha256"] == EXPANDED,"frozen input changed")
        wet_file = root/"original.wet"
        with wet_file.open("w+b") as f:
            data.update(cpu=cpu,pinned_sha256=EXPANDED,original_sha256=wet.download(b.OBJECT,f))
    release()
    store = root/"current"
    with monitor(store,.025 if global_run else .005) as lifetime:
        g.call(engines["current"],store,*b.WRITE,"init")
        with serve(engines["current"],store) as (get,process):
            if global_run:
                append_all(root,engines,get,process,data,old,save,checkpoint,cohort)
                del cohort
                probes = g.questions(root,data)
            else:
                data["ingest"] = b.ingest(root,engines,wet_file,n=n)
                data["ingest"]["indexed"] = n
                wet_file.unlink()
                _,identity = wet.source(root/"full")
                require(identity == EXPANDED,"positional input changed")
                data["expanded_sha256"] = identity
                del _
                probes = b.live17.PROBES
            release()
            save()
            samples,reference = audit(root,engines,get,process,data,old,probes,save)
            if args.baseline:
                # The benchmark needs a private control for the unedited
                # population after the candidate exits. Use this copy for
                # sequential comparisons and process restart only.
                prior = root/"prior"
                shutil.copytree(store, prior, ignore=shutil.ignore_patterns("sift.sqlite3*"))
                with database(store) as src:
                    dst = sqlite3.connect(prior/"sift.sqlite3")
                    try:
                        src.backup(dst)
                    finally:
                        dst.close()
            data["audit_complete"] = True
            data["idle_before_edit"] = store_size(store)
            save()
            updates(root,engines["current"],get,n,probes,data,save)
            data["reader_peak_kib_after_updates"] = b.resident(process.pid)
        data["after_reader_exit"] = store_size(store)
        checked, _ = b.timed(engines["current"],store,"check")
        require(checked["integrity"] == "ok" and checked["draft_documents"] == n-1,
                "post-restart integrity mismatch")
        data["closed_after_updates"] = store_size(store)
        data["identity_after_updates"] = checked["draft_identity"]
    data["lifetime"] = lifetime
    save()
    if args.baseline:
        binary = args.baseline.resolve(strict=True)
        data["versions"]["prior"] = sha256(binary.read_bytes()).hexdigest()
        prior_stats = data["sizes"]["prior"] = g.directory(prior)
        require(g.call(binary,prior,"check")["draft_identity"]==data["expanded_sha256"],
                "different legacy timing population")
        with database(root/"full") as db, g.serve(binary,prior,True) as (get,process):
            prior_stats["reader"] = b.ready(get,n)
            prior_stats["serving"] = store_size(prior)
            observed = b.probe(get,n,"prior",g.Lookup(db),samples,reference,data,old,save)
            prior_stats["loopback_http"] = g.http_timing(get,probes,True)
            prior_stats["timing"] = b.measure(get,samples,True,observed)
            prior_stats["reader_peak_kib"] = b.resident(process.pid)
        save()
    summarize(data,old)
    data["complete"] = True
    save()
    print("Verified",args.suite,data["published_bytes_per_page"],data["peak_bytes_per_page"],
          data["checks"],flush=True)
    if args.paired_disk:
        # Supply the independently verified v4 store to both disk readers.
        # Do not rebuild or reselect any input. A private copy handles the
        # destructive update trial, so recovery gets the same pre-edit data.
        paired = {k:data[k] for k in ("target","revision","versions","suite","objects","flags",
                  "prior_excluded","manifest_sha256","expanded_sha256","control22","ram_mib",
                  "batch_pages","baseline_revision","compared_with","ingested")}
        paired.update(baseline21=b.BASELINE21, complete=False,merge_eligible=False,
                      same_ingest_as_ram=True)
        def save_disk():
            save_file(args.paired_disk,paired)
        save_disk()
        store.rename(root/"edited")
        prior.rename(store)
        try:
            b.finish(root,engines,args.baseline.resolve(strict=True),paired,old,probes,save_disk)
        finally:
            store.rename(prior)
            (root/"edited").rename(store)
    if args.cold and args.baseline:
        # Only the benchmark control retains the original unedited v4 files.
        # All candidate processes have exited. Refetch the original sources.
        import cold23
        binary = engines["current"]
        report = g.call(binary,prior,"check")
        require(report["draft_identity"]==data["expanded_sha256"],"cold identity mismatch")
        archives = ([row for row in data["objects"] if row.get("indexed")] if global_run else
                    [dict(object=b.OBJECT,uncompressed_sha256=data["original_sha256"])])
        cold = dict(complete=False,suite=args.suite,target=n,versions=data["versions"],
                    revision=data["revision"],ram_positions_mib=CAP,expanded_sha256=data["expanded_sha256"],
                    audit=data["audit"],long_phrases=data["long_phrases"],before=store_size(prior))
        def save_cold():
            save_file(args.cold,cold)
        save_cold()
        with database(root/"full") as db:
            cold23.recover(binary,prior,n,archives,report,cold,old,save_cold,g.Lookup(db),samples,reference,probes)
    if args.baseline:
        shutil.rmtree(prior)


if __name__ == "__main__":
    try:
        main()
    except (subprocess.SubprocessError,http.client.HTTPException) as exc:
        raise SystemExit(f"Benchmark interrupted ({type(exc).__name__})") from None
