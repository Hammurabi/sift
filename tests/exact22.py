"""Offline phrase regression. Run python3 -I tests/exact22.py ./target/release/sift.

A private positional store and a rolling snapshot consume the same synthetic
WET stream. No network request leaves the loopback interface. Add --faults
on Linux with a C compiler to kill an append and inject storage failures.
"""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import runpy
import shutil
import signal
import subprocess
import sys
import tempfile
from urllib.parse import urlencode

HERE = Path(__file__).resolve().parent
runtime = runpy.run_path(str(HERE / "runtime.py"))
capture = runpy.run_path(str(HERE / "ram_bootstrap.py"))["capture"]
ORIGIN = "https://example.test/"
FLAGS = ("--balanced", "--snapshot-swap", "--exact-phrases")
WINDOW = 48
MISSES = 4097
LONG = "prairie lantern autumn voyage windward lagoon lunar delta polar compass amber frost"
DEEP = "amber lagoon survey beneath the ancient cedar canopy"
TAIL = "turquoise eclipse above the eastern plateau"
EDIT = "hidden violet passage from the southern observatory"


def quoted(s):
    return '"' + s + '"'


def sample():
    # The only true adjacency comes after more than 4,096 false candidates.
    # A gap of 64 tokens also fools a 64-bit cyclic position mask.
    for i in range(MISSES):
        pair = "cobalt shale zircon"
        if i % 11 == 0:
            pair = ("cobalt " + "shale " * 64 + "zircon stone ") * 2
        yield capture(str(i), f"Bulletin {i}\nResearch about {pair} at station {i}.")
    yield capture("hit", "Crystals\nLocal cobalt zircon observations.")
    yield capture("long", f"Expedition\n{LONG}")
    yield capture("broken", "Forecast\nSolar wind and a separate wind tunnel.")
    yield capture("repeat", "Repetition\nEcho echo echo echo marker.")
    yield capture("twice", "Comparison\nEcho echo rose rose marker.")
    yield capture("accent", "Lake report\nCAFÉ—crème, brûlée.")
    yield capture("arabic", "منشورات البحث\nدراسة في جامعة بغداد اليوم.")
    yield capture("fields", "Overture cadence\nA telescope followed the solitary coda")
    yield capture("blue/lagoon", "New discovery\nSalt crystals.")
    yield capture("strict", "Winter fieldwork\nThe bristlecone saplings survived.")
    # Keep these phrases beyond all 0.21a passage and excerpt lengths.
    yield capture("deep", "Journal\n" + "Wind velocity and rainfall. " * 800 + DEEP)
    yield capture("tail", "Archived\n" + "An older calendar. " * 960 + TAIL)


def probes():
    words = LONG.split()
    cases = {quoted(" ".join(words[:n])): ["long"] for n in (2, 3, 4, 8, 12)}
    cases.update({
        '"cobalt zircon"': ["hit"],
        '"zircon cobalt"': [],
        '"solar wind tunnel"': [],
        '"solar wind" AND "wind tunnel"': ["broken"],
        '"solar wind" NOT "wind tunnel"': [],
        '"echo echo"': ["repeat", "twice"],
        '"echo echo echo"': ["repeat"],
        '"echo echo echo echo"': ["repeat"],
        '"echo echo echo echo echo"': [],
        '"cafe creme brulee"': ["accent"],
        '"جامعة بغداد اليوم"': ["arabic"],
        '"coda overture"': [],  # last body token followed by first title token
        '"cadence https"': [],  # last title token followed by first URL token
        'intitle:"overture cadence"': ["fields"],
        'intitle:"bristlecone saplings"': [],
        'inurl:"blue lagoon"': ["blue/lagoon"],
        '"bristlecone saplings"': ["strict"],
        quoted(DEEP): ["deep"],
        quoted(TAIL): ["tail"],
        quoted(EDIT): [],
    })
    return cases


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def command(base, *args, data=b"", fail=False):
    p = subprocess.run([*base, *args], input=data, capture_output=True,
                       env=runtime["ENV"], timeout=180)
    require((p.returncode > 0 if fail else p.returncode == 0) and b"panicked" not in p.stderr,
            (args, p.returncode, p.stderr[-500:]))
    if not fail:
        return json.loads(p.stdout)


