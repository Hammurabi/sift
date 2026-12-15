"""Reproduce the codec choice. No chat templates, added tokens or persistent WET cache."""
import base64
from collections import Counter
import gzip
import hashlib
import heapq
import json
from pathlib import Path
import runpy
import sys
from urllib.request import Request, urlopen

GPT_SHA = '446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d'
QWEN_SHA = '0962a705e31bbe4a227efd28017240ad97378a5aeb16ea0fa0b818048dda7315'
QWEN_PAT = r"(?i:'s|'t|'re|'ve|'m|'ll|'d)|[^\r\n\p{L}\p{N}]?[\p{L}\p{M}]+|\p{N}| ?[^\s\p{L}\p{M}\p{N}]+[\r\n]*|\s*[\r\n]+|\s+(?!\S)|\s+"
def download(url, sha=None):
    with urlopen(Request(url,headers={'User-Agent':'SIFT codec benchmark/1'}),timeout=90) as f:
        data=f.read(16000000)
    if sha and hashlib.sha256(data).hexdigest()!=sha: raise ValueError("vocabulary checksum mismatch")
    return data

def runtimes():
    import tiktoken
    from tiktoken_ext.openai_public import o200k_base
    for name,url,sha in [('oss','https://openaipublic.blob.core.windows.net/encodings/o200k_base.tiktoken',GPT_SHA),
                         ('qwen','https://huggingface.co/Qwen/Qwen4-35B-A3B/resolve/main/tiktoken.model',QWEN_SHA)]:
        data=download(url,sha)
        ranks={base64.b64decode(a):int(i) for a,i in (row.split() for row in data.splitlines())}
        pattern=QWEN_PAT if name=='qwen' else o200k_base()['pat_str']
        enc=tiktoken.Encoding(name=name,pat_str=pattern,mergeable_ranks=ranks,special_tokens={})
        print("VOCAB",name,sha,len(ranks),file=sys.stderr,flush=True)
        yield name,enc.encode_ordinary,enc.decode_bytes,len(ranks)

def book(train,n):
    counts=Counter(t for row in train for t in row)
    h=[(counts[i]*4096+max(1,round(2500000/(i+64))),i) for i in range(n)]
    heapq.heapify(h)
    nodes=[]
    while len(h)>1:
        (a,i),(b,j)=heapq.heappop(h),heapq.heappop(h)
        heapq.heappush(h,(a+b,n+len(nodes)))
        nodes.append((i,j))
    dp=[0]*(2*n-1)
    for k in reversed(range(len(nodes))):
        i,j=nodes[k];dp[i]=dp[j]=dp[n+k]+1
    assert min(dp[:n])>0 and max(dp[:n])<=31
    return bytes(dp[:n])

def webrows(count):
    web=runpy.run_path(str(Path(__file__).with_name("web.py")))
    from contextlib import redirect_stdout
    # Archive retry notices must not enter the JSON token reference stream.
    with redirect_stdout(sys.stderr):
        conn,resp=web["open_object"]()
    try:
        with gzip.GzipFile(fileobj=resp) as stream:
            seen=set()
            while len(seen)<count:
                if not (line:=stream.readline(8192)):break
                if not line.startswith(b"WARC/"):continue
                hdr={}
                for _ in range(100):
                    line=stream.readline(8192).strip()
                    if not line:break
                    key,_,value=line.partition(b":")
                    hdr[key.lower()]=value.strip()
                size=int(hdr[b"content-length"])
                if not 0<=size<=16*1024*1024:raise ValueError("unexpected WET length")
                payload=stream.read(size)
                if len(payload)!=size:raise EOFError
                if hdr.get(b"warc-type")!=b"conversion":continue
                url=hdr.get(b"warc-target-uri",b"").decode("utf8","replace")
                lines=payload.decode("utf8","replace").strip().splitlines()
                if not lines or not url.startswith(("https://","http://")):continue
                title=" ".join(lines[0].split())[:160]
                text=" ".join(" ".join(lines[1:]).split()).encode()[:600].decode("utf8","ignore")
                stamp=hashlib.sha256(text.encode()).digest()
                if len(text)<100 or not title or stamp in seen:continue
                seen.add(stamp)
                yield url,title,text
    finally:
        resp.close();conn.close()

def compare(groups,models):
    records={}
    for name,encode,decode,n in models:
        out={}
        for group,rows in groups.items():
            ids=[encode(s) for s in rows]
            assert all(decode(v)==s.encode() for s,v in zip(rows,ids))
            cut=len(ids)//2
            sizes=[]
            for train,test in [(ids[cut:],ids[:cut]),(ids[:cut],ids[cut:])]:
                lengths=book(train,n)
                sizes.extend(8+(sum(lengths[i] for i in v)+7)//8 for v in test)
            out[group]=sizes
            print('CODEC',json.dumps(dict(model=name,group=group,records=len(rows),raw=sum(len(x.encode()) for x in rows),
                tokens=sum(map(len,ids)),stored=sum(sizes),within192=sum(x<=192 for x in sizes))),flush=True)
        records[name]=out
    for group in groups:
        a,b=records['oss'][group],records['qwen'][group]
        print('PAIRED',group,'oss',sum(a),'qwen',sum(b),'best',sum(map(min,a,b)),flush=True)
    return records

def sentences():
    langs={"de":"German","es":"Spanish","ar":"Arabic","en":"English","tr":"Turkish","hi":"Hindi","ru":"Russian","ja":"Japanese","fr":"French","zh":"Chinese"}
    groups={}
    for code,name in sorted(langs.items()):
        url=f'https://raw.githubusercontent.com/UniversalDependencies/UD_{name}-PUD/master/{code}_pud-ud-test.conllu'
        raw=download(url).decode('utf8')
        groups[code]=[line[9:] for line in raw.splitlines() if line.startswith('# text = ')]
        assert len(groups[code])==1000
    return groups

def languages():
    samples=sentences()
    print('PUD SHA256',hashlib.sha256(json.dumps(samples,sort_keys=True).encode()).hexdigest())
    for name,encode,decode,n in runtimes():
        for code,rows in samples.items():
            ids=list(map(encode,rows))
            sizes=[]
            for i in range(2):
                lengths=book(ids[500:] if i==0 else ids[:500],n)
                for j in range(500*i,500*(i+1),4):
                    s=' '.join(rows[j:j+4])
                    seq=encode(s)
                    assert decode(seq)==s.encode()
                    sizes.append(8+(sum(lengths[k] for k in seq)+7)//8)
            print('LANG',name,code,len(sizes),sum(sizes),sum(x<=192 for x in sizes),flush=True)

def reference():
    """Stream independent ordinary token IDs into the native verifier."""
    for name,encode,_,_ in runtimes():
        if name=='qwen':
            break
    else:
        raise ValueError('missing Qwen4')
    for rows in sentences().values():
        for text in rows:
            print(json.dumps([text,encode(text)],ensure_ascii=True))
    for row in webrows(4096):
        for text in row:
            print(json.dumps([text,encode(text)],ensure_ascii=True))

if __name__=='__main__':
    if '--reference' in sys.argv:
        reference()
        sys.exit(0)
    if '--languages' in sys.argv:
        languages()
        sys.exit(0)
    rows=list(webrows(4096))
    assert len(rows)==4096
    groups=dict(zip(['url','title','excerpt'],zip(*rows)))
    compare(groups,runtimes())
