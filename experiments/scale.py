"""Measure SIFT 0.1 with the release binary, no index format changes."""
import concurrent.futures as cf
import gzip, hashlib, http.client, json, os, re, runpy, shutil, socket, sqlite3
import statistics, subprocess, sys, tempfile, time, urllib.request
from pathlib import Path

engine = Path(sys.argv[1]).resolve(strict=True)
cores = sorted(os.sched_getaffinity(0))
bench = runpy.run_path("tools/benchmark.py")
base = "https://data.commoncrawl.org/"
first = "crawl-data/CC-MAIN-2026-47/segments/1793958855894.80/wet/CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz"
synth = ["solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107", "observation 42", "w25 site:journal5.example", "intitle:robotics"]
wetqueries = ["energy", '"climate change"', "battery storage", "photography", "research -school", "software OR programming", "solar", "intitle:news"]
def report(name, **kw):
    print("SCALE",name,json.dumps(kw,sort_keys=True),flush=True)

def call(d,*args,pin=False):
    cmd = ["taskset", "-c", str(cores[0])] if pin else []
    return json.loads(subprocess.check_output(cmd+[engine,"--dir",d,*args],timeout=120))

def stats(d, tag):
    with sqlite3.connect(d/"sift.sqlite3") as check:
        check.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()
    check.close()
    s = call(d,"stats")
    n = s["documents"]
    with sqlite3.connect("file:"+str(d/"sift.sqlite3")+"?mode=ro",uri=True) as db:
        payload = db.execute("select coalesce(sum(length(body)),0) from docs").fetchone()[0]
        fts = db.execute("select sum(length(block)) from fts_data").fetchone()[0] or 0
        try:
            sizes = dict(db.execute("select name,sum(pgsize) from dbstat group by name"))
        except sqlite3.OperationalError:
            sizes = {}
    report("store",tag=tag, docs=n, tiers=s["tiers"], physical=s["bytes"], used=s["database_used_bytes"],
           compressed_body=payload, fts_payload=fts, fts_pages=sum(v for k,v in sizes.items() if k.startswith("fts_")),
           docs_pages=sizes.get("docs"))
    return n

def bench_run(d, qs, mode, times, pin):
    opts=["bench","--iterations",str(times)]
    for q in qs: opts+=["--query",q]
    b=call(d,*opts,pin=pin)
    report("bench",tag=mode, pinned=pin, times=times, qps=round(b["queries_per_second"],2),
           p50_us=round(b["p50_us"]), p95_us=round(b["p95_us"]),hits=b["results_returned"])

def serve_load(d, workers, clients, reuse):
    with socket.socket() as s:
        s.bind(("127.0.0.1",0))
        port=s.getsockname()[1]
    proc=subprocess.Popen([engine,"--dir",d,"serve","--workers",str(workers),"--bind",f"127.0.0.1:{port}"])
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
                    timings.append((1000*(time.perf_counter()-start),parsed["elapsed_ms"]))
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
        report("http",reuse=reuse,clients=clients,workers=workers,qps=round(len(times)/elapsed,2),p95_ms=round(times[int(.95*len(times))-1][0],2),mean_ms=round(statistics.mean(x[0] for x in times),3),mean_query_ms=round(statistics.mean(x[1] for x in times),3))
    finally:
        proc.terminate()
        proc.wait(timeout=5)

def fetch(path,target,cap):
    for delay in (0,3,6,9,15,25,30):
        time.sleep(delay)
        try:
            return download(path,target,cap)
        except urllib.error.HTTPError as e:
            if e.code not in (502,503,504): raise
            report("retry",status=e.code)
    raise TimeoutError("archive unavailable")