def query(get, q, snapshot, strict=False):
    params = dict(q=q, lexical="true", limit=10, evidence_only=str(strict).lower())
    page = get("/api/search?" + urlencode(params))
    require(page.get("cached") is False, ("unexpected result cache", q))
    if snapshot:
        require(page.get("engine") == "atlas-balanced" and page.get("partial") is False
                and page.get("phrase_exact") is True,
                (q, page.get("engine"), page.get("partial"), page.get("phrase_exact"), page.get("warnings")))
    if strict:
        for hit in page["results"]:
            proof = hit["evidence"]
            require(proof["spans_cover_query"] and proof["match_field"] == "body"
                    and proof["spans"], ("invalid literal evidence", q))
    return [hit["url"] for hit in page["results"]]


def ready(get, count):
    def synced(stats):
        a, r = stats["atlas"], stats.get("atlas_reader") or {}
        return (not a["pending_ranges"] and r.get("documents") == count
                and r.get("publication") == a["publication"] > 0)
    return runtime["wait_until"](get, synced, "exact publication", 60)


def audit(base, cases, snapshot):
    results = {}
    with runtime["server"](base, "serve", "--query-cache-mib", "0") as get:
        if snapshot:
            ready(get, command(base, "stats")["documents"])
        for q, paths in cases.items():
            actual = query(get, q, snapshot)
            expected = [ORIGIN + path for path in paths]
            require(sorted(actual) == sorted(expected), ("snapshot" if snapshot else "control", q, actual, expected))
            results[q] = actual
        strict = query(get, '"bristlecone saplings"', snapshot, strict=True)
        require(strict == [ORIGIN + "strict"], ("early literal evidence", strict))
        if snapshot:
            q = '"bristlecone saplings"'
            counter = '"solar wind tunnel"'
            verify = get("/api/verify", post=dict(q=q, counter_query=counter, lexical=True))
            require([h["url"] for h in verify["matches"]["results"]] == strict and
                    not verify["comparison"]["results"], "verification bypassed exact snapshots")
            for endpoint, body in (("context", dict(q=q)), ("research", dict(queries=[q, counter]))):
                page = get("/api/" + endpoint, post=dict(**body, lexical=True))
                require([s["url"] for s in page["sources"]] == strict,
                        ("missing published evidence", endpoint, page))
            require(not query(get, quoted(TAIL), snapshot, strict=True),
                    "a position outside the retained passage cannot prove a literal quote")
    return results


def interrupted(base, snapshot, root):
    require(sys.platform == "linux", "--faults requires Linux")
    library = root / "faults.so"
    subprocess.run(["cc", "-O2", "-fPIC", "-shared", HERE / "fault21.c", "-o", library, "-ldl"],
                   check=True, timeout=30)
    proof = root / "fault.log"
    identity = command(base, "check")["draft_identity"]
    args = (*FLAGS, "--staged", "import", "-", "--format", "wet", "--publish-pages", "32")
    data = capture("replay", "A new page\nThe ruby star reappears after recovery.")
    modes = ["append-kill", "preallocate", "quota", "partial", "sync"]
    for mode in modes:
        proof.write_bytes(b"")
        env = dict(runtime["ENV"], LD_PRELOAD=str(library), FAULT21_STORE=str(snapshot),
                   FAULT21_MODE=mode, FAULT21_PROOF=str(proof))
        p = subprocess.run([*base, *args], input=data, capture_output=True, timeout=30, env=env)
        killed = p.returncode == -signal.SIGKILL if mode == "append-kill" else p.returncode > 0
        require(proof.stat().st_size and killed and b"panicked" not in p.stderr,
                ("missed injected fault", mode, p.returncode, p.stderr[-500:]))
        require(command(base, "check")["draft_identity"] == identity, ("identity changed", mode))
    for additions in (1, 0):
        report = command(base, *args, data=data)
        require(report["indexed"] == additions and report["duplicate"] == 1-additions, report)
    check = command(base, "check")
    require(check["integrity"] == "ok" and check["draft_identity"] != identity, "failed to recover")
    require(len(list(snapshot.rglob("atlas.sft"))) == check["draft_files"], "orphan file after replay")
    with runtime["server"](base, "serve", "--query-cache-mib", "0") as get:
        ready(get, check["draft_documents"])
        require(query(get, '"ruby star reappears after recovery"', True) == [ORIGIN + "replay"],
                "missing replayed phrase")
    return modes


