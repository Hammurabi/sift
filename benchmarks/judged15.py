"""Reproduce the paired SIFT retrieval evaluation on the BEIR SciFact test split.

Linux, Python 3.11+, standard library. See docs/judged15.md. No raw passages,
queries or per-query results are written to the report.
"""
import argparse
from collections import defaultdict
from contextlib import closing
import csv
from hashlib import sha256
import io
import json
from math import ceil, log2
import os
from pathlib import Path
import random
import re
import runpy
import select
import sqlite3
from statistics import fmean
import subprocess
import tempfile
import time
import unicodedata
import zipfile


ZIP_HASH = "536e14446a0ba56ed1398ab1055f39fe852686ecad24a6306c80c490fa8e0165"
# Same document order and query/qrel projection as measurements-0.12.json.
# Used as an integrity check for the fallback mirror only.
QREL_CHECK = "23abc55bf35901f08f29ce3d47eddab4569c173a5092e613b3496eac98b9b6e8"
FILES = ("corpus.jsonl", "queries.jsonl", "qrels/test.tsv")
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
STOP = set("""a an the and or not in into on for to from with by than of at is are was were
              be has have had as that this these which it its both there can may do does""".split())
WORD = re.compile(r"[^\W_]+")
TOP = 100
SEED = 15057


def require(ok, message):
    if not ok:
        raise ValueError(message)


def digest(value):
    return sha256(value).hexdigest()


def sources(archive):
    if archive:
        require(archive.stat().st_size <= 32 << 20, "oversize SciFact archive")
        raw = archive.read_bytes()
        require(digest(raw) == ZIP_HASH, "unexpected SciFact archive SHA-256")
        with zipfile.ZipFile(io.BytesIO(raw)) as z:
            return {k: z.read("scifact/" + k) for k in FILES}, {"source_sha256": ZIP_HASH}
    module = runpy.run_path(str(Path(__file__).with_name("suite") / "corpus.py"))
    try:
        parts, origin = module["science_files"]()
    except OSError as e:
        raise RuntimeError("BEIR download unavailable. Supply the original scifact.zip via --archive.") from e
    if "source_sha256" in origin:
        require(origin["source_sha256"] == ZIP_HASH, "unexpected SciFact archive SHA-256")
    else:
        require("mirror_checksums" in origin, "unverified SciFact source")
        # Corpus and query gzip checksums are pinned by science_files. Verify
        # the mirror's positive qrels against the historical test projection.
        ids = {str(json.loads(row)["_id"]): str(i)
               for i, row in enumerate(parts["corpus.jsonl"].splitlines(), 1)}
        labels = defaultdict(dict)
        for q, d, g in list(csv.reader(io.StringIO(parts["qrels/test.tsv"].decode()),
                                      delimiter="\t"))[1:]:
            if int(g) > 0:
                labels[q][ids[d]] = int(g)
        projected = []
        for row in map(json.loads, parts["queries.jsonl"].splitlines()):
            q = str(row["_id"])
            if q in labels:
                projected.append(dict(words=module["keywords"](row["text"]),
                                      relevant=dict(sorted(labels[q].items(), key=lambda x: int(x[0])))))
        # The older projection preserved TSV order inside each relevant map.
        def signature(rows):
            return digest((json.dumps(rows, ensure_ascii=False, separators=(",", ":")) + "\n").encode())
        if signature(projected) != QREL_CHECK:
            ordered = [dict(words=module["keywords"](r["text"]), relevant=labels[str(r["_id"])])
                       for r in map(json.loads, parts["queries.jsonl"].splitlines())
                       if str(r["_id"]) in labels]
            require(signature(ordered) == QREL_CHECK, "SciFact mirror qrels differ from pinned projection")
    return parts, origin


