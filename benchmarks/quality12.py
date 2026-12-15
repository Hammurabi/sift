"""Held-out source recovery and ranking agreement over real SIFT HTTP responses.

Linux and Python 3.12, standard library. See docs/quality12.md for the inputs.
Only aggregate measurements and hashes are emitted. Fixture text stays local.
"""
from collections import Counter, defaultdict
from contextlib import closing, contextmanager
from hashlib import sha256
import argparse
import http.client
import json
from math import ceil, log2
import os
from pathlib import Path
import random
import re
import secrets
import socket
import subprocess
import sys
import tempfile
from time import monotonic, sleep

ROOT = Path(__file__).resolve().parents[1]
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
HOST = "127.0.0.1"
TRAIN = 2000
TEST = 16000
KINDS = ("numeric", "single", "union", "phrase", "conjunction")
QUOTA = 2000
STOP = set("""the for are was were and but not near from that its with have how can has this
your you our into they their what which more all about will other any his she her https www
example source catalog record""".split())


def digest(path):
    with path.open("rb") as fp:
        h = sha256()
        while chunk := fp.read(1 << 20):
            h.update(chunk)
        return h.hexdigest()


def lines_hash(rows):
    return sha256(json.dumps(rows, separators=(",", ":")).encode()).hexdigest()


def fixture(folder, dataset):
    meta = json.loads((folder / "meta.json").read_bytes())
    source = folder / "docs.tsv"
    if meta["dataset"] != dataset or digest(source) != meta["docs_sha256"]:
        raise ValueError("unexpected fixture or hash mismatch")
    bodies = []
    with source.open(encoding="utf8") as fp:
        for i, line in enumerate(fp, 1):
            doc, _, _, body = line.rstrip("\n").split("\t")
            if int(doc) != i or not body:
                raise ValueError("invalid fixture")
            bodies.append(body)
            if dataset == "web" and i == TRAIN + TEST:
                break
    if len(bodies) != (TRAIN + TEST if dataset == "web" else meta["documents"]):
        raise ValueError("expected 18,000 web passages and the complete optional Arabic fixture")
    return meta, bodies


def identity(query):
    return tuple(sorted(set(re.findall(r"[^\W_]+", query.lower())) - {"or", "and", "not"}))


def useful(word):
    return 3 <= len(word) <= 32 and word.isascii() and word.isalpha() and word not in STOP


def offers(kind, text, freq, rng):
    words = text.split()
    positions = [i for i, w in enumerate(words) if useful(w)]
    if not positions:
        return
    if kind == "numeric":
        numbers = [i for i, w in enumerate(words) if w.isascii() and w.isdigit() and 2 <= len(w) <= 12]
        rng.shuffle(numbers)
        for i in numbers:
            j = min(positions, key=lambda k: abs(i-k))
            if abs(j-i) <= 8:
                yield " ".join(words[k] for k in sorted((i, j)))
    elif kind == "phrase":
        choices = [i for i in range(len(words)-2)
                   if all(w.isascii() and w.isalpha() and len(w)<=32 for w in words[i:i+3])
                   and sum(useful(w) for w in words[i:i+3]) >= 2]
        rng.shuffle(choices)
        for i in choices:
            yield '"' + " ".join(words[i:i+3]) + '"'
    else:
        keys = list(dict.fromkeys(words[i] for i in positions))
        rng.shuffle(keys)
        if kind == "single":
            yield from (w for w in keys if 2 <= freq[w] <= 48)
        else:
            if kind == "union":
                keys = [w for w in keys if freq[w] <= 20]
            for i in range(0, len(keys)-1, 2):
                yield (" OR " if kind == "union" else " ").join(keys[i:i+2])


def probes(train, test, quota=QUOTA, train_count=512):
    # The holdout documents do not enter the teacher. Keep one query per
    # held-out source and prevent token-set collisions across every group.
    rng = random.Random(120410)
    seen = set()
    lessons = []
    for body in train:
        for q in offers("conjunction", body, {}, rng):
            if identity(q) not in seen:
                lessons.append(q)
                seen.add(identity(q))
                break
        if len(lessons) == train_count:
            break
    if len(lessons) != train_count:
        raise ValueError("insufficient teacher queries")
    freq = Counter()
    for body in test:
        freq.update({w for w in body.split() if useful(w)})
    order = list(range(len(test)))
    used = set()
    held = []
    for kind in KINDS:
        rng.shuffle(order)
        count = 0
        for i in order:
            if i in used:
                continue
            for q in offers(kind, test[i], freq, rng):
                key = identity(q)
                if key and key not in seen:
                    held.append((kind, q, (i + 1,)))
                    used.add(i)
                    seen.add(key)
                    count += 1
                    break
            if count == quota:
                break
        if count != quota:
            raise RuntimeError(f"only {count} suitable {kind} queries")
    return lessons, held


