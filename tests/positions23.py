"""Linux loopback tests for the optional 0.23a source-fed reader.
Run python3 -I tests/positions23.py ./target/release/sift on Linux.
"""
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
from urllib.parse import urlencode

HERE = Path(__file__).resolve().parent
runtime = runpy.run_path(str(HERE / "runtime.py"))
capture = runpy.run_path(str(HERE / "ram_bootstrap.py"))["capture"]
ORIGIN = "https://example.test/"
FLAGS = ("--balanced", "--snapshot-swap")
WINDOW = 1024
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


def exercise(binary, root):
    base = [binary, "--dir", root/"snapshot", "--ram-mib", "512"]
    command(base, *FLAGS, "init")
    args = (*FLAGS, "--ram-positions-mib", "256", "serve", "--query-cache-mib", "0")
    wet = (*FLAGS, "--staged", "import", "-", "--format", "wet")
    replay = (*FLAGS, "--replay-positions", "import", "-", "--format", "wet")
    data = list(sample())
    n = len(data)
    original = b"".join(data)
    update = capture("deep", "New journal\n" + "Clouds over the mountains. " * 800 + EDIT, 2026)
    cases = probes()

    def audit(get):
        stats = ready(get, n)["atlas_reader"]
        require(stats["ram_positions"] and stats["exact_phrases"]
                and stats["unverified_pages"] == 0, stats)
        for q, paths in cases.items():
            found = query(get, q, True)
            require(sorted(found) == sorted(ORIGIN+p for p in paths), (q, found, paths))
        require(query(get, '"bristlecone saplings"', True, strict=True) == [ORIGIN+"strict"],
                "strict evidence missing")
        require(not query(get, quoted(TAIL), True, strict=True), "positions cannot prove literal excerpts")
        q = '"bristlecone saplings"'
        counter = '"solar wind tunnel"'
        verify = get("/api/verify", post=dict(q=q, counter_query=counter, lexical=True))
        require([h["url"] for h in verify["matches"]["results"]] == [ORIGIN+"strict"] and
                not verify["comparison"]["results"], "verification bypassed the RAM reader")
        for endpoint, body in (("context", dict(q=q)), ("research", dict(queries=[q, counter]))):
            page = get("/api/" + endpoint, post=dict(**body, lexical=True))
            require([s["url"] for s in page["sources"]] == [ORIGIN+"strict"],
                    ("missing published evidence", endpoint, page))

    def incomplete(get, missing):
        row = get("/api/search?" + urlencode(dict(q=quoted(EDIT), lexical="true")))
        require(row["partial"] and not row["phrase_exact"] and row["unverified_pages"] == missing
                and not row["results"], ("incomplete", missing, row))

    with runtime["server"](base, *args) as get:
        result = command(base, *wet, "--publish-pages", str(WINDOW), data=original)
        require(result["indexed"] == n, result)
        audit(get)
        changed = command(base, *wet, data=update)
        require(changed["updated"] == 1, changed)
        require(not query(get, quoted(DEEP), True), "stale body after recrawl")
        command(base, "atlas", "refresh")
        cases.update({quoted(DEEP): [], quoted(EDIT): ["deep"]})
        audit(get)
        require(command(base, "remove", ORIGIN+"hit")["removed"], "withdrawal failed")
        require(not query(get, '"cobalt zircon"', True), "withdrawn URL still visible")
        command(base, "--compact-atlas", "atlas", "refresh")
        n -= 1
        cases['"cobalt zircon"'] = []
        audit(get)
    check = command(base, "check")
    require(check["integrity"] == "ok" and check["draft_documents"] == n, check)
    command(base, *replay, data=original, fail=True)
    with runtime["server"](base, *args) as get:
        incomplete(get, n)
        require(command(base, *replay, data=original)["not_current"] == 2, "stale IDs replayable")
        incomplete(get, 1)
        require(command(base, *replay, data=update)["replayed"] == 1, "failed to restore recrawl")
        audit(get)
        command(base, *replay, data=original+update)
        audit(get)
    after = command(base, "check")
    require(check["draft_identity"] == after["draft_identity"], "replay modified snapshot")
    print(f"{len(cases)} phrase probes, {n} live pages, recrawl, withdrawal, compaction and cold replay passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        exercise(str(Path(sys.argv[1]).resolve()), Path(root))
