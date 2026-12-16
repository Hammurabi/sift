"""Synthetic source-free reopen, adjacency and retirement checks for rolling stores."""
from pathlib import Path
import json
import random
import runpy
import subprocess
import sys
import tempfile
from urllib.parse import urlencode

HERE=Path(__file__).resolve().parent
runtime=runpy.run_path(str(HERE/"runtime.py"))
capture=runpy.run_path(str(HERE/"ram_bootstrap.py"))["capture"]
origin="https://example.test/"
flags=["--balanced","--snapshot-swap"]
count=1400


def word(i):
    return "xy"+''.join(chr(97+(i//x)%26) for x in [676,26,1])+"um"


def build():
    rng=random.Random(124)
    vocab=[word(i) for i in range(510)]
    samples={}
    data=bytearray()
    for i in range(count):
        lead=" ".join(rng.choices(vocab,k=216))
        # Neither the title nor a clipped display can supply these occurrences.
        tail=" ".join(rng.choices(vocab,k=40))
        target="silent mountain" if i%7 else "silent distant mountain"
        tail+=" "+(target+" ")*3
        text=f"Bulletin {i}\n{lead} {tail}"
        data.extend(capture(str(i),text))
        samples[i]=text.lower().split()
    docs={"cafe":"CAFÉ—crème. Echo echo echo.",
          "negative":"Solar wind then a separate wind tunnel.",
          "intro":"No connection between fields. Solitary coda",
          "long":"Journal\nPrairie lantern autumn voyage windward lagoon lunar delta polar compass amber frost",
          "rtl":"جامعة بغداد اليوم تجربة جديدة"}
    for path,text in docs.items():
        data.extend(capture(path,text))
    return bytes(data),samples,len(docs)+count


def exercise(binary,root):
    base=[binary,"--dir",root,*flags]
    def call(*args,body=b""):
        return json.loads(subprocess.check_output([*base,*args],input=body,env=runtime["ENV"],timeout=120))
    payload,records,n=build()
    assert call("--ram-bootstrap","--staged","import","-","--format","wet","--tier","auto",
                body=payload)["indexed"]==n
    del payload
    check=call("check")
    assert check["integrity"]=="ok" and check["draft_documents"]==n

    def snapshot(get,n):
        def synced(row):
            a=row["atlas"]
            r=row.get("atlas_reader") or {}
            return not a["pending_ranges"] and r.get("documents")==n and r["publication"]==a["publication"]
        return runtime["wait_until"](get,synced,"reader",90)["atlas_reader"]

    def hits(get,s):
        response=get("/api/search?"+urlencode({"lexical":"true","q":'"'+s+'"'}))
        assert response["engine"]=="atlas-balanced" and not response.get("cached")
        return [r["url"][len(origin):] for r in response["results"]]

    def probe(get):
        for phrase,wanted in [
                ("cafe creme",["cafe"]), ("echo echo echo",["cafe"]),
                ("echo echo echo echo",[]), ("solar wind tunnel",[]),
                ("coda no",[]),("جامعة بغداد اليوم",["rtl"]),
                ("prairie lantern autumn voyage windward lagoon lunar delta polar compass amber frost",["long"])]:
            assert hits(get,phrase)==wanted,phrase
        # The independent ground truth comes from the source sequence.
        checks={}
        for i in range(120):
            for k in (2,3,6):
                q=records[i][220:220+k]
                phrase=" ".join(q)
                rows=hits(get,phrase)
                for path in rows:
                    words=records[int(path)]
                    assert any(words[j:j+k]==q for j in range(len(words)-k+1)), (phrase,path)
                checks[phrase]=rows
        return checks

    serve=runtime["server"]
    options=["serve","--query-cache-mib","0"]
    with serve(base,*options) as get:
        stats=snapshot(get,n)
        assert stats["supplement_pair_rows"]>0,stats
        first=probe(get)
        assert any(first.values())
    # The server context kills the process and waits for exit.
    with serve(base,*options) as get:
        assert snapshot(get,n)["order_bytes"]==stats["order_bytes"]
        assert first==probe(get)
        removed=next(rows[0] for rows in first.values() if rows)
        assert call("remove",origin+removed)["removed"]==1
        assert all(removed not in hits(get,q) for q,urls in first.items() if removed in urls)
        call("--compact-atlas","atlas","refresh")
        snapshot(get,n-1)
        after=probe(get)
        assert not any(removed in urls for urls in after.values())
        assert all(after[q]==urls for q,urls in first.items() if removed not in urls)
    with serve(base,*options) as get:
        snapshot(get,n-1)
        assert after==probe(get)
    assert call("check")["draft_documents"]==n-1
    print(json.dumps(dict(documents=n,probes=len(first),order_bytes=stats["order_bytes"],
        extra=stats["supplement_pair_rows"],positive=sum(bool(r) for r in first.values()),
        restarts=2,compactions=1)))


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as work:
        exercise(Path(sys.argv[1]).resolve(strict=True),Path(work))
