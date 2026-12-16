"""Differential test with the original 0.22a server on Linux. No network beyond loopback.

python3 -I benchmarks/compat25.py old/sift candidate/sift
"""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import random
import runpy
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
import replay25 as bench
from evaluate19 import require, search

exact = runpy.run_path(str(Path(__file__).resolve().parents[1]/"tests"/"exact22.py"))
command = exact["command"]
flags = exact["FLAGS"]
origin = exact["ORIGIN"]
words = ("dune granite valley castle rain orchard raven blue bell white gold silver jade frog maple "
         "river fig short red hills amber lunar iris dawn black northern leaf sparrow delta glow "
         "cedar yellow canyon island blossom spring copper silver cloud tunnel star horizon").split()


def population():
    # Clipped prefixes end within a multibyte word or inside a compound.
    rng = random.Random(238561)
    rows = []
    cases = ['"cafe creme brulee"', '"جامعة بغداد اليوم"', '"東京 大阪"', '"new york"',
             '"rareword closeword"', '"rareword endword"', '"echo echo echo echo"',
             'intitle:"weather report"', 'inurl:"travel log"', '"fieldend weather"',
             '"weather report" NOT "new york"', '"night glow" OR "silver dawn"',
             '"rareword closeword" AND "weather report"', '"dawn dawn dawn"', '"echo echo echo echo echo"',
             'rain maple', 'sparrow star', 'café', 'جامعة', 'tunnel', 'rareword', 'replacedword']
    for i in range(60):
        title = 'Weather report '+str(i)
        cut = 16384 if i % 3 == 0 else 1536
        head = 'CAFÉ—crème brûlée جامعة بغداد اليوم 東京 大阪 new york echo echo echo echo '
        head += ' '.join(rng.choices(words, k=cut//4))
        head = head.encode()[:cut-14].decode().rsplit(' ',1)[0]
        head += ' '*(cut-12-len(head.encode()))
        tail = ' '.join(rng.choices(words, k=147))
        body = head + ' rareword closeword caféüber ' + tail + ' endword fieldend'
        if i % 4 == 0:
            body = body.replace('rareword closeword', 'rareword endword')
        if i % 5 == 0:
            body = body.replace('rareword', 'مشتقاتها')
        rows.append(dict(title=title, url=origin+f"travel/log/{i}", text=body, lang="en",
                         timestamp=1700000000+i, quality=(.97,.6,.15)[i%3]))
        size = (2,3,4,8,12)[i%5]
        seq = tail.split()[19:19+size]
        cases.extend(['"'+' '.join(q)+'"' for q in (seq, seq[::-1])])
    return rows, list(dict.fromkeys(cases))


def collect(root, binary, path, n, compressed, cases):
    output = {}
    with bench.serve(root, binary, path, True) as (get, _):
        bench.ready(get, n, compressed)
        for strict in (False, True):
            for q in cases:
                page = search(get, q, strict)
                require(page["engine"] == "atlas-balanced" and page.get("phrase_exact") is True
                        and page.get("partial") is False, ("incomplete",q,page.get("warnings")))
                output[strict, q] = page["results"]
    return output


def compare(left, right):
    require(left.keys() == right.keys(), "missing query")
    for key, hits in left.items():
        if hits != right[key]:
            changed = {name for a,b in zip(hits,right[key]) for name in a.keys() | b.keys()
                       if a.get(name)!=b.get(name)}
            raise AssertionError((key, len(hits), len(right[key]), sorted(changed)))


def insert(base, rows):
    data = b''.join((json.dumps(r, ensure_ascii=False)+'\n').encode() for r in rows)
    report = command(base,*flags,"--staged","import","-","--format","jsonl","--tier","auto",data=data)
    command(base,"atlas","refresh")
    return report


def admission(root, new):
    base=[new,"--dir",root/"repetitive"]
    rows,_=population()
    changes=[r|dict(text="alpha beta "*12000+"reappearing word "+str(i),quality=.2)
             for i,r in enumerate(rows[:4])]
    require(insert(base,changes)["indexed"]==4,"repetitive input failed")
    wire=sum(p.stat().st_size for p in (root/"repetitive").rglob("atlas.sft"))
    require(0<wire<65536,"expected a very small frame")
    service=[*base,*flags[:2],"--emergency-read-only"]
    runtime=exact["runtime"]
    limited=subprocess.run([*service,"--reader-limit","1MiB","--bind",
                            f"127.0.0.1:{runtime['free_port']()}"],
                           capture_output=True,timeout=15,env=runtime["ENV"])
    require(limited.returncode>0 and b"--reader-limit" in limited.stderr,"missed temporary allocation")
    with runtime["server"](service,"--reader-limit","32MiB") as get:
        stats=get()["atlas_reader"]
        require(stats["tokens"]>96000 and stats["resident_bytes_estimate"]<1<<20,"invalid admission case")
        require(len(exact["query"](get,'"reappearing word"',True))==4,"missing reopened rows")
    return dict(frame_bytes=wire,tokens=stats["tokens"],resident=stats["resident_bytes_estimate"],
                denied_1mib=True,opened_32mib=True)


def check(root, old, new):
    bench.prepare_clock(root)
    rows, cases = population()
    n = len(rows)
    base = lambda exe, codec: [exe, "--dir", root/codec, "--ram-mib","512"]
    for exe, codec in ((old,"v5"),(new,"v6")):
        require(insert(base(exe,codec), rows)["indexed"] == n,"population failed")
    require(any(p.read_bytes().startswith(b"SIFT-X6\0") for p in (root/"v6").rglob("atlas.sft")),
            "v6 file missing")
    command(base(old,"v6"),"check",fail=True)
    command(base(new,"v4"),*flags[:2],"init")
    command(base(new,"v4"),*flags,"search","--lexical","jade",fail=True)
    update = dict(rows[17], timestamp=1770000000, text="Golden grove replacedword fieldend")
    del rows
    summary = {}
    for state in ("initial","compacted"):
        if state == "compacted":
            for codec in ("v5","v6"):
                store = base(new,codec)
                require(insert(store,[update])["updated"] == 1,"update failed")
                require(command(store,"remove",origin+"travel/log/24")["removed"], "removal failed")
                pub = command(store,"--compact-atlas","atlas","refresh")
                require(pub["compacted_buckets"] > 0,"merge required")
            n -= 1
        ref = collect(root,old,root/"v5",n,False,cases)
        require(bool(ref[False,"replacedword"]) == (state=="compacted"),"wrong update result")
        for exe, codec in ((new,"v5"),(new,"v6"),(new,"v6")):
            compare(ref,collect(root,exe,root/codec,n,codec=="v6",cases))
        hits = sum(map(len, ref.values()))
        require(hits>0 and sum(not v for v in ref.values())>0, "missing positive or negative examples")
        summary[state]=dict(queries=len(ref),hits=hits,nonempty=sum(map(bool,ref.values())),
                            results_sha256=sha256(json.dumps(list(ref.values()),sort_keys=True).encode()).hexdigest())
    return dict(binaries={k:sha256(p.read_bytes()).hexdigest() for k,p in (("prior",old),("current",new))},
                queries_per_mode=len(cases),compared=["v5","v6","v6_restarted"],full_result_objects=True,
                old_rejects_v6=True,compact_rejects_exact=True,rounds=summary,admission=admission(root,new))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old",type=Path)
    parser.add_argument("new",type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        print(json.dumps(check(Path(work), args.old.resolve(),args.new.resolve()),indent=2))