def request(text):
    tokens = WORD.findall(unicodedata.normalize("NFC", text).lower())
    terms = list(dict.fromkeys(t for t in tokens if len(t.encode()) <= 80 and t not in STOP))[:12]
    require(terms, "no terms after query normalization")
    # Change one word without selecting it from the index or consulting qrels.
    noisy = terms.copy()
    for i in sorted(range(len(terms)), key=lambda j: -len(terms[j])):
        word = terms[i]
        if len(word) < 4:
            continue
        swaps = sorted(range(1, len(word)-2), key=lambda x: abs(2*x+2-len(word)))
        for j in swaps:
            changed = word[:j] + word[j+1] + word[j] + word[j+2:]
            if changed not in terms and changed not in STOP:
                noisy[i] = changed
                return " OR ".join(terms), " OR ".join(noisy)
    # A very short query still gets a single deterministic insertion.
    noisy[0] += "x"
    return " OR ".join(terms), " OR ".join(noisy)


def prepare(parts, path, *, official=True):
    ids, seen = {}, set()
    adjusted = 0
    with path.open("w", encoding="utf-8", newline="\n") as out:
        for i, record in enumerate(map(json.loads, parts["corpus.jsonl"].splitlines()), 1):
            external = str(record["_id"])
            url = f"https://scifact.example/paper{i}"
            title, text = record["title"], record["text"]
            body_key = " ".join(text.split())
            # SIFT drops duplicate bodies across URLs. Keep every BEIR ID.
            if not body_key or body_key in seen:
                text += f" siftexternalpaper{i}"
                body_key = " ".join(text.split())
                adjusted += 1
            require(body_key not in seen, "colliding input documents")
            ids[url] = external
            seen.add(body_key)
            print(json.dumps(dict(url=url, title=title, text=text, timestamp=1700000000,
                                  lang="en", quality=0.5), ensure_ascii=False), file=out)
    known = set(ids.values())
    require(len(known) == len(ids), "duplicate external document ID")
    claims = {}
    for record in map(json.loads, parts["queries.jsonl"].splitlines()):
        key = str(record["_id"])
        require(key not in claims, "duplicate claim ID")
        claims[key] = record["text"]
    reader = csv.reader(io.StringIO(parts["qrels/test.tsv"].decode("utf-8")), delimiter="\t")
    require(len(next(reader)) == 3, "invalid BEIR qrel header")
    qrels = defaultdict(dict)
    for claim, external, gain in reader:
        require(claim in claims and external in known, "qrels refer to an unavailable record")
        require(gain == "1" and external not in qrels[claim], "expected unique binary positives")
        qrels[claim][external] = 1
    if official:
        require(len(ids) == 5183 and len(qrels) == 300, "unexpected SciFact dimensions")
    order = sorted(qrels)
    random.Random(SEED).shuffle(order)
    probes = [(*request(claims[k]), qrels[k]) for k in order]
    meta = dict(documents=len(ids), queries=len(probes), positives=sum(map(len, qrels.values())),
                duplicate_or_blank_bodies_adjusted=adjusted, input_sha256=digest(path.read_bytes()),
                data_sha256={k: digest(v) for k, v in parts.items()},
                probes_sha256=digest(json.dumps(probes, sort_keys=True).encode()))
    return ids, probes, meta


def scores(hits, labels):
    require(len(hits) <= TOP and len(hits) == len(set(hits)), "repeated or excessive results")
    ranks = [rank for rank, d in enumerate(hits, 1) if d in labels]
    ideal = sum(1 / log2(i+1) for i in range(1, min(10, len(labels))+1))
    return dict(ndcg10=sum(1 / log2(i+1) for i in ranks if i <= 10) / ideal,
                mrr100=1/ranks[0] if ranks else 0.0, recall100=len(ranks)/len(labels),
                success10=float(bool(ranks and ranks[0] <= 10)), empty=float(not hits))


def interval(current, baseline):
    diffs = [a["ndcg10"] - b["ndcg10"] for a, b in zip(current, baseline, strict=True)]
    rng = random.Random(SEED)
    values = sorted(fmean(rng.choices(diffs, k=len(diffs))) for _ in range(2000))
    return dict(delta=fmean(diffs), lower95=values[49], upper95=values[1949])


