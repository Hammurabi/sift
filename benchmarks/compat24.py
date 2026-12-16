"""Measure legacy reader differences against a separate exact-position control.

Run with 0.21a writer, 0.24a reader, and 0.22a control paths, in that order.
The 0.24a binary only opens the existing 0.21a publication. This test permits
quoted lists to change and checks their top-ten agreement independently.
"""
from pathlib import Path
from hashlib import sha256
import json
import sys
import tempfile

sys.path.insert(0,str(Path(__file__).resolve().parent))
from reader_compat import populate, answers, runtime


def evaluate(old,new,control,root):
    def command(binary,store):
        return [binary,"--dir",root/store,"--balanced","--snapshot-swap","--ram-mib","512"]

    baseline=command(old,"old")
    reader=command(new,"old")
    exact=command(control,"full")+["--exact-phrases"]
    populate(baseline)
    populate(exact)
    report=dict(versions={k:sha256(p.read_bytes()).hexdigest() for k,p in zip(
        ("prior","current","control"),(old,new,control))})
    removed=(0,1,2999,3002,6000,8999)
    for phase in ("original","after_removals"):
        n=9000
        if phase=="after_removals":
            for base in (baseline,exact):
                for i in removed:
                    assert runtime["call"](base,"remove",f"https://example.test/{i}")["removed"]
                runtime["call"](base,"atlas","refresh")
            n-=len(removed)
        a,b,c=(list(answers(cmd,n)) for cmd in (baseline,reader,exact))
        assert len(a)==len(b)==len(c)==480

        def urls(row):
            return [r[1] for r in row["hits"]]

        changed=[]
        regressions=[]
        phrases=before=after=hits=prior_hits=current_hits=0
        for i,(prior,current,ref) in enumerate(zip(a,b,c,strict=True)):
            assert len({(r["q"],r["strict"]) for r in (prior,current,ref)})==1
            if '"' not in ref["q"]:
                assert prior==current
                continue
            phrases+=1
            if prior!=current:
                changed.append(i)
            gold=urls(ref)
            old_hits=len(set(gold)&set(urls(prior)))
            new_hits=len(set(gold)&set(urls(current)))
            if new_hits<old_hits or (urls(prior)==gold and urls(current)!=gold):
                regressions.append(i)
            before+=urls(prior)==gold
            after+=urls(current)==gold
            prior_hits+=old_hits
            current_hits+=new_hits
            hits+=len(gold)
        report[phase]=dict(documents=n,queries=len(a),unchanged_nonphrases=len(a)-phrases,
            phrases=phrases,changed_phrase_responses=changed,regressions=regressions,
            reference_hits=hits,prior_hits=prior_hits,current_hits=current_hits,
            prior_lists=before,current_lists=after)
    print(json.dumps(report,indent=2))
    assert not any(report[p]["regressions"] for p in ("original","after_removals"))


if __name__=="__main__":
    with tempfile.TemporaryDirectory() as work:
        evaluate(*(Path(p).resolve(strict=True) for p in sys.argv[1:]),Path(work))
