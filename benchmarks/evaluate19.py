"""Reproduce the 0.19a release checks on the complete pinned WET object.

python3 -I benchmarks/evaluate19.py ./sift ./sift-018 --output evaluate19.json
Use --fixture-only for an offline graded test. CI runs --phase audit and
--phase finish with the same private workspace to publish an early report.
Only aggregate results and hashes leave the workspace.
"""
import argparse
from contextlib import closing, nullcontext
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import runpy
import sqlite3
import sys
import tempfile
import time
from urllib.parse import urlencode

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from evaluate18 import BALANCED, RAM, call, compare_readers, multilingual, publish, require

RUNTIME = runpy.run_path(str(HERE.parent / "tests" / "runtime.py"))
PREVIOUS = "e8a673cd6a8189e37590d804ad401e5e83bb2b98"
EXPANDED = "8c2d6846222b698b65d1dd68909ecd160ba5a339f11ae7db0e37c8b3a8c0e8db"


def database(store):
    path = (store / "sift.sqlite3").as_uri()
    return closing(sqlite3.connect(path + "?mode=ro", uri=True))


def storage(store, count):
    """Count every logical file length, including unused pages, WAL and metadata."""
    with database(store) as db:
        rows, unique = db.execute("SELECT COUNT(*),COUNT(DISTINCT url) FROM docs").fetchone()
        require(rows == unique == count, "incorrect live document count")
        used, = db.execute("SELECT (page_count-freelist_count)*page_size FROM pragma_page_count(),"
                           "pragma_freelist_count(),pragma_page_size()").fetchone()
        tables = dict(db.execute("SELECT coalesce(s.tbl_name,d.name),SUM(d.pgsize) FROM dbstat d "
                                 "LEFT JOIN sqlite_schema s ON s.name=d.name "
                                 "GROUP BY 1 ORDER BY 1"))
    files = [p for p in store.rglob("*") if p.is_file()]
    lengths = [p.stat().st_size for p in files]
    atlas = [size for p, size in zip(files, lengths) if p.name == "atlas.sft"]
    total = sum(lengths)
    sqlite = {p.name: size for p, size in zip(files, lengths)
              if p.parent == store and p.name in ("sift.sqlite3", "sift.sqlite3-shm", "sift.sqlite3-wal")}
    return dict(rows=rows, unique_keys=unique, file_count=len(files), sqlite_files=sqlite,
                other_bytes=total-sum(sqlite.values())-sum(atlas),
                directory_bytes=total, directory_bytes_per_page=total/count,
                snapshot_bytes=sum(atlas), snapshot_bytes_per_page=sum(atlas)/count,
                files=len(atlas), db_bytes=used, db_bytes_per_page=used/count,
                table_bytes=tables, table_count=len(tables))


def serve(binary, store, flags):
    return RUNTIME["server"]([binary, "--dir", store, *RAM, *flags],
                             "serve", "--query-cache-mib", "0")


def ready(get, count):
    def synced(row):
        atlas, reader = row["atlas"], row.get("atlas_reader") or {}
        return (not atlas["pending_ranges"] and reader.get("documents") == count
                and reader.get("publication") == atlas["publication"] > 0)
    return RUNTIME["wait_until"](get, synced, "publication and reader swap", seconds=120)


def search(get, q, strict=False):
    params = dict(q=q, lexical="true", limit=10, evidence_only=str(strict).lower())
    page = get("/api/search?" + urlencode(params))
    require(page.get("cached") is False, "result cache active")
    return page