def exercise(binary, root, faults=False):
    full, snapshot = root / "positional", root / "rolling"
    def base(store):
        return [binary, "--dir", store, "--ram-mib", "512"]

    data = list(sample())
    count = len(data)
    source = root / "source.wet"
    source.write_bytes(b"".join(data))
    wet = ("--staged", "import", source, "--format", "wet")
    lossy = base(root / "legacy")
    command(lossy, *FLAGS[:2], "init")
    command(lossy, *FLAGS, "search", "--lexical", "zircon", fail=True)
    command(base(snapshot), *FLAGS, "init")
    for store, flags, options in ((full, (), ()), (snapshot, FLAGS, ("--publish-pages", str(WINDOW)))):
        row = command(base(store), *flags, *wet, *options)
        require(row["indexed"] == count and row["stop"] == "complete", row)
    windows = row["publications"]
    require(windows >= (count + WINDOW - 1) // WINDOW, ("missing publication", windows))
    source.unlink()
    command(base(full), "pack")
    check = command(base(snapshot), "check")
    require(check["integrity"] == "ok" and check["draft_documents"] == count, check)
    cases = probes()
    reference = audit(base(full), cases, False)
    first = audit(base(snapshot), cases, True)
    require(first == reference, "URL order differs from positional search")

    update = capture("deep", "New journal\n" + "Clouds over the mountains. " * 800 + EDIT, 2026)
    with runtime["server"](base(snapshot), "serve", "--query-cache-mib", "0") as get:
        ready(get, count)
        require(query(get, quoted(DEEP), True) == [ORIGIN + "deep"], "missing prior phrase")
        for store, flags in ((full, ()), (snapshot, FLAGS)):
            changed = command(base(store), *flags, "--staged", "import", "-", "--format", "wet", data=update)
            require(changed["updated"] == 1, changed)
        require(not query(get, quoted(DEEP), True), "superseded phrase remained visible")
        command(base(snapshot), "atlas", "refresh")
        ready(get, count)
        require(query(get, quoted(EDIT), True) == [ORIGIN + "deep"], "missing recrawl")
        for store in (full, snapshot):
            require(command(base(store), "remove", ORIGIN + "hit")["removed"], "withdrawal failed")
        require(not query(get, '"cobalt zircon"', True), "withdrawn phrase remained visible")
        result = command(base(snapshot), "--compact-atlas", "atlas", "refresh")
        require(result["compacted_buckets"] > 0, "missing compaction")
        ready(get, count - 1)
        require(query(get, quoted(TAIL), True) == [ORIGIN + "tail"], "compaction lost a tail phrase")
    cases.update({quoted(DEEP): [], quoted(EDIT): ["deep"], '"cobalt zircon"': []})
    command(base(full), "pack")
    after = audit(base(full), cases, False)
    require(audit(base(snapshot), cases, True) == after, "reopened rankings differ")
    reopened = command(base(snapshot), "check")
    require(reopened["integrity"] == "ok" and reopened["draft_documents"] == count-1
            and reopened["draft_identity"] != check["draft_identity"], "reopened identity mismatch")

    # This copy has no live processes. A modified payload must fail integrity validation.
    damaged = root / "damaged"
    shutil.copytree(snapshot, damaged)
    path = next(damaged.rglob("atlas.sft"))
    with path.open("r+b") as f:
        offset = path.stat().st_size // 2
        f.seek(offset)
        byte = f.read(1)[0]
        f.seek(offset)
        f.write(bytes([byte ^ 1]))
    command(base(damaged), "check", fail=True)
    injected = interrupted(base(snapshot), snapshot, root) if faults else []
    return dict(binary_sha256=sha256(binary.read_bytes()).hexdigest(), pages=count, injected=injected,
                initial_windows=windows, false_candidates=MISSES, queries_per_pass=len(cases),
                passes=2, strict_tail_refused=True, evidence_endpoints=3, recrawl=True, withdrawal=True, compaction=True, corruption_refused=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--faults", action="store_true")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        print(json.dumps(exercise(options.binary.resolve(strict=True), Path(work).resolve(), options.faults)))