def write_docs(path, bodies, lang_start):
    with path.open("w", encoding="utf8", newline="\n") as stream:
        for i, text in enumerate(bodies, 1):
            # Prefix all generated URL IDs to keep bare numeric terms out of URLs.
            row = dict(url=f"https://catalog.example/source{i}", title="record", text=text,
                       lang="ar" if i >= lang_start else "en", timestamp=4102444800, tier="auto")
            print(json.dumps(row, ensure_ascii=False, separators=(",", ":")), file=stream)


def prepare(args, tmp):
    meta, web = fixture(args.web, "web")
    train, test = web[:TRAIN], web[TRAIN:]
    lessons, held = probes(train, test)
    sources = {"web": meta["docs_sha256"]}
    if args.arabic:
        ar, more = fixture(args.arabic, "arabic")
        qpath = args.arabic / "queries.json"
        if len(more) != 240 or digest(qpath) != ar["queries_sha256"]:
            raise ValueError("wrong XQuAD fixture")
        sources.update(arabic=ar["docs_sha256"], questions=ar["queries_sha256"])
        labels = defaultdict(set)
        for q in json.loads(qpath.read_bytes()):
            query = " OR ".join(q["words"])
            for i, gain in q["relevant"].items():
                if not 1 <= int(i) <= len(more) or gain != 1:
                    raise ValueError("unexpected XQuAD judgment")
                labels[query].add(TEST + int(i))
        held += [("arabic", q, tuple(sorted(ids))) for q, ids in labels.items()]
        test.extend(more)
    if len(set(train + test)) != TRAIN + len(test):
        raise ValueError("duplicate passages in training and evaluation data")
    if set(map(identity, lessons)) & {identity(q) for _, q, _ in held}:
        raise ValueError("train and test overlap")
    random.Random(120411).shuffle(held)
    write_docs(tmp/"train.jsonl", train, TRAIN+1)
    write_docs(tmp/"test.jsonl", test, TEST+1)
    for name, queries in [("train", lessons), ("held", [q for _, q, _ in held])]:
        (tmp/f"{name}.txt").write_text("\n".join(queries)+"\n", encoding="utf8", newline="\n")
    return held, dict(input_hashes=sources, train_queries=len(lessons), train_docs=TRAIN,
                      train_inputs_sha256=digest(tmp/"train.jsonl"), train_queries_sha256=lines_hash(lessons),
                      queries=len(held), split=dict(Counter(kind for kind, _, _ in held)),
                      docs=len(test), test_inputs_sha256=digest(tmp/"test.jsonl"),
                      test_queries_sha256=lines_hash(held))


def build(exe, home, inputs, count, flags=(), env=ENV):
    def call(*args):
        return json.loads(subprocess.check_output([exe, "--dir", home, *args], env=env, timeout=150))

    started = monotonic()
    report = call("--staged", *flags, "import", inputs)
    if report["indexed"] != count or report["direct_pack"]:
        raise ValueError(f"unexpected ingest count in {home.name}")
    call("pack")
    elapsed = monotonic() - started
    if call("check")["integrity"] != "ok":
        raise ValueError("integrity failure")
    stats = call("stats")
    if stats["documents"] != count or stats["index"]["pending_documents"]:
        raise ValueError("incomplete store")
    return dict(build_s=round(elapsed, 4), live_bytes=stats["database_used_bytes"],
                directory_bytes=stats["bytes"])


def fit(binary, tmp):
    build(binary, tmp/"teacher", tmp/"train.jsonl", TRAIN)
    model = tmp/"model.json"
    summary = json.loads(subprocess.check_output(
        [sys.executable, "-I", ROOT/"tools/distill.py", "--sift", binary,
         "--dir", tmp/"teacher", "--train-queries", tmp/"train.txt",
         "--holdout", tmp/"held.txt", "--out", model], env=ENV, timeout=240))
    if not summary["holdout_checked"] or not summary["terms"] or summary["sha256"] != digest(model):
        raise ValueError("invalid teacher model")
    return model, summary