def rankings(get, queries, source, strict=False, snippets=None):
    rows, partial, atlas = [], [], 0
    for i, query in enumerate(queries):
        page = search(get, query, strict)
        if page.get("partial"):
            partial.append(i)
        atlas += page.get("engine") == "atlas-balanced"
        urls = []
        for hit in page["results"]:
            doc = source.get(hit["id"])
            require(doc and doc[0] == hit["url"], "unknown document or URL mismatch")
            urls.append(hit["url"])
            if snippets is not None:
                snippets.append(hit["snippet"])
            if strict:
                proof = hit["evidence"]
                require(proof["spans_cover_query"] and proof["match_field"] == "body"
                        and proof["spans"] and proof["body_digest"] == doc[1],
                        "unsupported strict result")
        require(len(urls) == len(set(urls)) <= 10, "duplicate or excess hits")
        rows.append(urls)
    return rows, dict(partial=partial, atlas_queries=atlas,
                      ordered_sha256=sha256(json.dumps(rows, separators=(",", ":")).encode()).hexdigest())


def sampled_queries(snippets):
    """Draw additional probes from the full reference only after all imports."""
    terms, phrases = set(), set()
    for snippet in snippets:
        words = re.findall(r"[^\W\d_]{5,24}", snippet.lower())
        terms.update(w for w in words if len(w) >= 9)
        phrases.update(f'"{a} {b}"' for a, b in zip(words, words[1:])
                       if a + " " + b in snippet.lower())
    def choose(pool, n):
        return sorted(pool, key=lambda x: sha256(x.encode()).digest())[:n]
    return {"terms": choose(terms, 32), "phrases": choose(phrases, 16)}


def audit_rankings(root, engines, questions, count):
    from live17 import overlap
    with database(root/"full") as db:
        source = {doc: (url, digest.hex()) for doc, url, digest in
                  db.execute("SELECT id,url,digest FROM docs")}
    results = {}
    groups = {"ordinary": questions, "strict": questions}
    for name, (binary, flags) in engines.items():
        with serve(binary, root/name, flags) as get:
            if flags:
                ready(get, count)
            snippets = []
            for group, queries in list(groups.items()):
                rows, profile = rankings(get, queries, source, strict=group == "strict",
                                        snippets=snippets if name == "full" and group == "ordinary" else None)
                results.setdefault(group, {})[name] = rows, profile
            if name == "full":
                groups.update(sampled_queries(snippets))
    audit = {}
    for group, rows in results.items():
        ref = "full" if group == "ordinary" else "prior"
        observed = rows["current"][0]
        audit[group] = dict(reference=ref, agreement=overlap(rows[ref][0], observed),
            differences=[i for i, (x, y) in enumerate(zip(rows[ref][0], observed, strict=True)) if x != y],
            engines={k: profile for k, (_, profile) in rows.items()},
            query_sha256=sha256(json.dumps(groups[group]).encode()).hexdigest())
        if "full" in rows:
            audit[group].update(full_vs_prior=overlap(rows["full"][0], rows["prior"][0]),
                                full_vs_current=overlap(rows["full"][0], observed),
                                prior_vs_current=overlap(rows["prior"][0], observed))
        print("RANK19", group, audit[group]["agreement"], flush=True)
    require(audit["ordinary"]["agreement"]["baseline_hits"] == 1045, "reference drift")
    require(audit["terms"]["agreement"]["queries"] == 32
            and audit["phrases"]["agreement"]["queries"] == 16, "insufficient sampled probes")
    return audit


