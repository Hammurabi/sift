"""Explain any v4 reader differences using the positional reference on synthetic pages.

python3 -I benchmarks/compat23.py prior/sift candidate/sift positional/sift
"""
from hashlib import sha256
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
from urllib.parse import urlencode

api = runpy.run_path(str(Path(__file__).with_name("reader_compat.py")))
runtime = api["runtime"]
probes = api["probes"]()


def reference(args):
    with runtime["server"](args, "serve", "--query-cache-mib", "0") as get:
        for strict in (False, True):
            for i, query in enumerate(probes):
                params = urlencode(dict(q=query, lexical="true", limit=10, offset=3 if i%4 == 1 else 0,
                                         evidence_only=str(strict).lower()))
                row = get("/api/search?" + params)
                assert not row["cached"]
                yield [r["url"] for r in row["results"]]


def exercise(prior, current, full, root):
    def base(binary):
        return [binary, "--dir", root/"snapshot", "--balanced", "--snapshot-swap", "--ram-mib", "512"]

    baseline = [full, "--dir", root/"control", "--ram-mib", "512"]
    # Reuse the exact deterministic stream from reader_compat on both writers.
    api["populate"](base(prior))
    source = api["fixture"]()
    res = subprocess.run([*baseline,"--staged","import","-","--format","wet"], input=source,
                         env=runtime["ENV"], capture_output=True, check=True, timeout=180)
    assert json.loads(res.stdout)["indexed"] == 9000
    report = dict(versions=[sha256(binary.read_bytes()).hexdigest() for binary in (prior,current,full)],
                  fixture_sha256=sha256(source).hexdigest())
    for phase in ("original","after_removals"):
        if phase == "after_removals":
            for i in (0, 1, 2999, 3002, 6000, 8999):
                for args in (base(prior),baseline):
                    assert runtime["call"](args, "remove", f"https://example.test/{i}")["removed"]
            runtime["call"](base(prior),"atlas","refresh")
        runtime["call"](baseline,"pack")
        n = 9000 if phase=="original" else 8994
        expected, actual = [list(api["answers"](base(binary),n)) for binary in (prior,current)]
        control = list(reference(baseline))
        assert len(expected)==len(actual)==len(control)==480
        changes = [i for i,(before,after) in enumerate(zip(expected,actual)) if before!=after]
        assert all(expected[i]["q"].startswith('"') for i in changes), "non-phrase changed"
        result = report[phase] = dict(pages=n, queries=len(actual), changed=changes,
                                       non_phrase_identical=sum(not x["q"].startswith('"') for x in actual))
        for mode,rows in (("prior",expected),("candidate",actual)):
            for strict in (False,True):
                selected = [i for i,x in enumerate(rows) if x["q"].startswith('"') and x["strict"]==strict]
                pairs = [(control[i],[hit[1] for hit in rows[i]["hits"]]) for i in selected]
                result[mode+("_strict" if strict else "")] = dict(queries=len(selected),
                    reference_hits=sum(len(a) for a,b in pairs),shared_hits=sum(len(set(a)&set(b)) for a,b in pairs),
                    identical_lists=sum(a==b for a,b in pairs),returned=sum(len(b) for a,b in pairs))
    print(json.dumps(report,indent=2))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        exercise(*(Path(arg).resolve(strict=True) for arg in sys.argv[1:]),Path(work))