class Runner:
    """Collect Linux per-process rusage without timing a shell or tracing queries."""
    def __init__(self, exe, store, flags):
        self.base = [exe, "--dir", store]
        self.env = ENV | flags
        self.rss = self.blocks = 0
        self.cpu = 0.0
        self.times = []

    def call(self, *args, timeout=300):
        with os.fdopen(os.memfd_create("sift-report"), "w+b") as output, \
                os.fdopen(os.memfd_create("sift-log"), "w+b") as log:
            start = time.perf_counter()
            with subprocess.Popen([*self.base, *args], env=self.env, stdout=output,
                                  stderr=log, stdin=subprocess.DEVNULL) as p:
                # The kernel retains the child's accounting until wait4.
                pidfd = os.pidfd_open(p.pid)
                try:
                    wait = select.poll()
                    wait.register(pidfd, select.POLLIN)
                    if not wait.poll(timeout * 1000):
                        p.kill()
                        raise TimeoutError("SIFT exceeded the CLI time limit")
                    _, status, usage = os.wait4(p.pid, 0)
                    p.returncode = os.waitstatus_to_exitcode(status)
                finally:
                    os.close(pidfd)
            self.times.append(time.perf_counter()-start)
            self.rss = max(self.rss, usage.ru_maxrss)
            self.cpu += usage.ru_utime + usage.ru_stime
            self.blocks += usage.ru_oublock
            if p.returncode:
                log.seek(0)
                stage = "search" if "search" in args else "build"
                detail = "" if stage == "search" else log.read(512).decode("utf-8", errors="replace")
                raise RuntimeError(f"SIFT {stage} exited with code {p.returncode}. {detail}")
            output.seek(0)
            return json.load(output)

    def usage(self):
        return dict(wall_s=sum(self.times), cpu_s=self.cpu, peak_rss_kib=self.rss,
                    output_blocks=self.blocks, kernel_write_bytes=self.blocks*512)


def evaluate(exe, store, flags, ids, probes, variant):
    run = Runner(exe, store, flags)
    all_scores = []
    for pair in probes:
        reply = run.call("search", "--lexical", "--limit", str(TOP), "--", pair[variant], timeout=30)
        ranked = [ids[x["url"]] for x in reply["results"]]
        all_scores.append(scores(ranked, pair[2]))
    timings = sorted(run.times)
    report = {k: fmean(x[k] for x in all_scores) for k in all_scores[0]}
    report.update(run.usage(), queries=len(probes))
    report.update({f"p{q}_ms": 1000*timings[ceil(q*len(timings)/100)-1] for q in (50, 95, 99)})
    return all_scores, report


def storage(store, expected):
    path = store / "sift.sqlite3"
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        used = db.execute("SELECT (page_count-freelist_count)*page_size FROM "
                          "pragma_page_count(),pragma_freelist_count(),pragma_page_size()").fetchone()[0]
        identity = sha256()
        urls = set()
        prefixes = {}
        if db.execute("SELECT 1 FROM sqlite_schema WHERE name='url_prefixes'").fetchone():
            prefixes = dict(db.execute("SELECT id,prefix FROM url_prefixes"))
        for url, body in db.execute("SELECT url,digest FROM docs ORDER BY id"):
            if url.startswith("@"):
                code, path = url[1:].split("/", 1)
                url = prefixes[int(code)] + path
            urls.add(url)
            identity.update(url.encode() + b"\x00" + body)
        require(urls == set(expected), "indexed URL set changed")
    return dict(ordered_sha256=identity.hexdigest(), live_bytes=used, live_bpp=used/len(urls),
                directory_bytes=sum(p.stat().st_size for p in store.rglob("*") if p.is_file()))