def build(root, engines, result, save):
    from live17 import validation11, DOCS_SHA256, PROBES, EXPECTED
    from web16 import identity
    root.mkdir()
    stores = {name: root/name for name in engines}
    plans = {name: (binary, ("--staged", *RAM, *flags), False)
             for name, (binary, flags) in engines.items()}
    archive, wall, ingest = validation11.ingest(root, plans, stores, True)
    require(all(all(row[k] == v for k, v in EXPECTED.items()) for row in ingest.values()),
            "WET input drift")
    count = EXPECTED["indexed"]
    result["web"] = out = dict(archive=archive, documents=count, fanout_s=wall,
            queries=PROBES, ingest=ingest, builds={}, sizes={}, tests={}, updates={})
    require(count == 20955 and len(PROBES) == 106, "unexpected benchmark")
    for name, (binary, flags) in engines.items():
        store = stores[name]
        call(binary, store, "pack")
        if flags:
            out.setdefault("before_publication", {})[name] = storage(store, count)
            out["builds"][name] = publish(binary, store, count)
        if name == "current":
            with database(store) as db:
                out["sealed"] = db.execute("SELECT COUNT(*) FROM docs WHERE body=x'ee'").fetchone()[0]
                require(out["sealed"] == count, "not all WET rows were sealed")
        out["sizes"][name] = storage(store, count)
        print("SIZE19", name, out["sizes"][name]["directory_bytes_per_page"], flush=True)
        save()
        require(call(binary, store, "check")["integrity"] == "ok", "integrity failure")
        require(call(binary, store, "stats")["documents"] == count, "wrong live count")
        if name == "full":
            with database(store) as db:
                digest = sha256()
                for row in db.execute("SELECT id,url,hex(digest) FROM docs ORDER BY id"):
                    digest.update((json.dumps(row, separators=(",", ":")) + "\n").encode())
                out["docs_sha256"] = digest.hexdigest()
                require(out["docs_sha256"] == DOCS_SHA256, "full index identity changed")
        expanded, _ = identity(store)
        require(expanded == EXPANDED, "ordered URLs, IDs or body hashes differ")
        out["expanded_sha256"] = expanded
    out["audit"] = audit_rankings(root, engines, PROBES, count)
    out["sizes_after_search"] = {name: storage(store, count) for name, store in stores.items()}
    save()


def update(root, name, engine, count):
    binary, flags = engine
    store = root/name
    with database(root/"full") as db:
        url, ts = db.execute("SELECT url,timestamp FROM docs ORDER BY id DESC LIMIT 1").fetchone()
    patch = root / "patch.jsonl"
    marker = "zircolumina"
    patch.write_text(json.dumps(dict(url=url, timestamp=ts+1, title="Iridescent morning",
        text="Luminous aurora and zircolumina light the northern sky.", quality=.9, lang="en")) + "\n")
    stats = {}
    with serve(binary, store, flags) as get:
        ready(get, count)
        stats["idle"] = publish(binary, store, count)
        require(stats["idle"]["report"]["compiled_documents"] == 0, "idle recompilation")
        stats["serving"] = storage(store, count)
        changed = call(binary, store, *flags, "import", patch, "--tier", "auto")
        require(changed["updated"] == 1, "failed recrawl")
        stats["pending_edit"] = storage(store, count)
        stats["edit"] = publish(binary, store, count)
        ready(get, count)
        require(stats["edit"]["report"]["compiled_documents"] == 1, "unrelated recompilation")
        require([h["url"] for h in search(get, marker)["results"]] == [url], "missing replacement")
        stats["serving_edit"] = storage(store, count)
    stats["after_edit"] = storage(store, count)
    with serve(binary, store, flags) as get:
        ready(get, count)
        require([h["url"] for h in search(get, marker)["results"]] == [url], "replacement lost on restart")
        require(call(binary, store, "remove", url)["removed"], "failed removal")
        require(not search(get, marker)["results"], "withdrawn URL still visible")
        stats["remove"] = publish(binary, store, count-1)
        ready(get, count-1)
        require(not search(get, marker)["results"], "withdrawn URL returned after publication")
        stats["serving_removal"] = storage(store, count-1)
    require(call(binary, store, "check")["integrity"] == "ok", "failed post-edit integrity")
    stats["after_removal"] = storage(store, count-1)
    return stats


