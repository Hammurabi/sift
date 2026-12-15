"""Tune SIFT compiler allocations against judged queries under a live SQLite byte cap.

Python 3.10+ standard library. See docs/tune15.md for the two JSONL formats.
"""
import argparse
from collections import defaultdict
from contextlib import closing
import hashlib
import json
import math
import os
from pathlib import Path
import shlex
import shutil
import sqlite3
from statistics import fmean
import subprocess
import sys
import tempfile
import time
import unicodedata

MIB = 1 << 20
SEARCH = {"SIFT_CHAMPIONS": "1", "SIFT_PROOFS": "1"}
WEIGHTS = (0.50, 0.20, 0.30, 0.03, 0.02)


def require(ok, message):
    if not ok:
        raise ValueError(message)


def records(path):
    with path.open("rb") as source:
        while line := source.readline(4*MIB+1):
            require(len(line) <= 4*MIB, "JSON line exceeds 4 MiB")
            if line.strip():
                yield json.loads(line)


def normalized(value):
    return " ".join(unicodedata.normalize("NFKC", value).casefold().split())


def prepare(source, copy):
    urls = set()
    h = hashlib.sha256()
    with copy.open("xb") as file:
        for doc in records(source):
            url = doc["url"]
            require(isinstance(url, str) and url not in urls and 0 < len(url) <= 8192,
                    "use one row per unique canonical URL")
            require(len(urls) < 1_000_000, "sample exceeds one million documents")
            urls.add(url)
            data = json.dumps(doc, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode() + b"\n"
            require(len(data) <= 4*MIB, "oversize sample row")
            h.update(data)
            file.write(data)
    require(urls, "the sample is empty")
    return urls, h.hexdigest()


def split(samples, urls, seed, fraction):
    # Families linked by spelling variants or a shared positive document
    # are a single indivisible unit, including transitive links.
    owners, parent, queries = {}, {}, []
    require(0 < fraction < 1, "holdout must be between zero and one")

    def find(k):
        while parent[k] != k:
            parent[k] = parent[parent[k]]
            k = parent[k]
        return k

    for row in samples:
        q, family, labels = row["q"], normalized(row["family"]), row["judgments"]
        require(family and q.strip() and len(q.encode()) <= 2048 and isinstance(labels, dict),
                "expected family, q and judgments")
        require(all(k in urls and type(v) is int and 0 <= v <= 10 for k, v in labels.items()),
                "judgments must map exact sample URLs to integer relevance 0..10")
        labels = {url: g for url, g in labels.items() if g}
        require(labels, "every query needs at least one positive document")
        parent.setdefault(family, family)
        for key in ["q:" + normalized(q), *("d:" + url for url in labels)]:
            a, b = find(family), find(owners.setdefault(key, family))
            parent[max(a, b)] = min(a, b)
        queries.append((family, q, labels))

    def fingerprint(name):
        return hashlib.sha256(f"{seed}/{name}".encode()).hexdigest()

    groups = sorted({find(name) for name in parent}, key=fingerprint)
    require(len(groups) >= 2, "need two independent families after grouping query and positive-URL overlap")
    hold = set(groups[:max(1, min(len(groups)-1, round(fraction * len(groups))))])
    train, test = [], []
    for row in queries:
        (test if find(row[0]) in hold else train).append(row)
    return train, test, dict(seed=seed, groups=len(groups), held_out_groups=len(hold),
                             held_out_signature=fingerprint(json.dumps(sorted(hold))))


def point(i, base):
    value, weight = 0.0, 1.0/base
    while i:
        i, digit = divmod(i, base)
        value, weight = value + weight*digit, weight/base
    return value


def policy(i, n):
    # Anchors for minimum extra data, full allocation, strict passages
    # and broad vocabulary. Follow with a deterministic Halton design.
    anchors = [
        (256, 512, 0, 48, 0, 0, True, True),
        (256, 8192, 256, 560, 36, 150, False, False),
        (384, 4096, 32, 300, 6, 150, False, True),
        (256, 16384, 256, 400, 40, 16, False, True),
    ]
    if i < len(anchors):
        target, terms, fields, per, pair, evidence, global_vocab, sparse = anchors[i]
    else:
        def choose(options, base):
            return options[int(len(options)*point(i-3, base))]
        target = choose([256, 320, 384, 512, 768, 1024], 2)
        terms = choose([512, 1024, 2048, 4096, 8192, 16384], 3)
        fields = choose([0, 16, 64, 256, 1024], 5)
        per = choose([64, 128, 192, 256, 384, 480, 560, 800], 7)
        pair = choose([0, 12, 24, 48, 96, 160], 11)
        evidence = choose([0, 32, 64, 128, 256, 512], 13)
        global_vocab = bool((i // 2) % 2)
        sparse = bool(i % 2)
    return dict(target=target, terms=terms, fields=fields, global_vocab=global_vocab,
                per_page=per, pair_per_page=pair, evidence_per_page=evidence,
                supplement=min(128*MIB, max(16384, per*n)), phrases=min(64*MIB, pair*n),
                evidence=min(64*MIB, evidence*n), sparse=sparse)


def recipe(p, source):
    flags = ["--impact", "--target-page-bytes", str(p["target"]), "--premium-percent", "0",
             "compile", str(source), "--tier", "auto", "--limit", "1000001", "--terms", str(p["terms"]),
             "--field-terms", str(p["fields"]), "--supplement-bytes", str(p["supplement"]),
             "--phrase-bytes", str(p["phrases"]), "--evidence-bytes", str(p["evidence"])]
    if p["global_vocab"]:
        flags.append("--global-vocab")
    return flags, ({"SIFT_IMPACT_POSTINGS_BYTES": "32"} if p["sparse"] else {})


def invoke(exe, folder, args, settings, timeout=120):
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    start = time.perf_counter_ns()
    run = subprocess.run([exe, "--dir", folder, *args], env=env | settings,
                         stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout)
    wall_ms = (time.perf_counter_ns()-start)/1e6
    require(not run.returncode, "native SIFT failed in " + args[0] +
            " (exit " + str(run.returncode) + ")" +
            (": " + run.stderr[:240].decode(errors="replace") if args[0] == "--impact" else ""))
    return json.loads(run.stdout), wall_ms


def storage(folder, expected):
    path = folder / "sift.sqlite3"
    with closing(sqlite3.connect(path.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        used = db.execute("SELECT (page_count-freelist_count)*page_size FROM "
                          "pragma_page_count(),pragma_freelist_count(),pragma_page_size()").fetchone()[0]
        if db.execute("SELECT 1 FROM sqlite_schema WHERE name='url_prefixes'").fetchone():
            prefixes = dict(db.execute("SELECT id,prefix FROM url_prefixes"))
        else:
            prefixes = {}
        h, seen = hashlib.sha256(), set()
        for url, body in db.execute("SELECT url,digest FROM docs ORDER BY id"):
            if url.startswith("@"):
                key, tail = url[1:].split("/", 1)
                url = prefixes[int(key)] + tail
            h.update(url.encode() + b"\0" + body)
            seen.add(url)
        require(seen == expected, "URL set changed, use canonical URLs and unique bodies")
    return dict(live_bytes=used, live_bpp=used/len(expected), ordered_sha256=h.hexdigest(),
                directory_bytes=sum(p.stat().st_size for p in folder.rglob("*") if p.is_file()))


def quality(urls, labels):
    require(len(urls) == len(set(urls)) and len(urls) <= 100, "duplicate or excessive results")

    def dcg(gains):
        return sum((2**g - 1)/math.log2(i+2) for i, g in enumerate(gains[:10]))
    return (dcg([labels.get(url, 0) for url in urls]) / dcg(sorted(labels.values(), reverse=True)),
            len(set(urls) & set(labels)) / len(labels))


def evaluate(binary, folder, examples, repeats):
    times, family = [[], []], defaultdict(list)
    for name, query, labels in examples:
        measurements = []
        for strict in (False, True):
            flags = ["search", "--lexical", "--limit", "100"]
            if strict:
                flags.append("--evidence-only")
            for rep in range(repeats):
                response, elapsed = invoke(binary, folder, [*flags, "--", query], SEARCH)
                times[strict].append(elapsed)
                if rep:
                    continue
                hits = response["results"]
                if strict:
                    require(all(r["evidence"]["spans_cover_query"] and r["evidence"]["spans"] for r in hits),
                            "unverified evidence in strict response")
                measurements.extend(quality([r["url"] for r in hits], labels))
        family[name].append(measurements)

    def p95(values):
        return sorted(values)[math.ceil(len(values)*.95)-1]
    macro = lambda rows: [fmean(col) for col in zip(*rows)]
    ndcg, recall, strict, proof_recall = macro([macro(rows) for rows in family.values()])
    return dict(families=len(family), queries=len(examples), ndcg10=ndcg, recall100=recall,
                strict_ndcg10=strict, strict_recall100=proof_recall, p95_ms=p95(times[0]),
                strict_p95_ms=p95(times[1]))


def utility(metrics, cost, cap, weights):
    latency = max(metrics["p95_ms"], metrics["strict_p95_ms"])
    return math.fsum(a*b for a, b in zip(weights, (metrics["ndcg10"], metrics["recall100"],
                       metrics["strict_ndcg10"], -cost/cap, -math.log1p(latency/50))))


def optimize(binary, sample, judgments, cap, attempts=8, seed=1507, holdout=.25,
             repeats=1, weights=WEIGHTS, production_documents=None):
    require(1 <= attempts <= 64 and 1 <= repeats <= 10 and math.isfinite(cap) and cap > 0,
            "need 1..64 trials, 1..10 repeats and a positive live-byte cap")
    require(len(weights) == 5 and all(0 <= w <= 100 for w in weights) and sum(weights[:3]) > 0,
            "use five weights 0..100 with at least one positive quality weight")
    with tempfile.TemporaryDirectory(prefix="sift-tune-") as scratch:
        root = Path(scratch)
        data = root / "sample.jsonl"
        urls, sample_hash = prepare(sample, data)
        train, test, grouping = split(records(judgments), urls, seed, holdout)
        deployment = len(urls) if production_documents is None else production_documents
        require(1 <= deployment <= 1_000_000, "production documents must be in 1..1000000")
        identity, best, keep, trials = None, None, None, []
        for i in range(attempts):
            folder = root / str(i)
            p = policy(i, len(urls))
            flags, env = recipe(p, data)
            build, ms = invoke(binary, folder, flags, env, timeout=1800)
            require(build["stop"] == "complete" and build["indexed"] == len(urls)
                    and not build["rejected"] and not build["oversized"], "incomplete sample, use unique valid bodies")
            size = storage(folder, urls)
            require(size["live_bytes"] == build["compiler"]["live_bytes"], "SQLite accounting mismatch")
            identity = identity or size["ordered_sha256"]
            require(identity == size["ordered_sha256"], "sample fingerprint differs across builds")
            row = dict(id=i, policy=p, storage=size, compiler=build["compiler"], compile_ms=ms,
                       feasible=size["live_bytes"] <= cap*len(urls))
            trials.append(row)
            if row["feasible"]:
                train_scores = evaluate(binary, folder, train, repeats)
                row["train"] = train_scores
                row["utility"] = utility(train_scores, size["live_bpp"], cap, weights)
                key = (row["utility"], -size["live_bytes"], -i)
                if best is None or key > best:
                    if keep:
                        shutil.rmtree(keep)
                    best, keep = key, folder
                    continue
            shutil.rmtree(folder)
        minimum = min(row["storage"]["live_bpp"] for row in trials)
        require(best is not None, f"no feasible plan at {cap:.2f} live B/page. Smallest tried was "
                f"{minimum:.2f} B/page across {attempts} builds. Try a larger representative sample or cap.")
        selected = trials[-best[2]]
        flags, env = recipe(policy(selected["id"], deployment), "pages.jsonl")
        # No held-out searches until all choices and tie breaks are frozen.
        hold = evaluate(binary, keep, test, repeats)
        build_command = shlex.join([*(k+"="+v for k, v in env.items()), "sift", "--dir", "./new-store", *flags])
        query_command = shlex.join([*(k+"="+v for k, v in SEARCH.items()), "sift", "--dir",
                                    "./new-store", "search", "--lexical", "--evidence-only", "--", "solar"])
        return dict(version=1, documents=len(urls), sample_sha256=sample_hash, max_live_bpp=cap,
                    split=grouping, weights=list(weights), repeats=repeats, trials=trials, winner=selected["id"],
                    held_out=hold, production_documents=deployment, scaled=deployment != len(urls),
                    build_args=flags, build_env=env, search_env=SEARCH,
                    build_posix=build_command, search_posix=query_command)


def self_test(exe):
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        docs, queries = [], []
        for i, key in enumerate(("amber", "violet", "river", "ocean", "copper", "silver")):
            url = f"https://tune.example/p{i}"
            for j in range(4):
                title = f"Document {i} {j}"
                text = f"Research note {i} {j} " + ("weather cloud field chapter " * 22)
                text += key if j == 0 else f"background{j}"
                docs.append(dict(url=url if j == 0 else url+"v"+str(j), title=title,
                                 text=text, timestamp=1700000000, quality=.65))
            queries.append(dict(family=key, q=key, judgments={url: 2}))
        urls = {d["url"] for d in docs}
        train, test, groups = split(queries + [dict(queries[0], family="alias", q="amBER"),
                                    dict(queries[0], family="second", q="amber stone")], urls, 9, .3)
        assert groups["groups"] == 6 and train and test
        assert {k for _, _, labels in train for k in labels}.isdisjoint(
            {k for _, _, labels in test for k in labels})
        assert quality([], {"a": 2}) == (0, 0)
        assert quality(["a", "b"], {"a": 3, "b": 1}) == (1, 1)
        assert abs(quality(["b", "a"], {"a": 1})[0] - 1/math.log2(3)) < 1e-12
        for i in range(64):
            p = policy(i, 1_000_000)
            assert 0 < p["supplement"] <= 128*MIB and 0 <= p["phrases"] <= 64*MIB
            assert p["evidence"] <= 64*MIB and 1 <= p["terms"] <= 16384
        with closing(sqlite3.connect(base / "sift.sqlite3")) as db:
            db.execute("CREATE TABLE docs(id integer primary key, url text, digest blob)")
            db.execute("INSERT INTO docs(url,digest) VALUES('a',?)", (bytes(32),))
            db.execute("CREATE TABLE unused(data blob)")
            db.execute("INSERT INTO unused VALUES(zeroblob(131072))")
            db.execute("DROP TABLE unused")
            db.commit()
        check = storage(base, {"a"})
        assert check["live_bytes"] < check["directory_bytes"]
        result = dict(self_test="passed", native=bool(exe))
        if exe:
            sample = base / "docs.jsonl"
            qrels = base / "queries.jsonl"
            sample.write_text("".join(json.dumps(d)+"\n" for d in docs), encoding="utf-8")
            qrels.write_text("".join(json.dumps(q)+"\n" for q in queries), encoding="utf-8")
            run = optimize(exe, sample, qrels, 1_000_000, attempts=2, weights=(.5, .2, .3, .03, 0))
            assert len(run["trials"]) == 2 and run["held_out"]["queries"] == 2
            assert run["trials"][run["winner"]]["train"]["queries"] == 4
            assert run["held_out"]["ndcg10"] > 0
            try:
                optimize(exe, sample, qrels, 1, attempts=1)
                raise AssertionError("impossible live-byte limit accepted")
            except ValueError as e:
                assert "no feasible plan" in str(e)
            result.update(winner=run["winner"], held_out=run["held_out"])
        return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--binary")
    parser.add_argument("--sample", type=Path)
    parser.add_argument("--judgments", type=Path)
    parser.add_argument("--max-bpp", type=float)
    parser.add_argument("--trials", type=int, default=8)
    parser.add_argument("--production-documents", type=int)
    parser.add_argument("--seed", type=int, default=1507)
    parser.add_argument("--holdout", type=float, default=.25)
    parser.add_argument("--repeats", type=int, default=1)
    parser.add_argument("--weights", nargs=5, type=float, default=WEIGHTS,
                        metavar=("NDCG", "RECALL", "STRICT", "BYTES", "LATENCY"))
    args = parser.parse_args()
    if args.self_test:
        data = self_test(args.binary)
    elif not args.sample or not args.judgments or args.max_bpp is None:
        parser.error("supply --sample, --judgments and --max-bpp")
    else:
        data = optimize(args.binary or "sift", args.sample, args.judgments, args.max_bpp, args.trials,
                        args.seed, args.holdout, args.repeats, args.weights, args.production_documents)
    print(json.dumps(data, allow_nan=False))


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, TypeError, OSError, sqlite3.Error) as error:
        sys.exit("tune15: " + str(error))
    except subprocess.TimeoutExpired:
        sys.exit("tune15: SIFT time limit exceeded")