def trial(exe, root, inputs, ids, probes):
    results, baselines = {}, {}
    anchor = None
    for name in ("full", "impact256", "wide14", "compiled15", "expanded15", "tail15"):
        store = root / ("compiled15" if name == "expanded15" else name)
        flags = {} if name in ("full", "impact256") else {"SIFT_CHAMPIONS": "1"}
        if name == "expanded15":
            flags["SIFT_EXPAND"] = "1"
        build = Runner(exe, store, {})
        if name == "tail15":
            detail = build.call("--impact", "--target-page-bytes", "256", "compile", inputs,
                                "--terms", "8192", "--tier", "auto", "--tail-terms", "57343",
                                "--supplement-bytes", "12000000", "--evidence-bytes", "0",
                                "--field-terms", "0", "--phrase-bytes", "0")["compiler"]
            require(detail["tail_terms"] > 0, "missing rare term blocks")
        elif name == "compiled15":
            build.call("--impact", "--target-page-bytes", "256", "compile", inputs,
                       "--terms", "8192", "--tier", "auto")
        elif name != "expanded15":
            writer = () if name == "full" else ("--impact", "--target-page-bytes",
                                                "512" if name == "wide14" else "256")
            build.call(*writer, "import", inputs, "--tier", "auto")
            build.call("pack")
            if name == "wide14":
                build.call("champions", root/"full", "--terms", "8192", "--keep", "2",
                           "--reference-scores", "--joint-bytes", "12000000",
                           "--phrase-bytes", "750000", "--evidence-bytes", "3145728")
        check = Runner(exe, store, {})
        require(check.call("check")["integrity"] == "ok", "integrity check failed")
        info = storage(store, ids)
        anchor = anchor or info["ordered_sha256"]
        require(info["ordered_sha256"] == anchor, "ordered corpus differs between stores")
        data = results[name] = dict(storage=info, flags=flags)
        if name == "tail15":
            data["compiler"] = detail
        if build.times:
            data["build"] = build.usage()
            data["build"]["docs_per_second"] = len(ids) / data["build"]["wall_s"]
        else:
            data["shares_store"] = "compiled15"
        for variant, kind in enumerate(("clean", "typo")):
            by_query, row = evaluate(exe, store, flags, ids, probes, variant)
            data[kind] = row
            if name == "full":
                baselines[kind] = by_query
            else:
                row["ndcg10_vs_full"] = interval(by_query, baselines[kind])
            if name == "compiled15":
                baselines["compact_"+kind] = by_query
            if name == "expanded15":
                row["ndcg10_vs_unexpanded"] = interval(by_query, baselines["compact_"+kind])
        print("JUDGED15_STAGE", name, flush=True)
    return results


def self_test():
    require(scores([], {"d": 1})["recall100"] == 0, "empty query")
    r = scores(["x", "d"], {"d": 1, "z": 1})
    require(r["mrr100"] == r["recall100"] == .5, "binary metrics")
    require(abs(r["ndcg10"] - 1/(log2(3)+1)) < 1e-12, "DCG normalization")
    require(interval([r], [r])["upper95"] == 0, "bootstrap")
    try:
        scores(["a", "a"], {"a": 1})
    except ValueError:
        pass
    else:
        raise AssertionError("duplicate IDs accepted")
    parts = dict.fromkeys(FILES)
    parts[FILES[0]] = b'{"_id":"a","text":"shared","title":"A"}\n{"_id":"b","text":"shared","title":"B"}'
    parts[FILES[1]] = b'{"_id":"1","text":"Reading about things"}'
    parts[FILES[2]] = b'query-id\tcorpus-id\tscore\n1\tb\t1\n'
    with tempfile.TemporaryDirectory() as folder:
        ids, probes, meta = prepare(parts, Path(folder)/"data", official=False)
        require(len(ids) == 2 and meta["duplicate_or_blank_bodies_adjusted"] == 1, "body handling")
        require(probes[0][0] != probes[0][1] and probes[0][2] == {"b": 1}, "qrel mapping")
    print("Paired SciFact evaluator checks passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?")
    parser.add_argument("--archive", type=Path, help="local original BEIR scifact.zip")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.binary:
        parser.error("provide a SIFT executable or --self-test")
    exe = args.binary.resolve(strict=True)
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    parts, origin = sources(args.archive)
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder).resolve()
        source = root/"input.jsonl"
        ids, probes, meta = prepare(parts, source)
        del parts
        runs = trial(exe, root, source, ids, probes)
    report = dict(dataset="BEIR/SciFact test", cpu=cpu, source=origin, meta=meta,
                  binary_sha256=digest(exe.read_bytes()), seed=SEED, runs=runs)
    print("JUDGED15", json.dumps(report, allow_nan=False, separators=(",", ":")), flush=True)


if __name__ == "__main__":
    main()
