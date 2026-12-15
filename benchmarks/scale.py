"""Measure steady ingestion, mixed search and repacking on larger disposable stores."""
import argparse
import json
import os
from pathlib import Path
import runpy
import sqlite3
import subprocess
import tempfile
import time
from contextlib import closing


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--wet", action="store_true", help="stream up to 50,000 Common Crawl records")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    if hasattr(os, "sched_getaffinity"):
        cpu = min(os.sched_getaffinity(0))
        os.sched_setaffinity(0, {cpu})
        print(f"CPU pinned to logical processor {cpu}", flush=True)
    with tempfile.TemporaryDirectory(prefix="sift-scale-") as temp:
        root = Path(temp)
        store = root / "data"

        def call(*cmd):
            return json.loads(subprocess.check_output([binary, "--dir", store, *cmd], env=env))

        if args.wet:
            stream = runpy.run_path(str(Path(__file__).resolve().with_name("web.py")))["stream"]
            queries = ["news", "information", "travel", "computer", "contact", "design",
                       '"new york"', "science OR research", "intitle:home", "data -policy"]
        else:
            documents = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools" / "benchmark.py"))["documents"]
            fixture = root / "input.jsonl"
            with fixture.open("w", encoding="utf8") as fp:
                for doc in documents(120000):
                    print(json.dumps(doc), file=fp)
            cmd = ["import", fixture]
            # Retain the 0.6 query mix and exercise the larger replay limit separately.
            queries = ["solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107",
                       "observation 42", "w25 site:journal5.example", "intitle:robotics",
                       "field", "field OR radio"]

        start = time.monotonic()
        if args.wet:
            # One download, three independent stores. Compare URL interning
            # before changing retention. Ingestion time is shared across all three.
            plain = store
            variants = [root / "prefixes", root / "prefixes-256"]
            for store in variants:
                assert call("init", "--compact-urls")["compact_urls"]
            store = plain
            reports = stream([binary] * 3, [plain, *variants], 50000, env,
                             import_options=[(), (), ("--display-budget-bytes", "256")])
            source = reports[0]
            assert all(r["indexed"] == source["indexed"] for r in reports), reports
        else:
            source = call(*cmd)
        print("LOAD", round(time.monotonic() - start, 3), json.dumps(source), flush=True)
        assert source["indexed"] > 0 and not list(root.rglob("*.wet*"))
        if not args.wet:
            assert source["indexed"] == 120000

        def measure(phase):
            assert call("check")["integrity"] == "ok"
            out = call("bench", "--iterations", "100", *(a for q in queries for a in ("--query", q)))
            stats = out.pop("store")
            with closing(sqlite3.connect(store / "sift.sqlite3")) as con:
                out["index_bytes"] = con.execute(
                    "SELECT sum(pgsize) FROM dbstat WHERE substr(name,1,4)='fts_' "
                    "OR substr(name,1,7)='packed_'").fetchone()[0]
            out.update(documents=stats["documents"], used_bytes=stats["database_used_bytes"],
                       tiers=stats["tiers"], **stats["index"])
            print("SCALE", phase, json.dumps(out), flush=True)
            assert out["documents"] == out["packed_documents"] + out["pending_documents"]
            assert out["packed_documents"] > 0, "automatic packing never ran"
            results = [call("search", q, "--lexical", "--limit", "10") for q in queries]
            return out, [[r["url"] for r in page["results"]] for page in results]

        def order(q):
            response = call("search", q, "--lexical", "--limit", "100")
            return [(h["url"], h["title"]) for h in response["results"]]

        # More than 393,216 postings. Before consolidation this runs the
        # general mixed-index scorer. Afterwards it uses block-max replay.
        replay = "field OR notes OR observation OR notebook"
        extra = ['"radio field"', "solar w10", "radio OR w32", "w635 OR w38", replay]
        _, baseline = measure("automatic")
        before = [] if args.wet else [order(q) for q in extra]
        print("PACK", json.dumps(call("pack")), flush=True)
        new, comparison = measure("packed")
        assert new["pending_documents"] == 0
        assert new["documents"] == source["indexed"]
        assert baseline == comparison, "result order changed after consolidation"
        print("PARITY", len(queries), "ordered result lists matched", flush=True)
        if args.wet:
            def supported():
                hits = [call("search", q, "--lexical", "--limit", "10", "--evidence") for q in queries]
                return sum(hit["evidence"]["spans_cover_query"]
                           for page in hits for hit in page["results"])
            print("SUPPORTED packed", supported(), flush=True)
            for store, phase in zip(variants, ["prefixes", "prefixes-256"], strict=True):
                call("pack")
                row, order_after = measure(phase)
                assert row["documents"] == new["documents"] and row["pending_documents"] == 0
                assert comparison == order_after, "storage policy changed ordered URLs"
                print("SUPPORTED", phase, supported(), flush=True)
            assert not list(root.rglob("*.wet*"))
        if not args.wet:
            after = [order(q) for q in extra]
            assert before == after and len(after[-1]) == 100, "block-max replay diverged"
            print("REPLAY top-100 matches mixed-index oracle", flush=True)
            # Only mutate this temporary fixture after all size and speed
            # measurements. Invalid optional hints must fail open to exact reads.
            with closing(sqlite3.connect(store / "sift.sqlite3")) as con:
                n = con.execute("UPDATE packed_routes SET data=zeroblob(length(data))").rowcount
                con.commit()
            assert n > 0 and after == [order(q) for q in extra]
            print("ROUTE_FALLBACK", n, "damaged hints safely ignored", flush=True)


if __name__ == "__main__":
    main()
