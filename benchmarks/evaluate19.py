"""Reproduce the 0.19a release checks on the complete pinned WET object.

python3 -I benchmarks/evaluate19.py ./sift ./sift-018 --output evaluate19.json
Use --fixture-only for an offline graded test. CI runs --phase audit and
--phase finish with the same private workspace to publish an early report.
Only aggregate results and hashes leave the workspace.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing, contextmanager, nullcontext
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import runpy
import sqlite3
import sys
import tempfile
import threading
import time
from urllib.parse import urlencode

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from evaluate18 import BALANCED, RAM, call, compare_readers, multilingual, publish, require

RUNTIME = runpy.run_path(str(HERE.parent / "tests" / "runtime.py"))
PREVIOUS = "e8a673cd6a8189e37590d804ad401e5e83bb2b98"
EXPANDED = "8c2d6846222b698b65d1dd68909ecd160ba5a339f11ae7db0e37c8b3a8c0e8db"
# The two 0.16 Atlas Passages reference lists match the positional control.
PASSAGES = {
    "ordinary": (1045, "5a1d761545e90c127f353b199c089d3ad47f6aab754f946f21b40cb67ba45a49"),
    "strict": (967, "d2ec414fdb30f606b480dfa945bb536cd2bda80b66527ed71950dc5a522284e7"),
}
SAMPLED = {
    "terms": (224, "f4687472a5e988095fb26c0c89f64badce72a05a0a327c6f2164babdc775a841"),
    "phrases": (28, "ccbf37cddc4aa1a541767dbae6f0ec598721b6423f2e599692dc2b5fe27ace51"),
}


POSITIONAL_PHRASES = "c507be3a403509ccfab456569b3c27bd3e0292711f13b2f2d41a476ba62a65a1"


def database(store):
    path = (store / "sift.sqlite3").as_uri()
    return closing(sqlite3.connect(path + "?mode=ro", uri=True))


@contextmanager
def monitor(store, interval=.005):
    """Sample all logical file lengths, including staging paths and SQLite journals.

    The peak is observational. Report two-generation overlap separately since
    the rename, publication and retirement may occur within a sampling interval.
    """
    stop = threading.Event()
    report = dict(interval_ms=1000*interval, samples=0, sampled_peak_bytes=0,
                  peak_snapshot_bytes=0, peak_snapshot_files=0)
    failures = []

    def sample():
        files = {}
        def walk(directory):
            try:
                with os.scandir(directory) as entries:
                    for entry in entries:
                        try:
                            if entry.is_dir(follow_symlinks=False):
                                walk(entry.path)
                            elif entry.is_file(follow_symlinks=False):
                                stat = entry.stat(follow_symlinks=False)
                                # A rename may be visible through two paths in one walk.
                                files[stat.st_dev, stat.st_ino] = (stat.st_size, entry.name)
                        except FileNotFoundError:
                            continue
            except FileNotFoundError:
                pass
        walk(store)
        amount = sum(size for size, _ in files.values())
        snapshots = [size for size, name in files.values() if name == "atlas.sft"]
        report["samples"] += 1
        report["sampled_peak_bytes"] = max(report["sampled_peak_bytes"], amount)
        report["peak_snapshot_bytes"] = max(report["peak_snapshot_bytes"], sum(snapshots))
        report["peak_snapshot_files"] = max(report["peak_snapshot_files"], len(snapshots))

    def poll():
        try:
            while not stop.wait(interval):
                sample()
        except Exception as exc:
            failures.append(exc)
    sample()
    watcher = threading.Thread(target=poll, daemon=True)
    watcher.start()
    try:
        yield report
    finally:
        stop.set()
        watcher.join()
        sample()
        if failures:
            raise failures[0]


def storage(store, count, native=None):
    """Count every logical file length, including unused pages, WAL and metadata."""
    with database(store) as db:
        pending, unique = db.execute("SELECT COUNT(*),COUNT(DISTINCT url) FROM docs").fetchone()
        require(pending == unique, "duplicate mutable URL")
        used, = db.execute("SELECT (page_count-freelist_count)*page_size FROM pragma_page_count(),"
                           "pragma_freelist_count(),pragma_page_size()").fetchone()
        tables = dict(db.execute("SELECT coalesce(s.tbl_name,d.name),SUM(d.pgsize) FROM dbstat d "
                                 "LEFT JOIN sqlite_schema s ON s.name=d.name "
                                 "GROUP BY 1 ORDER BY 1"))
    # Native generations own their URLs. A recrawl can leave one replacement
    # in the draft while masking that URL's previous immutable ordinal.
    rows = pending if native is None else call(native, store, "stats")["documents"]
    require(rows == count, f"incorrect {store.name} live count {rows}, expected {count}")
    files = [p for p in store.rglob("*") if p.is_file()]
    lengths = [p.stat().st_size for p in files]
    atlas = [size for p, size in zip(files, lengths) if p.name == "atlas.sft"]
    total = sum(lengths)
    sqlite = {p.name: size for p, size in zip(files, lengths)
              if p.parent == store and p.name in ("sift.sqlite3", "sift.sqlite3-shm", "sift.sqlite3-wal")}
    frames = []
    if native is not None:
        for path in sorted(p for p in files if p.name == "atlas.sft"):
            with path.open("rb") as stream:
                def number():
                    value = 0
                    for shift in range(0, 35, 7):
                        n = stream.read(1)[0]
                        value |= (n & 127) << shift
                        if n < 128:
                            return value
                    raise ValueError("invalid Atlas varint")
                def frame():
                    raw, encoded = number(), number()
                    stream.seek(encoded, 1)
                    return dict(raw=raw, compressed=encoded)
                require(stream.read(12) == b"SIFT-ATLAS\x02\x01", "unexpected live Atlas format")
                frames.append(dict(rows=number(), documents=frame(), scores=frame()))
    return dict(frames=frames, rows=rows, sqlite_rows=pending, sqlite_unique_keys=unique,
                file_count=len(files), sqlite_files=sqlite,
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


def rankings(get, queries, source, strict=False, snippets=None, details=None):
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
                snippets.append((hit["snippet"], i, hit.get("tier")))
            if strict:
                proof = hit["evidence"]
                require(proof["spans_cover_query"] and proof["match_field"] == "body"
                        and proof["spans"] and proof["body_digest"] == doc[1],
                        "unsupported strict result")
        require(len(urls) == len(set(urls)) <= 10, "duplicate or excess hits")
        if details is not None:
            details.append((page.get("candidates"), bool(page.get("partial"))))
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
    details = {group: {} for group in SAMPLED}
    groups = {"ordinary": questions, "strict": questions}
    reference_text = []
    intersections = {}
    deeper = []
    for name, (binary, flags) in engines.items():
        with serve(binary, root/name, flags) as get:
            if flags:
                ready(get, count)
            snippets = []
            for group in (*PASSAGES, *SAMPLED):
                queries = groups[group]
                rows, profile = rankings(get, queries, source, strict=group == "strict",
                                        details=details[group].setdefault(name, []) if group in SAMPLED else None,
                                        snippets=snippets if name == "full" and group == "ordinary" else None)
                results.setdefault(group, {})[name] = rows, profile
                if name == "full" and group == "ordinary":
                    groups.update(sampled_queries(s for s, _, _ in snippets))
                    reference_text = [(s.lower(), j, tier) for s, j, tier in snippets]
            intersections[name] = [search(get, q.strip('"')).get('candidates')
                                   for q in groups['phrases']]
            if name == "current":
                # Keep the scored request at ten. Measure whether any
                # disagreement is an omission or merely a change of rank.
                for q in groups["phrases"]:
                    query = urlencode(dict(q=q, lexical="true", limit=50))
                    page = get("/api/search?" + query)
                    require(page.get("cached") is False, "result cache active")
                    urls = []
                    for h in page["results"]:
                        require(source[h["id"]][0] == h["url"], "unrecognized phrase URL")
                        urls.append(h["url"])
                    require(len(urls) == len(set(urls)) <= 50, "invalid diagnostic results")
                    deeper.append(urls)
    audit = {}
    for group, rows in results.items():
        ref = "full" if group in PASSAGES else "prior"
        observed = rows["current"][0]
        audit[group] = dict(reference=ref, agreement=overlap(rows[ref][0], observed),
            differences=[i for i, (x, y) in enumerate(zip(rows[ref][0], observed, strict=True)) if x != y],
            engines={k: profile for k, (_, profile) in rows.items()},
            query_sha256=sha256(json.dumps(groups[group]).encode()).hexdigest())
        if "full" in rows:
            audit[group].update(full_vs_prior=overlap(rows["full"][0], rows["prior"][0]),
                                full_vs_current=overlap(rows["full"][0], observed),
                                prior_vs_current=overlap(rows["prior"][0], observed))
        if group in SAMPLED:
            hits, expected = SAMPLED[group]
            require(audit[group]["agreement"]["baseline_hits"] == hits and
                    rows[ref][1]["ordered_sha256"] == expected, "sampled reference drift")
            positional = POSITIONAL_PHRASES if group == "phrases" else expected
            require(rows["full"][1]["ordered_sha256"] == positional,
                    "positional sample drift")
            if group == "phrases":
                require([urls[:10] for urls in deeper] == observed, "inconsistent phrase prefix")
                audit[group]["diagnostic_depth_50"] = {
                    name: sum(len(set(reference) & set(candidate)) for reference, candidate
                              in zip(rows[name][0], deeper, strict=True))
                    for name in ("full", "prior")}
            probes = audit[group]["probes"] = []
            for i, query in enumerate(groups[group]):
                base, got = rows[ref][0][i], observed[i]
                info = {name: data[i] for name, data in details[group].items()}
                literal = query.strip('"')
                origins = [(s, s.index(literal)) for s, _, _ in reference_text if literal in s]
                locations = [(j, tier) for s, j, tier in reference_text if literal in s]
                probes.append(dict(index=i, snippet_count=len(origins), origins=locations,
                    conjunction={k: v[i] for k, v in intersections.items()} if group == 'phrases' else None,
                    snippet_at_edge=any(pos<=2 or len(s)-pos-len(literal)<=2 for s,pos in origins),
                    whole_in_snippet=any(re.search(r"(?<!\w)"+re.escape(literal)+r"(?!\w)",s) for s,_ in origins),
                    non_ascii=not literal.isascii(),
                    full_hits=len(rows["full"][0][i]),
                    prior_in_first_50=(len(set(base)&set(deeper[i])) if group=="phrases" else None),
                    prior_vs_full=len(set(base)&set(rows["full"][0][i])),
                    current_vs_full=len(set(got)&set(rows["full"][0][i])),
                    lengths=[len(t) for t in query.strip('"').split()],
                    candidates={k: v[0] for k, v in info.items()},
                    partial={k: v[1] for k, v in info.items()},
                    reference_hits=len(base), missing=len(set(base)-set(got)),
                    extra=len(set(got)-set(base)), different_ordered_list=base != got))
        print("RANK19", group, audit[group]["agreement"], flush=True)
    for mode, (hits, expected) in PASSAGES.items():
        require(audit[mode]["agreement"]["baseline_hits"] == hits and
                audit[mode]["engines"]["full"]["ordered_sha256"] == expected,
                f"{mode} positional reference differs from 0.16 Passages")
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
    binary, flags, direct = plans["current"]
    plans["current"] = binary, (*flags, "--ram-bootstrap"), direct
    with monitor(stores["current"]) as ingest_peak:
        archive, wall, ingest = validation11.ingest(root, plans, stores, True)
    require(all(all(row[k] == v for k, v in EXPECTED.items()) for row in ingest.values()),
            "WET input drift")
    count = EXPECTED["indexed"]
    result["web"] = out = dict(archive=archive, documents=count, fanout_s=wall,
            queries=PROBES, ingest=ingest, builds={}, sizes={}, tests={}, updates={},
            workspace={"initial_import": ingest_peak})
    require(count == 20955 and len(PROBES) == 106, "unexpected benchmark")
    for name, (binary, flags) in engines.items():
        store = stores[name]
        with monitor(store) as packing:
            call(binary, store, "pack")
        if name == "current":
            out["workspace"]["packing"] = packing
        if name == "current":
            # The initial image and ledger commit inside import. Time that
            # publication, never an idle follow-up refresh on the ready store.
            out["builds"][name] = ingest[name]["bootstrap"]
            publication = out["builds"][name]["report"]
            require(publication["compiled_documents"] == publication["documents"] == count,
                    "incomplete in-memory bootstrap")
            out["workspace"]["first_publication"] = dict(ingest_peak, includes_import=True)
        elif flags:
            out.setdefault("before_publication", {})[name] = storage(store, count)
            out["builds"][name] = publish(binary, store, count)
        out["sizes"][name] = storage(store, count, binary if name == "current" else None)
        print("SIZE19", name, out["sizes"][name]["directory_bytes_per_page"], flush=True)
        save()
        check = call(binary, store, "check")
        require(check["integrity"] == "ok", "integrity failure")
        status = call(binary, store, "stats")
        require(status["documents"] == count, "wrong live count")
        if name == "full":
            with database(store) as db:
                digest = sha256()
                for row in db.execute("SELECT id,url,hex(digest) FROM docs ORDER BY id"):
                    digest.update((json.dumps(row, separators=(",", ":")) + "\n").encode())
                out["docs_sha256"] = digest.hexdigest()
                require(out["docs_sha256"] == DOCS_SHA256, "full index identity changed")
        if name == "current":
            out["sealed"] = check["draft_documents"]
            require(out["sealed"] == count and out["sizes"][name]["sqlite_rows"] == 0,
                    "the native file must own every document")
            require(check["draft_files"] == out["sizes"][name]["files"] > 0,
                    "active file count differs from directory")
            expanded = check["draft_identity"]
            budget = status["budget_bytes"]
            out["budget"] = {k: check.get(k, status["atlas"].get(k))
                             for k in ("active_slot_bytes", "draft_slot_bytes")}
            out["budget"]["total_bytes"] = budget
            if os.environ.get("SIFT_EVALUATE20") == "1":
                out["budget"]["dynamic"] = check.get("dynamic_budget")
                require(out["budget"]["dynamic"] is True and all(
                    budget // 2 < out["budget"][k] <= budget
                    for k in ("active_slot_bytes", "draft_slot_bytes")),
                    "dynamic storage headroom missing on lightly loaded store")
            else:
                require(all(out["budget"][k] == budget // 2 for k in
                            ("active_slot_bytes", "draft_slot_bytes")), "unequal snapshot slots")
        else:
            expanded, _ = identity(store)
        require(expanded == EXPANDED, "ordered URLs, IDs or body hashes differ")
        out["expanded_sha256"] = expanded
    out["audit"] = audit_rankings(root, engines, PROBES, count)
    out["sizes_after_search"] = {
        name: storage(store, count, engines[name][0] if name == "current" else None)
        for name, store in stores.items()}
    save()


def update(root, name, engine, count):
    binary, flags = engine
    store = root/name
    native = binary if name == "current" else None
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
        stats["serving"] = storage(store, count, native)
        start = time.monotonic()
        changed = call(binary, store, *flags, "import", patch, "--tier", "auto")
        stats["import_s"] = time.monotonic()-start
        require(changed["updated"] == 1, "failed recrawl")
        stats["pending_edit"] = storage(store, count, native)
        stats["edit"] = publish(binary, store, count)
        ready(get, count)
        require(stats["edit"]["report"]["compiled_documents"] == 1, "unrelated recompilation")
        require([h["url"] for h in search(get, marker)["results"]] == [url], "missing replacement")
        stats["serving_edit"] = storage(store, count, native)
    stats["after_edit"] = storage(store, count, native)
    with serve(binary, store, flags) as get:
        ready(get, count)
        require([h["url"] for h in search(get, marker)["results"]] == [url], "replacement lost on restart")
        start = time.monotonic()
        require(call(binary, store, "remove", url)["removed"], "failed removal")
        stats["withdraw_s"] = time.monotonic()-start
        require(not search(get, marker)["results"], "withdrawn URL still visible")
        stats["remove"] = publish(binary, store, count-1)
        ready(get, count-1)
        require(not search(get, marker)["results"], "withdrawn URL returned after publication")
        stats["serving_removal"] = storage(store, count-1, native)
    require(call(binary, store, "check")["integrity"] == "ok", "failed post-edit integrity")
    stats["after_removal"] = storage(store, count-1, native)
    return stats


def swap(root, engine, count, questions, old_binary, audit):
    """Rebuild the reduced collection under live readers and recheck all lists."""
    binary, flags = engine
    store = root/"current"
    with database(root/"full") as db:
        source = {doc: (url, digest.hex()) for doc, url, digest in
                  db.execute("SELECT id,url,digest FROM docs ORDER BY id LIMIT ?", (count,))}
    restored = sha256()
    for doc, (url, digest) in source.items():
        restored.update(doc.to_bytes(8, "little") + url.encode() + b"\0" + bytes.fromhex(digest))

    def paths():
        return {p.relative_to(store).as_posix() for p in store.rglob("atlas.sft")}

    # Regenerate the same probes from the *unchanged* positional index.
    # An edit must preserve the terms and phrases too, including partial lists.
    snippets = []
    with serve(old_binary, root/"full", ()) as get:
        for query in questions:
            snippets.extend(hit["snippet"] for hit in search(get, query)["results"])
    groups = {"ordinary": questions, "strict": questions, **sampled_queries(snippets)}
    for group in SAMPLED:
        require(sha256(json.dumps(groups[group]).encode()).hexdigest() == audit[group]["query_sha256"],
                "swap query drift")

    def read(get):
        return {mode: rankings(get, queries, source, strict=mode == "strict")[1]["ordered_sha256"]
                for mode, queries in groups.items()}

    with serve(binary, store, flags) as get:
        generation = ready(get, count)["atlas"]["publication"]
        before = read(get)
        old_paths = paths()
        old = storage(store, count, binary)
        # A first hashed holdout probe can have no matching result. Keep
        # the full audit including empty lists, but poll a nonempty one.
        for watch in questions:
            marker = [r["url"] for r in search(get, watch)["results"]]
            if marker:
                break
        require(marker, "empty reader continuity probe")
        latencies = []
        with monitor(store) as peak, ThreadPoolExecutor(max_workers=1) as pool:
            start = time.monotonic()
            task = pool.submit(call, binary, store, "--snapshot-timeout", "240",
                               "--compact-atlas", "atlas", "refresh")
            while True:
                tick = time.monotonic()
                urls = [r["url"] for r in search(get, watch)["results"]]
                latencies.append((time.monotonic()-tick)*1000)
                require(urls == marker, "reader lost results during publication")
                if task.done():
                    break
                time.sleep(.025)
            report = task.result()
            elapsed = time.monotonic()-start
            current = ready(get, count)["atlas"]["publication"]
            visible = time.monotonic()-start
        require(current > generation and report["documents"] == count, "reader swap not observed")
        after = read(get)
        online = storage(store, count, binary)
        require(before == after, "compaction changed top tens")
    check = call(binary, store, "check")
    final = storage(store, count, binary)
    require(check["integrity"] == "ok" and check["draft_documents"] == count
            and check["draft_identity"] == restored.hexdigest(), "rebuilt identity mismatch")
    new_paths = paths()
    shared = new_paths & old_paths
    require(check["draft_files"] == final["files"] == len(new_paths) and
            old_paths - new_paths and new_paths - old_paths, "generation did not change")
    shared_bytes = sum((store/path).stat().st_size for path in shared)
    overlap = old["snapshot_bytes"] + final["snapshot_bytes"] - shared_bytes
    if report.get("rolling"):
        # This edit affects one original shard plus the one-row delta.
        # Neither path may remain, and the other shards must be unchanged.
        require(report["compacted_buckets"] == 1 and len(old_paths - new_paths) == 2
                and len(new_paths - old_paths) == 1 and shared
                and report["max_snapshot_overlap_bytes"] == overlap,
                "unexpected rolling replacement extent")
        with database(store) as db:
            require(db.execute("SELECT COUNT(*) FROM draft_dead").fetchone()[0] == 0,
                    "tombstones survived forced compaction")
    else:
        require(not shared and final["files"] == 1, "full swap kept previous files")
    return dict(report=report, seconds=elapsed, visible_s=visible,
                previous_publication=generation, publication=current,
                samples=len(latencies), maximum_reader_ms=max(latencies),
                before=old, serving=online, settled=final, monitor=peak,
                snapshot_overlap_lower_bound=overlap, shared_bytes=shared_bytes, shared_files=len(shared),
                before_ordered_sha256=before, after_ordered_sha256=after,
                expanded_sha256=restored.hexdigest())


def comparison(out):
    """Keep process and single-operation costs separate from warm benchmark medians."""
    def measures(name):
        med = out["tests"]["extended"]["medians"][name]
        update = out["updates"][name]
        values = {key: med[key] for key in ("queries_per_second", "p50_us", "p95_us",
                                            "p99_us", "peak_rss_kib", "process_wall_s")}
        # RSS covers the import process, including RAM staging and encoding
        # on the combined path. It is separate from the warm reader peak.
        values["ingest_peak_rss_kib"] = out["ingest"][name]["max_rss_kib"]
        values["initial_publish_s"] = out["builds"][name]["seconds"]
        values.update({key: update[key] for key in ("import_s", "withdraw_s")})
        for stage in ("idle", "edit", "remove"):
            values[stage+"_publish_s"] = update[stage]["seconds"]
            values[stage+"_compiled_documents"] = update[stage]["report"]["compiled_documents"]
        for stage in ("serving", "pending_edit", "serving_edit", "serving_removal"):
            values[stage+"_bytes"] = update[stage]["directory_bytes"]
        return values
    prior, current = measures("prior"), measures("current")
    report = {}
    for key, base in prior.items():
        delta = current[key]-base
        benefit = delta if key == "queries_per_second" else -delta
        report[key] = dict(prior=base, current=current[key], delta=delta,
                           change_pct=100*delta/base if base else None,
                           outcome="improved" if benefit > 0 else "regressed" if benefit < 0 else "same")
    return report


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
        with monitor(root/name) as peak:
            out["updates"][name] = update(root, name, engines[name], out["documents"])
        if name == "current":
            out["workspace"]["recrawl_and_removal"] = peak
        save()
    out["swap"] = swap(root, engines["current"], out["documents"]-1, PROBES, old, out["audit"])
    save()
    fixture = result["multilingual"]["engines"]
    audit = out["audit"]
    observed = [out[k]["current"] for k in ("sizes", "sizes_after_search")]
    observed.extend(out["updates"]["current"][k] for k in ("after_edit", "after_removal"))
    observed.append(out["swap"]["settled"])
    online = [out["updates"]["current"][k] for k in
              ("serving", "pending_edit", "serving_edit", "serving_removal")]
    online.extend([out["swap"]["before"], out["swap"]["serving"]])
    # 0.16 Atlas Balanced was one 17,347,367-byte standalone file.
    # Require the entire collection to fit its exact rational cost, including
    # the ledger, sidecars and pending changes under ordinary operation.
    limit, pages = 17_347_367, 20_955
    result["balanced16_reference"] = dict(bytes=limit, pages=pages)
    result["checks"] = dict(
        at_most_balanced16=all(m["directory_bytes"]*pages <= limit*m["rows"]
                               for m in observed + online),
        online_below_1000=all(m["directory_bytes"] < 1000*m["rows"] for m in online),
        published_below_1000=all(m["directory_bytes"] < 1000*m["rows"] for m in observed),
        ordinary_matches_full=not audit["ordinary"]["differences"],
        strict_matches_full=not audit["strict"]["differences"],
        terms_match_prior=not audit["terms"]["differences"],
        phrases_match_prior=not audit["phrases"]["differences"],
        graded_retained=all(c[m] >= p[m] for c, p in zip(fixture["current"]["samples"],
            fixture["prior"]["samples"], strict=True) for m in ("ndcg10", "mrr10")),
        timing_matches_full=not out["tests"]["extended"]["differences"]["current"],
        live_recrawl_restart_remove=True, compaction_preserved_results=True)
    result["diagnostics"] = {k + "_match_prior": not audit[k]["differences"]
                             for k in ("terms", "phrases")}
    for group in SAMPLED:
        result["diagnostics"][group + "_match_positional"] = (
            audit[group]["engines"]["current"]["ordered_sha256"] ==
            audit[group]["engines"]["full"]["ordered_sha256"])
    result["diagnostics"]["strict_match_prior"] = (
        audit["strict"]["prior_vs_current"]["identical_lists"] == len(PROBES))
    result["comparison"] = comparison(out)
    result["checks"]["no_measured_regression"] = all(
        value["outcome"] != "regressed" for value in result["comparison"].values())
    from peaks19 import audit_peaks
    result["peaks"] = audit_peaks(out)
    result["checks"].update(result["peaks"]["checks"])
    result["merge_eligible"] = all(result["checks"].values())
    if os.environ.get("SIFT_EVALUATE20") == "1":
        from checks20 import pinned
        pinned(result)
    print("CHECKS19", result["checks"], result["diagnostics"], flush=True)
    save()
    if os.getenv("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as summary:
            print("## SIFT frozen replay checks", file=summary)
            print("\nAll required criteria passed." if result["merge_eligible"] else
                  "\n**Keep this candidate off main.**", file=summary)
            print("\nThese checks use the 0.16 Passages ordinary and strict positional controls "
                  "and the 0.16 Balanced file size as the total collection ceiling.", file=summary)
            print("\n| Check | Result |\n|---|---|", file=summary)
            for key, passed in result["checks"].items():
                print("|", key, "|", "Pass" if passed else "Fail", "|", file=summary)
            print("\nTop-ten agreement. Ordered URLs are required.", file=summary)
            print("\n| Set | Shared hits | Identical lists |\n|---|---:|---:|", file=summary)
            for group in ("ordinary", "strict", "terms", "phrases"):
                row = audit[group]["agreement"]
                print(f"| {group} ({audit[group]['reference']}) | {row['common_hits']} / {row['baseline_hits']} | "
                      f"{row['identical_lists']} / {row['queries']} |", file=summary)
            pos = audit["phrases"]["full_vs_current"]
            print(f"\nAdditional positional phrase comparison {pos['common_hits']} / "
                  f"{pos['baseline_hits']} hits.", file=summary)
            print("\nWarm reader medians include process RSS and wall time measured over the "
                  "whole command. Build and update costs are single observations.", file=summary)
            print("\n| Metric | Prior | Candidate | Change | Direction |\n|---|---:|---:|---:|---|", file=summary)
            for key, row in result["comparison"].items():
                pct = "—" if row["change_pct"] is None else f'{row["change_pct"]:+.2f}%'
                print(f"| {key} | {row['prior']:.7g} | {row['current']:.7g} | {pct} | "
                      f"{row['outcome']} |", file=summary)
            print("\nDirectory bytes include all collection files. Temporary staging peaks are "
                  "sampled separately from published and ordinary update sizes.", file=summary)
            print("\n| State | Bytes |\n|---|---:|", file=summary)
            for stage, sample in out["workspace"].items():
                print("|", stage, "peak |", sample["sampled_peak_bytes"], "|", file=summary)
            print("| Rebuild peak |", out["swap"]["monitor"]["sampled_peak_bytes"], "|", file=summary)
            print("| Settled after rebuild |", out["swap"]["settled"]["directory_bytes"], "|", file=summary)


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
               "current": (current, ("--balanced", "--snapshot-swap"))}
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
