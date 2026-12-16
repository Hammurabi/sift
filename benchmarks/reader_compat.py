"""Differential HTTP ranking regression using an immutable 0.19a input.

python3 -I benchmarks/reader_compat.py ./sift-019 ./sift
"""
from hashlib import sha256
import json
from pathlib import Path
import random
import runpy
import subprocess
import sys
import tempfile
from urllib.parse import urlencode

TESTS = Path(__file__).resolve().parents[1] / "tests"
runtime = runpy.run_path(str(TESTS / "runtime.py"))
capture = runpy.run_path(str(TESTS / "ram_bootstrap.py"))["capture"]
WORDS = ("alpha beta gamma delta south red blue energy science rain research science "
         "evidence climate zinc amber bridge market history train wind fire storage "
         "snow university politics team river glacier tide planet planet école "
         "مدرسة بغداد غيوم مطر جامعة محطة علمی भारत বাংলা").split()


def probes():
    rng = random.Random(2610)
    pairs = rng.sample(sorted({(a, b) for a in WORDS for b in WORDS if a != b}), 48)
    return [s for a, b in pairs for s in (
        a, f"{a} AND {b}", f"{a} OR {b}", f"{a} -{b}", f'"{a} {b}"')]


def fixture():
    rng = random.Random(2608)
    def row(i):
        tokens = rng.choices(WORDS, weights=[1/(j+1) for j in range(len(WORDS))],
                             k=34+i%23)
        return capture(str(i), f"Field trip {i}\n" + " ".join(tokens))
    return b"".join(row(i) for i in range(9000))


def populate(base):
    buf = fixture()
    result = json.loads(subprocess.check_output(
        [*base, "--ram-bootstrap", "--staged", "import", "-", "--format", "wet"],
        input=buf, env=runtime["ENV"], timeout=180))
    assert result["indexed"] == 9000 and result["bootstrap"]["report"]["files"] >= 3


def answers(base, count):
    with runtime["server"](base, "serve", "--query-cache-mib", "0") as get:
        runtime["wait_until"](get, lambda r: (r.get("atlas_reader") or {}).get("documents") == count,
                              "loaded generation")
        for strict in (False, True):
            for i, query in enumerate(probes()):
                params = urlencode(dict(q=query, lexical="true", limit=10, offset=3 if i%4 == 1 else 0,
                                         evidence_only=str(strict).lower()))
                page = get("/api/search?" + params)
                assert page.get("engine") == "atlas-balanced" and page.get("cached") is False
                yield dict(q=query, strict=strict, count=page["candidates"], partial=page["partial"],
                           more=page["has_more"], hits=[(hit["id"], hit["url"], hit.get("evidence"))
                                                        for hit in page["results"]])


def exercise(old, current, store):
    def base(binary):
        return [binary, "--dir", store, "--balanced", "--snapshot-swap", "--ram-mib", "512"]

    populate(base(old))
    report = dict(versions=[sha256(binary.read_bytes()).hexdigest() for binary in (old, current)])
    for phase in ("original", "after_removals"):
        if phase == "after_removals":
            for i in (0, 1, 2999, 3002, 6000, 8999):
                assert runtime["call"](base(old), "remove", f"https://example.test/{i}")["removed"]
            runtime["call"](base(old), "atlas", "refresh")
        count = 9000 if phase == "original" else 8994
        expected = list(answers(base(old), count))
        actual = list(answers(base(current), count))
        assert len(actual) == len(expected) == 480
        diffs = [i for i, (a, b) in enumerate(zip(expected, actual, strict=True)) if a != b]
        report[phase] = dict(queries=len(expected), changed=diffs, hits=sum(len(a["hits"]) for a in actual))
    print(json.dumps(report, indent=2))
    assert not report["original"]["changed"] and not report["after_removals"]["changed"]


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(sys.argv[2]).resolve(strict=True), Path(work))