@contextmanager
def reader(exe, home, env):
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    token = secrets.token_hex(24)
    proc = subprocess.Popen([exe, "--dir", home, "serve", "--bind", f"{HOST}:{port}",
                             "--workers", "1", "--query-cache-mib", "0"],
                            env={**env, "SIFT_API_KEY": token}, stdout=subprocess.DEVNULL)
    try:
        headers = {"Content-Type":"application/json", "Cache-Control":"no-store",
                   "Authorization":"Bearer " + token}
        for _ in range(200):
            if proc.poll() is not None:
                raise RuntimeError("local reader stopped during startup")
            with closing(http.client.HTTPConnection(HOST, port, timeout=3)) as conn:
                try:
                    conn.request("GET", "/health")
                    if json.load(conn.getresponse())["ok"]:
                        break
                except OSError:
                    pass
            sleep(.05)
        else:
            raise TimeoutError("local reader did not start")
        with closing(http.client.HTTPConnection(HOST, port, timeout=20)) as conn:
            def search(query):
                if proc.poll() is not None:
                    raise RuntimeError("local reader stopped")
                conn.request("POST", "/api/search", query, headers)
                reply = conn.getresponse()
                if reply.status != 200:
                    raise RuntimeError(f"search returned HTTP {reply.status}")
                return [row["url"] for row in json.load(reply)["results"]]
            yield search
            conn.request("GET", "/api/metrics", headers=headers)
            state = json.load(conn.getresponse())["query_cache"]
            if state["hits"] or state["entries"] or state["limit_bytes"]:
                raise ValueError("HTTP response cache was not disabled")
    finally:
        if proc.poll() is None:
            proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def quality(returned, positive):
    hits = [rank for rank, doc in enumerate(returned, 1) if doc in positive]
    top = [rank for rank in hits if rank <= 10]
    dcg = lambda ranks: sum(1/log2(1+i) for i in ranks)
    return (len(top)/len(positive), len(hits)/len(positive),
            1/top[0] if top else 0, dcg(top)/dcg(range(1, min(10,len(positive))+1)))


def score(probes, results, reference):
    groups = defaultdict(list)
    for i, (kind, _, positive) in enumerate(probes):
        groups[kind].append(i)
        if kind != "arabic":
            groups["web"].append(i)
    output = {}
    for key, ids in groups.items():
        scores = [quality(results[i], probes[i][2]) for i in ids]
        names = ("recall10", "recall100", "mrr10", "ndcg10")
        metrics = {name: round(sum(v)/len(ids), 6) for name, v in zip(names, zip(*scores))}
        common = sum(len(set(results[i][:10]) & set(reference[i][:10])) for i in ids)
        total = sum(len(reference[i][:10]) for i in ids)
        output[key] = dict(n=len(ids), **metrics, common10=common, reference10=total,
                           overlap10=round(common/total, 6) if total else None,
                           ordered10=sum(results[i][:10]==reference[i][:10] for i in ids),
                           nonempty=sum(bool(results[i]) for i in ids))
    return output


def timing(samples):
    speeds = sorted(samples)
    return dict(n=len(samples), qps=round(len(samples)/sum(samples), 3),
                p50_ms=round(speeds[ceil(len(samples)*.5)-1]*1000, 5),
                p95_ms=round(speeds[ceil(len(samples)*.95)-1]*1000, 5))


def measure(search, queries, n):
    ids = {f"https://catalog.example/source{i}": i for i in range(1,n+1)}
    requests = [json.dumps(dict(q=q, lexical=True, limit=100)).encode() for _, q, _ in queries]
    results, first, warm = [], [], []
    for request in requests:
        start = monotonic()
        hits = search(request)
        first.append(monotonic()-start)
        if len(hits)>100 or len(set(hits)) != len(hits):
            raise ValueError("invalid results")
        results.append([ids[url] for url in hits])
    for i, request in enumerate(requests[:1000]):
        start = monotonic()
        hits = search(request)
        warm.append(monotonic()-start)
        if [ids[url] for url in hits] != results[i]:
            raise ValueError("warm query changed ordering")
    # The original source can rank highly even if its retained body cannot
    # support a citation. Keep this separate from the timed search passes.
    group = [(k,q,p) for k,q,p in queries if k!="arabic"][:500]
    strict_hits = 0
    for _, q, target in group:
        request = json.dumps(dict(q=q, lexical=True, limit=10, evidence_only=True)).encode()
        strict_hits += any(ids[url] in target for url in search(request))
    return results, dict(first_ms=round(first[0]*1000, 5), initial=timing(first[:len(warm)]),
                         first_pass=timing(first), replay=timing(warm), strict_n=len(group),
                         strict_source_hits=strict_hits)


