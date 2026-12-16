"""Offline differential HTTP check, run python3 -BI benchmarks/http26.py prior/sift candidate/sift."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from hashlib import sha256
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlencode

HOST = '127.0.0.1'
KEY = 'temporary-loopback-test'
ENV = {k: v for k, v in os.environ.items() if not k.startswith('SIFT_')}
ENV.update(SIFT_API_KEY=KEY, NO_PROXY='*', no_proxy='*')
VECTOR = [1., -.3, .2, .5] * 32
CLIENTS = 10
ROUNDS = 36
FLAGS = ['--balanced', '--snapshot-swap', '--exact-phrases']
ROWS = [
    ('Solar energy storage', 'Solar battery fieldwork at the northern observatory. A river crossing.'),
    ('Solar panel', 'Solar battery bank and the distant river at sunset.'),
    ('River report', 'A quiet morning on a river. Solar sailing is here.'),
    ('البحث العلمي', 'جامعة بغداد اليوم في العراق'),
    ('Café au lait', 'CAFÉ crème brûlée and maple syrup.'),
    ('Energy diary', 'solar wind ' * 2200 + 'jacaranda delta plateau')
]
PROBES=['solar', '"solar battery"', 'river', 'جامعة', '"cafe creme brulee"', '"jacaranda delta plateau"', 'missingword', 'river -solar']
def ensure(test, detail):
    if not test: raise AssertionError(detail)

def conn(port):
    return http.client.HTTPConnection(HOST,port,timeout=10)

def request(c,path,method='GET',body=None,status=200,token=KEY,headers=None):
    hd={'Authorization':'Bearer '+token} if token else {}
    if isinstance(body,dict):
        hd['Content-Type']='application/json; charset=utf-8'
        body=json.dumps(body,ensure_ascii=False).encode()
    hd.update(headers or {})
    c.request(method,path,body=body,headers=hd)
    r=c.getresponse()
    data=r.read()
    ensure(r.status==status,(method,path[:100],r.status,status,data[:260]))
    ensure(r.version==11 and r.getheader('Cache-Control')=='no-store' and r.getheader('Referrer-Policy')=='no-referrer' and r.getheader('X-Content-Type-Options')=='nosniff' and "frame-ancestors 'none'" in (r.getheader('Content-Security-Policy') or ''),'HTTP version or response headers changed')
    if r.getheader('Content-Length') is not None:
        ensure(len(data)==int(r.getheader('Content-Length')),'inconsistent body length')
    if status==401: ensure(r.getheader('WWW-Authenticate')=='Bearer','missing auth challenge')
    if path=='/':
        ensure(r.headers.get_content_type()=='text/html' and b'SIFT' in data,'invalid HTML')
        return
    ensure(r.headers.get_content_type()=='application/json','unexpected MIME type')
    return json.loads(data)

def single(port,*args,**kwargs):
    c=conn(port)
    try:return request(c,*args,**kwargs)
    finally:c.close()

@contextmanager
def running(base, overrides=None):
    with socket.socket() as s:
        s.bind((HOST,0))
        port=s.getsockname()[1]
    with tempfile.TemporaryFile() as log:
        p=subprocess.Popen([*base,'serve','--bind',f'{HOST}:{port}','--workers','4','--query-cache-mib','0'],
                            stdout=subprocess.DEVNULL,stderr=log,env=ENV|(overrides or {}))
        try:
            for _ in range(300):
                if p.poll() is not None: break
                try: ready=single(port,'/health',token=None)['ok']
                except ConnectionRefusedError: ready=False
                if ready:
                    yield port
                    ensure(p.poll() is None,'process exited during test')
                    return
                time.sleep(.025)
            raise RuntimeError('server failed to start')
        except BaseException:
            log.seek(0)
            print(log.read()[-1200:].decode(errors='replace'),file=sys.stderr)
            raise
        finally:
            p.kill()
            p.wait(timeout=5)

def probe(c,q,post=False):
    args=dict(q=q,limit=7,lexical=True,evidence=True)
    if post:
        r=request(c,'/api/search','POST',args)
    else:
        r=request(c,'/api/search?'+urlencode(args|dict(lexical='true',evidence='true')))
    ensure(r['query']==q and r['cached']==False and r['engine']=='atlas-balanced' and not r['partial'] and r['phrase_exact'],('bad exact reply',q))
    return r['results']

def exact(base):
    with running(base) as port:
        single(port,'/',token=None)
        single(port,'/api/search?q=solar',token=None,status=401)
        single(port,'/api/search?q=solar',token='invalid',status=401)
        ensure(single(port,'/api/metrics')['unauthorized']==2,'unexpected auth counters')
        single(port,'/api/search?q=solar',headers={'Origin':'https://example.invalid'},status=403)
        single(port,'/api/search?q=solar',headers={'Host':'example.invalid'},status=403)
        single(port,'/api/search?q=solar',headers={'Origin':f'http://{HOST}:{port}'})
        single(port,'/api/search?q=solar','PUT',status=405)
        single(port,'/missing',status=404)
        single(port,'/api/search?q=solar&limit=500',status=400)
        single(port,'/api/search','POST',b'{}',headers={'Content-Type':'text/plain'},status=400)
        jsonhdr={'Content-Type':'application/json'}
        single(port,'/api/search','POST',b'{',headers=jsonhdr,status=400)
        legal=b'{"q":"solar","lexical":true}'.ljust(65536)
        ensure(single(port,'/api/search','POST',legal,headers=jsonhdr)['results'],'64 KiB boundary')
        error=single(port,'/api/search','POST',legal+b' ',headers=jsonhdr,status=400)
        ensure('too large' in error['error'],'wrong over-limit response')
        c=conn(port)
        try:expected={q:probe(c,q) for q in PROBES}
        finally:c.close()
        ensure(all(expected[q] for q in PROBES[:6]) and not expected['missingword'],'fixture lacks positive or negative hits')
        line=threading.Barrier(CLIENTS,timeout=10)
        def client(i):
            c=conn(port)
            try:
                c.connect()
                original=c.sock
                line.wait()
                for j in range(ROUNDS):
                    q=PROBES[(i+j)%len(PROBES)]
                    ensure(probe(c,q,(i+j//2)%2==0)==expected[q],('ranking or evidence changed',i,j,q))
                    ensure(c.sock is original,'persistent connection lost')
            finally:c.close()
        with ThreadPoolExecutor(CLIENTS) as pool:list(pool.map(client,range(CLIENTS)))
        single(port,'/health',token=None)
    with running(base,dict(SIFT_API_RPM='2')) as port:
        single(port,'/api/stats')
        single(port,'/api/search?q=river')
        single(port,'/api/stats',status=429)
        single(port,'/health',token=None)
    return expected

@contextmanager
def models():
    calls=[]
    class Handler(BaseHTTPRequestHandler):
        def log_message(self,*args):pass
        def do_POST(self):
            body=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            ensure(self.headers['Authorization']=='Bearer local-stub','unexpected model authentication')
            ensure(body['model']=='local-26','unexpected model')
            calls.append(self.path)
            if self.path=='/embed':
                ensure(body['dimensions']==128 and body['input'],'bad model input')
                obj={'model':'local-26','data':[{'embedding':VECTOR}]}
            else:
                ensure(self.path=='/rerank' and body['documents'] and body['top_n']>1,'bad rerank call')
                obj={'results':[dict(index=i,relevance_score=1./(i+1)) for i in range(len(body['documents']))]}
            data=json.dumps(obj).encode()
            self.send_response(200)
            self.send_header('Content-Type','application/json')
            self.send_header('Content-Length',str(len(data)))
            self.end_headers()
            self.wfile.write(data)
    with ThreadingHTTPServer((HOST,0),Handler) as server:
        t=threading.Thread(target=server.serve_forever,daemon=True)
        t.start()
        url=f'http://{HOST}:{server.server_port}'
        try: yield dict(SIFT_EMBED_MODEL='local-26',SIFT_EMBED_DIM='128',SIFT_EMBED_URL=url+'/embed',
                        SIFT_RERANK_MODEL='local-26',SIFT_RERANK_URL=url+'/rerank',
                        SIFT_EMBED_KEY='local-stub',SIFT_RERANK_KEY='local-stub'),calls
        finally:server.shutdown();t.join()

def imported(exe,store,exact_path):
    base=[exe,'--dir',store,'--ram-mib','512']
    rows=[]
    for i,(title,text) in enumerate(ROWS):
        row=dict(title=title,url=f'https://fixture.test/{i}',text=text,timestamp=1700000000+i,quality=.9,lang='ar' if i==3 else 'en')
        if not exact_path:row.update(embedding=VECTOR)
        rows.append(json.dumps(row,ensure_ascii=False))
    data=('\n'.join(rows)+'\n').encode()
    runenv={k:v for k,v in ENV.items() if k not in ('LD_PRELOAD','SIFT_BENCHMARK_EPOCH')}|dict(SIFT_EMBED_MODEL='local-26')
    flags=FLAGS+['--staged'] if exact_path else []
    r=json.loads(subprocess.check_output([*base,*flags,'import','-','--format','jsonl'],input=data,env=runenv,timeout=25))
    ensure(r['indexed']==len(rows),r)
    if exact_path:
        subprocess.check_output([*base,'atlas','refresh'],env=runenv,timeout=25)
        return [*base,*FLAGS[:2]]
    return base

def check(exe):
    with tempfile.TemporaryDirectory() as tmp:
        # Keep freshness weights deterministic across reader processes and
        # across wall-second boundaries during concurrent exact searches.
        library=Path(tmp)/'wallclock.so'
        source=Path(__file__).resolve().parent/'clock24.c'
        subprocess.run(['cc','-O2','-fPIC','-shared',source,'-o',library,'-ldl'],check=True)
        ENV.update(LD_PRELOAD=str(library),SIFT_BENCHMARK_EPOCH='1797379200')
        base=imported(exe,Path(tmp)/'exact',True)
        expected=exact(base)
        standard=imported(exe,Path(tmp)/'standard',False)
        with models() as (env,calls), running(standard,env) as port:
            for _ in range(3):
                data=single(port,'/api/search?q=solar')
                ensure(data['semantic'] and data['reranked'] and not data['warnings'],str(data)[:550])
                ensure(data['results'],'empty model reply')
            single(port,'/api/search?q=solar&lexical=true')
            ensure(calls==['/embed','/rerank']*3,calls)
        print(json.dumps(dict(binary_sha256=sha256(exe.read_bytes()).hexdigest(),
              persistent_clients=CLIENTS,requests=CLIENTS*ROUNDS,exact_queries=len(PROBES),
              auth_and_rate_limit=True,json_boundary=True,model_calls=len(calls),
              results_sha256=sha256(json.dumps(expected,sort_keys=True).encode()).hexdigest())),flush=True)
        return expected

if __name__=='__main__':
    previous=None
    if len(sys.argv)!=3:
        raise SystemExit(__doc__)
    for path in sys.argv[1:]:
        incoming=check(Path(path).resolve(strict=True))
        if previous is not None:ensure(incoming==previous,'prior/candidate result object mismatch')
        previous=incoming
