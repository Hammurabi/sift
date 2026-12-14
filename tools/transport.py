"""Repeat the single-CPU and local HTTP workloads on Linux."""
import concurrent.futures as cf
import http.client, json, os, runpy, shutil, socket, sqlite3
import statistics, subprocess, sys, tempfile, time, urllib.request
from pathlib import Path

engine = Path(sys.argv[1]).resolve(strict=True)
cores = sorted(os.sched_getaffinity(0))
bench = runpy.run_path("tools/benchmark.py")
synth = ["solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107", "observation 42", "w25 site:journal5.example", "intitle:robotics"]
def report(name, **kw):
    print("SCALE",name,json.dumps(kw,sort_keys=True),flush=True)

def call(d,*args,pin=False):
    cmd = ["taskset", "-c", str(cores[0])] if pin else []
    return json.loads(subprocess.check_output(cmd+[engine,"--dir",d,*args],timeout=120))

def bench_run(d, qs, mode, times, pin):
    opts=["bench","--iterations",str(times)]
    for q in qs: opts+=["--query",q]
    b=call(d,*opts,pin=pin)
    report("bench",tag=mode, pinned=pin, times=times, qps=round(b["queries_per_second"],2),
           p50_us=round(b["p50_us"]), p95_us=round(b["p95_us"]),hits=b["results_returned"])

def serve_load(d, workers, clients, reuse, cache_mib=0):
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        port=s.getsockname()[1]
    proc=subprocess.Popen([engine,"--dir",d,"serve","--workers",str(workers),"--bind",f"127.0.0.1:{port}","--query-cache-mib",str(cache_mib)])
    try:
        for _ in range(120):
            try:
                with socket.create_connection(("127.0.0.1",port),timeout=0.5):
                    break
            except OSError:
                time.sleep(0.05)
        def client(idx,iters):
            conn=http.client.HTTPConnection("127.0.0.1",port,timeout=10)
            timings=[]
            try:
                for i in range(iters):
                    body=json.dumps(dict(q=synth[(i+idx)%len(synth)],lexical=True,limit=10))
                    start=time.perf_counter()
                    conn.request("POST","/api/search",body,{"Content-Type":"application/json"})
                    r=conn.getresponse()
                    data=r.read()
                    parsed=json.loads(data)
                    assert r.status==200 and "results" in parsed
                    timings.append((1000*(time.perf_counter()-start),parsed["elapsed_ms"],int(parsed["cached"])))
                    if not reuse: conn.close()
                return timings
            finally:
                conn.close()
        with cf.ThreadPoolExecutor(clients) as pool:
            list(pool.map(lambda idx:client(idx,8),range(clients)))
            start=time.perf_counter()
            batches=list(pool.map(lambda idx:client(idx,240//clients),range(clients)))
            elapsed=time.perf_counter()-start
        times=sorted(t for batch in batches for t in batch)
        hits = sum(x[2] for x in times)
        if not cache_mib:
            assert hits == 0
        report("http",reuse=reuse,clients=clients,workers=workers,cache_mib=cache_mib,
               cache_hits=hits,requests=len(times),qps=round(len(times)/elapsed,2),
               p95_ms=round(times[int(.95*len(times))-1][0],2),
               mean_ms=round(statistics.mean(x[0] for x in times),3),
               mean_query_ms=round(statistics.mean(x[1] for x in times),3))
    finally:
        proc.terminate()
        proc.wait(timeout=5)

def main(root):
    report("cpu",allowed=cores,quota=Path("/sys/fs/cgroup/cpu.max").read_text().strip() if Path("/sys/fs/cgroup/cpu.max").is_file() else None)
    d=root/"fixture"
    src=root/"sample.jsonl"
    with src.open("w") as out:
        for item in bench["documents"](10000):
            print(json.dumps(item,separators=(",",":")),file=out)
    assert call(d,"import",src)["indexed"]==10000
    for _ in range(3):
        for pin in (True,False): bench_run(d,synth,"fixture",500,pin)
    for reuse in [True,False]:
        for w,n in [(1,1),(1,4),(4,4)]:
            serve_load(d,w,n,reuse)
    # Same eight recurring queries, same hardware and connections. Alternate
    # cache settings so hot-response throughput stays separate from ranking.
    for mib in (8, 0, 8, 0, 8):
        for w,n in [(1,1),(4,4)]:
            serve_load(d,w,n,True,mib)

with tempfile.TemporaryDirectory() as d:
    main(Path(d))