def emit(tag, value):
    print(tag, json.dumps(value, allow_nan=False, separators=(",", ":")), flush=True)


def run(args, tmp):
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    held, meta = prepare(args, tmp)
    old, new = args.old.resolve(strict=True), args.new.resolve(strict=True)
    for exe, version in [(old, "0.11.0"), (new, "0.12.0")]:
        if subprocess.check_output([exe,"--version"], env=ENV, text=True).strip().split()[-1] != version:
            raise ValueError("wrong release binary")
    model, teacher = fit(new, tmp)
    meta.update(cpu=cpu, binaries={v:digest(e) for e,v in [(old,"0.11.0"),(new,"0.12.0")]},
                model_bytes=model.stat().st_size, model_sha256=digest(model), teacher=teacher)
    emit("QMETA12", meta)
    impact = ("--impact", "--target-page-bytes", "800", "--premium-percent", "3")
    configs = [
        ("0.11-full", old, (), {}),
        ("0.12-full", new, (), {}),
        ("balanced", new, ("--balanced",), {}),
        ("discovery", new, ("--discovery",), {}),
        ("impact-exact", new, impact, {"SIFT_IMPACT_POSTINGS_BYTES":"0"}),
        ("impact", new, impact, {}),
        ("distilled", new, impact, {"SIFT_IMPACT_MODEL":str(model)}),
    ]
    if args.sweep:
        # Keep both release controls. Change only one of the two allowances per series.
        configs = configs[:2] + [
            (f"excerpt-{cap}", new, (*impact, "--display-budget-bytes", str(cap)),
             {"SIFT_IMPACT_POSTINGS_BYTES":"0"}) for cap in (64, 256, 512, 768)
        ] + [
            (f"postings-{cap}", new, (*impact, "--display-budget-bytes", "64"),
             {"SIFT_IMPACT_POSTINGS_BYTES":str(cap)}) for cap in (384, 512, 768, 1024)
        ]
    rows, reference = {}, None
    for name, exe, flags, extra in configs:
        print(f"Evaluating {name}", file=sys.stderr, flush=True)
        home = tmp/name
        env = {**ENV, **extra}
        sizes = build(exe, home, tmp/"test.jsonl", meta["docs"], flags, env)
        with reader(exe, home, env) as request:
            results, latency = measure(request, held, meta["docs"])
        if reference is None:
            reference = results
        metrics = score(held, results, reference)
        model_size = meta["model_bytes"] if name=="distilled" else 0
        cost = (sizes["directory_bytes"]+model_size)/meta["docs"]
        rows[name] = dict(policy=name, **sizes, model_bytes=model_size,
                          bytes_per_doc=round(cost, 5), web_ndcg10_per_kb=round(1000*metrics["web"]["ndcg10"]/cost, 6),
                          **latency, metrics=metrics, results_sha256=lines_hash(results))
        emit("QUALITY12", rows[name])
    for name, row in rows.items():
        if name in ("0.12-full", "impact-exact") or name.startswith("excerpt-"):
            if row["results_sha256"] != rows["0.11-full"]["results_sha256"]:
                raise ValueError(f"{name} ordering differs from 0.11")
    return {"meta":meta, "rows":rows}


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for flag in ["old", "new", "web", "arabic", "output"]:
        p.add_argument("--"+flag, type=Path, required=flag!="arabic")
    p.add_argument("--sweep", action="store_true", help="sweep separate display and lexical budgets")
    config = p.parse_args()
    if config.output.exists():
        p.error("choose a fresh output file")
    with tempfile.TemporaryDirectory() as temp:
        aggregate = run(config, Path(temp))
    with config.output.open("x", encoding="utf8") as report:
        json.dump(aggregate, report, indent=2, sort_keys=True, allow_nan=False)
        report.write("\n")