def download(path, target, cap):
    assert path=="crawl-data/CC-MAIN-2026-47/wet.paths.gz" or re.fullmatch(r"crawl-data/CC-MAIN-2026-47/segments/\d+\.\d+/wet/CC-MAIN-[\d-]+\.warc\.wet\.gz",path)
    req=urllib.request.Request(base+path,headers={"User-Agent":"SIFT-Scale/0.1","Accept-Encoding":"identity"})
    with urllib.request.urlopen(req,timeout=45) as response:
        length=int(response.headers["Content-Length"])
        assert 0 < length <= cap and response.url==base+path
        with target.open("wb") as f:
            for _ in range((length+65535)//65536):
                f.write(response.read(65536))
        assert target.stat().st_size==length
    return length

def compare_detail(path, root):
    # Controlled comparison on the exact same 10k WET conversion records.
    # Only SQLite's full-text table is varied. Exclude SIFT metadata.
    db=sqlite3.connect(root/"study.sqlite")
    for level in ("full","column","none"):
        db.execute(f"""create virtual table t_{level} using fts5(title,body,url,content='',detail={level}, tokenize='unicode61 remove_diacritics 2')""")
    count=0
    with gzip.open(path,"rb") as f:
        while count<10000:
            label=f.readline()
            if not label: break
            assert label.strip() in (b"WARC/1.0",b"WARC/1.1")
            headers={}
            for line in f:
                if not line.strip(): break
                k,v=line.split(b":",1)
                headers[k.lower()]=v.strip()
            size=int(headers[b"content-length"])
            assert size<32*1024**2
            data=f.read(size)
            assert f.read(4)==b"\r\n\r\n"
            if headers[b"warc-type"]!=b"conversion" or size>524288: continue
            text=data.decode("utf-8","replace")
            title=text.strip().partition("\n")[0][:200]
            url=headers[b"warc-target-uri"].decode("utf-8","replace")
            for level in ("full","column","none"):
                db.execute(f"insert into t_{level} values(?,?,?)",(title,text,url))
            count+=1
            if count%128==0: db.commit()
    db.commit()
    sizes={}
    for level in ("full","column","none"):
        db.execute(f"insert into t_{level}(t_{level}) values('optimize')")
        sizes[level]=db.execute(f"select sum(length(block)) from t_{level}_data").fetchone()[0]
    db.close()
    report("detail",records=count,bytes=sizes,version=sqlite3.sqlite_version)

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
    remaining=384*1024**2
    path=root/"0.warc.wet.gz"
    remaining-=fetch(first,path,remaining)
    files=[path]
    for n in (1000,10000):
        trial=root/str(n)
        call(trial,"init")
        if n==1000: stats(trial,"empty")
        call(trial,"import",path,"--limit",str(n))
        stats(trial,"auto-"+str(n))
        bench_run(trial,wetqueries,"wet-"+str(n),96,True)
    big=root/"big"
    r=call(big,"import",path)
    submitted=r["submitted"]
    stats(big,"auto-first-file")
    compare_detail(path,root)
    runpy.run_path("experiments/layout.py")["study"](path)
    manifest=root/"wet.paths.gz"
    time.sleep(2)
    try:
        remaining-=fetch("crawl-data/CC-MAIN-2026-47/wet.paths.gz",manifest,remaining)
        with gzip.open(manifest,"rt") as f:
            paths=sorted((s.strip() for s in f), key=lambda s:hashlib.sha256(("sift-scale-v1"+s).encode()).digest())
    except TimeoutError:
        paths=[]
        report("limited",message="Manifest unavailable, using first sample")
    for key in paths[:3]:
        if key==first or submitted>=50000: continue
        time.sleep(6)
        file=root/f"{len(files)}.warc.wet.gz"
        try: remaining-=fetch(key,file,remaining)
        except TimeoutError: break
        files.append(file)
        more=call(big,"import",file,"--limit",str(50000-submitted))
        submitted+=more["submitted"]
        report("source",path=key,submitted=submitted)
    stats(big,"auto-final")
    bench_run(big,wetqueries,"wet-final",96,True)
    assert call(big,"check")["integrity"]=="ok"
    compact=root/"compact"
    n=0
    for file in files:
        r=call(compact,"import",file,"--limit",str(50000-n),"--tier","compact")
        n+=r["submitted"]
    assert n==submitted
    stats(compact,"compact-final")

with tempfile.TemporaryDirectory() as d:
    main(Path(d))
