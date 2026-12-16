"""Offline differential regression for the two v6 implementations on Linux.

Run python3 -I benchmarks/compat26.py old/sift candidate/sift with a C compiler and zstd.
No input archive is kept. All readers open private directories on loopback.
"""
import argparse
from hashlib import sha256
import json
from pathlib import Path
import runpy
import signal
import sys
import subprocess
import tempfile
from urllib.parse import urlencode

sys.path.insert(0, str(Path(__file__).resolve().parent))
import replay26 as bench
from evaluate19 import require

exact = runpy.run_path(str(Path(__file__).resolve().parents[1]/"tests"/"exact22.py"))
capture, command = exact["capture"], exact["command"]
COUNT = 8_209
EDIT = 2_058
REMOVE = COUNT - 1
ORIGINAL = '"brackish lantern"'
REPLACEMENT = '"sapphire star returned"'
LATE = '"cobalt zircon"'
DEEP = '"polar compass summer rain"'
LONG = "an ancient coastal garden contained twelve rare flowers beneath the silent sky"
LANG = ("CAFÉ—crème brûlée", "جامعة بغداد اليوم", "東京 大阪 京都",
        "Книга зимнего солнца", "søndag blåbær", "किताब और नदी")
COUNTERS = ("candidates","has_more","window_limited","limit","offset","phrase_exact",
            "partial","warnings","engine","compressed_positions","exact_phrases")


def path(i):
    # URL-only matches outrank visible matches for this literal. A small
    # strict page must expand past its first group of lexical candidates.
    section = "proofseek/"*12 if i < 96 else "survey/"
    return f"travel/log/{section}p{i:05d}"