def finish(root, engines, result, save):
    from live17 import PROBES
    out = result["web"]
    require(out["queries"] == PROBES and out["expanded_sha256"] == EXPANDED, "audit drift")
    old, full = engines["full"][0], root/"full"
    reference = [[r["id"] for r in call(old, full, "search", "--lexical", "--limit", "10",
                   "--", q)["results"]] for q in PROBES]
    out["tests"]["extended"] = compare_readers(root, engines, PROBES, 10, reference)
    save()
    for name in BALANCED:
        out["updates"][name] = update(root, name, engines[name], out["documents"])
        save()
    fixture = result["multilingual"]["engines"]
    audit = out["audit"]
    observed = [out[k]["current"] for k in ("sizes", "sizes_after_search")]
    observed.extend(out["updates"]["current"][k] for k in ("after_edit", "after_removal"))
    online = [out["updates"]["current"][k] for k in
              ("serving", "pending_edit", "serving_edit", "serving_removal")]
    result["checks"] = dict(
        online_below_1000=all(m["directory_bytes"] < 1000*m["rows"] for m in online),
        total_below_1000=all(m["directory_bytes"] < 1000*m["rows"] for m in observed),
        ordinary_matches_full=not audit["ordinary"]["differences"],
        strict_matches_prior=not audit["strict"]["differences"],
        graded_retained=all(c[m] >= p[m] for c, p in zip(fixture["current"]["samples"],
            fixture["prior"]["samples"], strict=True) for m in ("ndcg10", "mrr10")),
        timing_matches_full=not out["tests"]["extended"]["differences"]["current"],
        live_recrawl_restart_remove=True)
    result["diagnostics"] = {k + "_match_prior": not audit[k]["differences"]
                             for k in ("terms", "phrases")}
    result["merge_eligible"] = all(result["checks"].values()) and all(result["diagnostics"].values())
    print("CHECKS19", result["checks"], result["diagnostics"], flush=True)
    if os.getenv("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
            print("## SIFT 0.19a release checks", file=summary)
            print("\nAll measured criteria passed." if result["merge_eligible"] else
                  "\n**Keep this candidate off main.**", file=summary)
            print("\n| Check | Result |\n|---|---|", file=summary)
            for key, passed in {**result["checks"], **result["diagnostics"]}.items():
                print("|", key, "|", "Pass" if passed else "Fail", "|", file=summary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("previous", type=Path)
    parser.add_argument("--fixture-only", action="store_true")
    parser.add_argument("--phase", choices=("all", "audit", "finish"), default="all")
    parser.add_argument("--workspace", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    require(args.phase == "all" or (args.workspace and not args.fixture_only),
            "split phases require a private --workspace and the complete WET replay")
    current = args.candidate.resolve(strict=True)
    previous = args.previous.resolve(strict=True)
    engines = {"full": (previous, ()), "prior": (previous, ("--balanced",)),
               "current": (current, ("--balanced", "--experimental-projection"))}
    versions = {k: sha256(binary.read_bytes()).hexdigest() for k, (binary, _) in engines.items()}
    if not args.fixture_only:
        require(versions["prior"] != versions["current"], "identical comparison binaries")
    require(os.getenv("PREVIOUS", PREVIOUS) == PREVIOUS, "unexpected reference revision")
    cpu = min(os.sched_getaffinity(0))
    os.sched_setaffinity(0, {cpu})
    out = dict(cpu=cpu, revision=os.environ.get("GITHUB_SHA"), ram_mib=4096,
               baseline_revision=os.environ.get("PREVIOUS"), versions=versions)
    with (nullcontext(args.workspace) if args.workspace else tempfile.TemporaryDirectory()) as directory:
        root = Path(directory).resolve()
        root.mkdir(exist_ok=True, mode=0o700)

        def save():
            args.output.write_text(json.dumps(out, indent=2, allow_nan=False, ensure_ascii=False)+"\n")

        if args.phase == "finish":
            report = json.loads(args.output.read_text())
            require(all(report[k] == out[k] for k in out), "staged run mismatch")
            out = report
        else:
            out["multilingual"] = multilingual(root, engines)
            save()
            if not args.fixture_only:
                build(root/"wet", engines, out, save)
        if not args.fixture_only and args.phase != "audit":
            finish(root/"wet", engines, out, save)
            save()


if __name__ == "__main__":
    main()
