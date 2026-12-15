"""Two conflicting channels, hard query constraints and a fitted response."""
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


def exercise(root):
    binary = Path(sys.argv[1]).resolve(strict=True)
    env = {k:v for k,v in os.environ.items() if not k.startswith("SIFT_")}
    home = root/"idx"
    x = [1.]*128
    a,b = "https://alpha.example/lex", "https://beta.example/sem"
    data = [dict(url=a,title="Widget5090",text="switch gear widget",embedding=[-1.]*128,quality=0.1),
            dict(url=b,title="Alternative",text="different topic",embedding=x,quality=1.)]

    def cli(*args, stdin=None, **flags):
        proc = subprocess.run([binary,"--dir",home,*args],input=stdin,capture_output=True,env=env|flags,
                              timeout=60)
        assert proc.returncode == 0, proc.stderr
        return json.loads(proc.stdout)

    def query(q,mode="adaptive", **settings):
        return cli("search",q,"--vector",json.dumps(x),SIFT_FUSION=mode,**settings)

    assert cli("import","-",stdin="\n".join(map(json.dumps,data)).encode())["indexed"] == 2
    cli("pack")
    base = query("Widget5090",mode="equal")
    assert base["results"][0]["url"] == b and "fusion" not in base
    exact = query("Widget5090")
    assert exact["results"][0]["url"] == a and exact["fusion"]["intent"] == "identifier"
    assert query("widget")["results"][0]["url"] == a
    assert query("why is this missing")["fusion"]["intent"] == "question"
    assert query("ما هي الطاقة")["fusion"]["intent"] == "question"
    for q in ('intitle:Widget5090', '"switch gear"', 'widget -topic',
              'widget site:alpha.example', 'widget AND gear'):
        assert [r["url"] for r in query(q)["results"]] == [a], q

    train, held, output = [root/f for f in ("train.jsonl","held.jsonl","model.json")]
    for path, q in [(train,"widget"), (held,"switch")]:
        path.write_text(json.dumps(dict(q=q,vector=x,grades={b:1}))+"\n",encoding="utf8")
    command=[sys.executable,"-I",Path(__file__).resolve().parents[1]/"tools"/"fusion.py",
             binary,"--dir",home,"--training",train,"--holdout",held,"--output",output]
    report = json.loads(subprocess.check_output(command,env=env,timeout=90))
    assert report["ndcg10"]["fitted"] == 1 and report["ndcg10"]["adaptive"] < 1, report
    assert query("switch", SIFT_FUSION_MODEL=str(output))["results"][0]["url"] == b
    print("FUSION12", json.dumps(report))


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        exercise(Path(tmp))