def stream():
    for i in range(COUNT):
        title = "Weather bulletin"
        common = f"orbit orbit amber orbit seed{i:05d}"
        adjacency = "cobalt zircon" if i == REMOVE else "cobalt shale zircon"
        if i >= 146 and i%4 == 1:
            # Identical length, term frequency, metadata and timestamp across
            # thousands of different bodies. ID must break every score tie.
            text = f"{title}\n{common} {adjacency} evenstar evenstar cloud fieldend"
            yield capture(path(i), text)
            continue
        if i%7 == 0:
            title = "Aurora bulletin"
        body = [title + "\n" + common, adjacency, LANG[(i//4)%len(LANG)],
                "echo "*(i%8+1), "maple "*(i%3+1)]
        if 96 <= i < 146:
            body.append("proofseek")
        if i%29 == 0:
            body.append("agate "*5)
        if i%997 == 0:
            body.append("azurite "*7)
        if i%13 == 0:
            body.append(LONG)
        if i == EDIT:
            body.append("brackish lantern")
        if i%313 == 0:
            body.extend(["wind river stone "*1200, "polar compass summer rain"])
        body.append("fieldend")
        yield capture(path(i), " ".join(body), 2021+i%5)


def cases():
    queries = ["evenstar", "orbit", "amber", "maple", "agate", "azurite", "proofseek",
               "absentword", ORIGINAL, REPLACEMENT, LATE, DEEP, '"zircon cobalt"',
               '"orbit orbit"', '"echo echo echo"', '"echo echo echo echo echo echo echo echo echo"',
               '"amber orbit"', '"cafe creme brulee"', '"fieldend weather"', '"bulletin https"',
               'intitle:"aurora bulletin"', 'intitle:evenstar', 'inurl:"travel log"', "inurl:proofseek",
               'inurl:survey AND intitle:weather', 'intitle:aurora NOT agate', 'orbit agate',
               'orbit AND amber AND maple', 'orbit AND agate AND azurite AND echo',
               'azurite OR agate', 'maple OR agate OR evenstar', 'amber NOT evenstar',
               'orbit -agate', 'agate OR agate', '(azurite OR echo) AND "amber orbit"',
               '(maple OR agate) NOT (azurite OR "echo echo echo")',
               '("cobalt shale" AND maple) OR evenstar', 'evenstar AND "evenstar evenstar"',
               'orbit AND orbit', 'orbit OR orbit OR agate', 'absentword OR azurite',
               '"echo echo" NOT "echo echo echo"']
    queries += ['"'+s+'"' for s in LANG]
    queries += ['"'+" ".join(LONG.split()[:n])+'"' for n in (4,8,12)]
    queries += [f"seed{i:05d}" for i in (0, EDIT, 2736, 2737, 4096, 5473, 5474, REMOVE)]
    for strict in (False, True):
        for q in queries:
            yield q, strict, 0, 10
        for q in ("evenstar","orbit","proofseek","agate","amber NOT evenstar","maple OR agate"):
            for offset, limit in ((1,1),(15,7),(31,16),(127,33),(999,10),(1000,100)):
                yield q, strict, offset, limit


def response(get, spec):
    q, strict, offset, limit = spec
    params = dict(q=q, lexical="true", evidence_only=str(strict).lower(), evidence="true",
                  offset=offset, limit=limit)
    page = get("/api/search?" + urlencode(params))
    require(page["cached"] is False and page["engine"]=="atlas-balanced" and
            page.get("partial") is False and page.get("phrase_exact") is True and
            page["offset"]==offset and page["limit"]==limit, f"incomplete response {spec!r}")
    return {k:page[k] for k in (*COUNTERS,"results")}


def validate(get, queries, phase, expected=None):
    rows = {}
    for spec in queries:
        page = response(get, spec)
        if expected is not None and expected[spec] != page:
            diff = [k for k in page if page[k] != expected[spec][k]]
            raise AssertionError((phase,spec,diff))
        rows[spec] = page
    def hits(q, strict=False):
        return rows[q,strict,0,10]["results"]
    tied = hits("evenstar")
    require(len(tied)==10 and len({h["score"] for h in tied})==1 and
            [h["id"] for h in tied]==sorted(h["id"] for h in tied), "missing stable-ID ties")
    require(hits("proofseek",True) and not {r["url"] for r in hits("proofseek")} &
            {r["url"] for r in hits("proofseek",True)}, "strict expansion not exercised")
    require(hits(DEEP) and not hits(DEEP,True), "deep occurrence or evidence error")
    require(not hits('"fieldend weather"') and not hits('"bulletin https"'), "field crossover")
    require(bool(hits(ORIGINAL)) == (phase=="initial") and
            bool(hits(REPLACEMENT)) == (phase!="initial") and
            bool(hits(LATE)) == (phase in ("initial","edited")), "stale or missing result")
    return rows


def files(store):
    payloads = sorted(p.read_bytes() for p in store.rglob("atlas.sft"))
    require(payloads, "missing snapshot data")
    return payloads


def payload(frame):
    """Read canonical v6 fields, excluding compressed metadata lengths and the final checksum."""
    require(frame[:8]==b"SIFT-X6\0", "wrong disk version")
    at=24
    def number():
        nonlocal at
        value=0
        for bits in range(0,35,7):
            byte=frame[at]
            at+=1
            value |= (byte&127)<<bits
            if byte<128:
                return value
        raise ValueError("invalid snapshot size")
    size, packed = number(),number()
    metadata=subprocess.check_output(["zstd","-qdc"],input=frame[at:at+packed])
    require(len(metadata)==size,"invalid metadata length")
    return frame[:24],metadata,frame[at+packed:-32]


def digest(value):
    return sha256(json.dumps(value,sort_keys=True,allow_nan=False,separators=(",",":")).encode()).hexdigest()


def check(root, old, new):
    bench.prepare_clock(root)
    binaries = {"prior":old,"current":new}
    queries = list(cases())
    require(len(set(queries))==len(queries),"duplicate probe")
    source = b"".join(stream())
    report = dict(source_sha256=sha256(source).hexdigest(), pages=COUNT, reader_epoch=bench.EPOCH,
                  versions={name:sha256(exe.read_bytes()).hexdigest() for name,exe in binaries.items()},
                  queries_per_phase=len(queries), counters=COUNTERS, phases={})
    def base(role):
        return [binaries[role],"--dir",root/role,"--ram-mib","4096"]
    for role in binaries:
        row = command(base(role),*bench.WRITE,"--staged","import","-","--format","wet",
                      "--tier","auto","--publish-pages","20000",data=source)
        require(row["indexed"]==COUNT and row["publications"]>=1, "failed to index all pages")
    del source
    raw, new_frames = files(root/"prior"),files(root/"current")
    old_payloads=sorted(map(payload,raw))
    require(len(raw)>=2 and old_payloads==sorted(map(payload,new_frames)),
            "v6 header, decoded metadata or compressed body mismatch")
    old_size,new_size=sum(map(len,raw)),sum(map(len,new_frames))
    require(new_size<=old_size,"snapshot grew")
    report.update(initial_files=len(raw), identical_frames=raw==new_frames,
                  identical_decoded_metadata=True, identical_body_frames=True,
                  prior_bytes=old_size, current_bytes=new_size,
                  initial_payloads_sha256=digest([[sha256(b).hexdigest() for b in fields]
                                                 for fields in old_payloads]))
    del raw,new_frames,old_payloads

    traces = {}
    for role, exe in binaries.items():
        with bench.serve(root,exe,root/role,True) as (get,_):
            for phase in ("initial","edited","removed","compacted"):
                if phase=="edited":
                    patch = capture(path(EDIT),"New journal\nSapphire star returned",2026)
                    update = command(base(role),*bench.WRITE,"--staged","import","-","--format","wet",data=patch)
                    require(update["updated"]==1,"edit failed")
                    require(not response(get,(ORIGINAL,False,0,10))["results"],"superseded page visible")
                    command(base(role),"atlas","refresh")
                elif phase=="removed":
                    require(command(base(role),"remove",exact["ORIGIN"]+path(REMOVE))["removed"],"remove failed")
                    require(not response(get,(LATE,False,0,10))["results"],"deleted page visible")
                    command(base(role),"atlas","refresh")
                elif phase=="compacted":
                    pub=command(base(role),"--compact-atlas","atlas","refresh")
                    require(pub["compacted_buckets"]>0,"expected a replacement range")
                n=COUNT-int(phase in ("removed","compacted"))
                status=bench.reader(get,n)
                result=validate(get,queries,phase,traces.get(phase))
                if role=="prior":
                    traces[phase]=result
                    report["phases"][phase]=dict(pages=n,tokens=status["tokens"],
                        hits=sum(len(v["results"]) for v in result.values()),
                        answers_sha256=digest(list(result.values())))
                require(status["tokens"]==report["phases"][phase]["tokens"],"token count disagreement")

    report["reads"]=[]
    for store in binaries:
        for reader, exe in binaries.items():
            inspection=command([exe,"--dir",root/store],"check")
            require(inspection["integrity"]=="ok" and inspection["draft_documents"]==COUNT-1 and
                    inspection["draft_identity"]==report.setdefault("identity",inspection["draft_identity"]),
                    "cross-read integrity mismatch")
            with bench.serve(root,exe,root/store,True) as (get,_):
                bench.reader(get,COUNT-1)
                validate(get,queries,"compacted",traces["compacted"])
                report["reads"].append(dict(store=store,reader=reader))
    report.update(partial=0, full_hit_objects_equal=True, matching_counters=True)
    return report


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prior",type=Path)
    parser.add_argument("candidate",type=Path)
    args=parser.parse_args()
    def timeout(_signal, _frame):
        raise TimeoutError("v6 differential test exceeded three minutes")
    signal.signal(signal.SIGALRM,timeout)
    signal.alarm(180)
    try:
        with tempfile.TemporaryDirectory() as directory:
            print(json.dumps(check(Path(directory),args.prior.resolve(strict=True),
                                   args.candidate.resolve(strict=True)),indent=2))
    finally:
        signal.alarm(0)
