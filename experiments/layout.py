"""Isolated FTS5 layout and diversity experiment. No writes to a SIFT directory."""
import gzip, urllib.parse, json, re, sqlite3, tempfile, urllib.request, math, collections, statistics, itertools
from pathlib import Path
def report(name, **kw):
    print("SCALE",name,json.dumps(kw,sort_keys=True),flush=True)

def records(path):
    with gzip.open(path,"rb") as f:
        for _ in range(50000):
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
            yield title,text,url

def terms(text):
    return re.findall(r"[^\W_]+", text.lower())

def features(row, query):
    # Title and retained-length text. This cheap lexical proxy needs no encoder.
    title, body, url = row
    tokens=terms(title+" "+title+" "+body.encode()[:1536].decode("utf8","ignore"))
    return collections.Counter(w for w in tokens if w not in query and len(w)>2)

def unit(rows):
    counts=collections.Counter(w for r in rows for w in r)
    for r in rows:
        x={k:(1+math.log(n))*(1+math.log((1+len(rows))/(1+counts[k]))) for k,n in r.items()}
        norm=math.sqrt(sum(a*a for a in x.values())) or 1
        yield {k:a/norm for k,a in x.items()}

def dot(a,b):
    return sum(v*b.get(k,0) for k,v in a.items())

def rank(hits,query,rows):
    # Greedy Cholesky pivots for a relevance-weighted determinant.
    scores=[-h[1] for h in hits]
    candidates=[i for i,s in enumerate(scores) if i<10 or s>=0.70*scores[0]]
    xs=list(unit([features(rows[h[0]-1], set(terms(query))) for h in hits]))
    def gram(i,j):
        return 1.00001 if i==j else 0.5*(1+dot(xs[i],xs[j]))
    residual=[gram(i,i) for i in range(len(hits))]
    projections=[[] for _ in hits]
    chosen=[]
    while len(chosen)<10:
        j=max(candidates,key=lambda i:4*math.log(max(1e-20,scores[i]/scores[0]))+math.log(residual[i]))
        candidates.remove(j)
        chosen.append(j)
        for i in candidates:
            v=(gram(j,i)-sum(v*w for v,w in zip(projections[j],projections[i])))/math.sqrt(residual[j])
            projections[i].append(v)
            residual[i]=max(1e-12,residual[i]-v*v)
    return chosen

def measure(indices,hits,rows):
    # Measure redundancy with full-body word five-grams, separate from unigram selection.
    sets=[]
    hosts=set()
    for i in indices:
        title,text,url=rows[hits[i][0]-1]
        hosts.add(urllib.parse.urlsplit(url).hostname)
        t=terms(text)
        sets.append(set(zip(t,t[1:],t[2:],t[3:],t[4:])))
    jacc=[len(a&b)/max(1,len(a)+len(b)-len(a&b)) for a,b in itertools.combinations(sets,2)]
    return [statistics.mean(jacc),sum(j>=.35 for j in jacc),len(hosts),-sum(hits[i][1] for i in indices)]

def study(path):
    rows=list(itertools.islice(records(path),10000))
    db=sqlite3.connect(":memory:")
    sizes={}
    for table,fields in [("title_first","title,body,url"),("body_first","body,title,url")]:
        db.execute(f"create virtual table {table} using fts5({fields},content='', tokenize='unicode61 remove_diacritics 2')")
        for i in range(0,len(rows),128):
            db.executemany(f"insert into {table}(title,body,url) values(?,?,?)",rows[i:i+128])
            db.commit()
        db.execute(f"insert into {table}({table}) values('optimize')")
        db.commit()
        sizes[table]=db.execute(f"select sum(length(block)) from {table}_data").fetchone()[0]
    report("layout",rows=len(rows),payload=sizes,version=sqlite3.sqlite_version)
    queries=["energy",'"climate change"',"battery storage","photography","research NOT school","software OR programming","solar","title:news","url:health","market","design","education","software","history","business","travel","food","science","music","university","health","technology","water","library","sports","hotel","medicine","finance","services","products","policy","insurance","internet","property","housing","jobs","family","government","insurance","electric","games","company"]
    before=[]
    after=[]
    ratios=[]
    checked=changed=ordered=0
    for q in dict.fromkeys(queries):
        def search(t,weights):
            return db.execute(f"select rowid,bm25({t},{weights}) as score from {t} where {t} match ? order by score, rowid limit 1000",(q,)).fetchall()
        a=search("title_first","5,1,0.4")
        b=search("body_first","1,5,0.4")
        checked+=1
        ordered+=int(a==b)
        if not q.isalpha() or len(a)<30: continue
        chosen=rank(a[:30],q,rows)
        changed+=int(set(chosen)!=set(range(10)))
        x=measure(range(10),a,rows)
        y=measure(chosen,a,rows)
        before.append(x)
        after.append(y)
        ratios.append(y[-1]/x[-1])
    report("queries",tested=checked,identical=ordered)
    if before:
        def metrics(vals):
            return dict(mean_pair_overlap=statistics.mean(r[0] for r in vals),pairs_above_35pct=sum(r[1] for r in vals),mean_hosts=statistics.mean(r[2] for r in vals))
        report("diversity",queries=len(before),changed_sets=changed,before=metrics(before),after=metrics(after),mean_bm25_ratio=statistics.mean(ratios))

