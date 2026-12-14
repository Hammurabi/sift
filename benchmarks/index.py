"""Before/after storage and query benchmark. --wet streams one public archive sample."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import runpy
import sqlite3
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--wet", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    if hasattr(os, "sched_getaffinity"):
        cpu = min(os.sched_getaffinity(0))
        os.sched_setaffinity(0, {cpu})
        print(f"CPU pinned to logical processor {cpu}", flush=True)
    with tempfile.TemporaryDirectory(prefix="sift-index-") as temp:
        root = Path(temp)
        store = root / "store"
        db = store / "sift.sqlite3"

        def call(*cmd):
            return json.loads(subprocess.check_output([binary, "--dir", store, *cmd], env=env))

        if args.wet:
            queries = ["news", "information", "travel", "computer", "contact", "design",
                       '"new york"', "science OR research", "intitle:home", "data -policy"]
            source = call("seed", "--files", "1", "--limit", "5000", "--input-mib", "512",
                          "--seed", "pilot-a")
            print("WET", json.dumps(source), flush=True)
            # discarded_wet reports deletion of a user-supplied local file.
            # seed streams HTTP directly and has no input file to unlink.
            assert source["indexed"] > 0 and not list(root.rglob("*.wet*"))
        else:
            documents = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools" / "benchmark.py"))["documents"]
            fixture = root / "input.jsonl"
            with fixture.open("w", encoding="utf8") as fp:
                for doc in documents(10000):
                    print(json.dumps(doc), file=fp)
            assert call("import", fixture)["indexed"] == 10000
            queries = ["solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107",
                       "observation 42", "w25 site:journal5.example", "intitle:robotics"]

        assert call("stats")["index"]["packed_documents"] == 0
        with closing(sqlite3.connect(db)) as con:
            con.execute("INSERT INTO fts(fts) VALUES('optimize')")
            con.commit()
            con.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()

        def measure(name):
            assert call("check")["integrity"] == "ok"
            out = call("bench", "--iterations", "400", *(a for q in queries for a in ("--query", q)))
            stats = out.pop("store")
            with closing(sqlite3.connect(db)) as con:
                con.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()
                out["index_bytes"] = con.execute(
                    "SELECT sum(pgsize) FROM dbstat WHERE substr(name,1,4)='fts_' "
                    "OR substr(name,1,7)='packed_'").fetchone()[0]
            out.update(documents=stats["documents"], used_bytes=stats["database_used_bytes"],
                       file_bytes=db.stat().st_size, **stats["index"])
            print("INDEX", name, json.dumps(out), flush=True)
            results = [call("search", q, "--lexical", "--limit", "10") for q in queries]
            return out, [[r["url"] for r in page["results"]] for page in results]

        old, baseline = measure("fts5")
        print("PACK", json.dumps(call("pack")), flush=True)
        new, comparison = measure("positional")
        assert new["packed_documents"] == old["documents"] and not new["pending_documents"]
        parity = sum(a == b for a, b in zip(baseline, comparison))
        print("DELTA", json.dumps(dict(
            identical_top10=parity, queries=len(queries),
            index_saving_pct=100 * (1 - new["index_bytes"] / old["index_bytes"]),
            database_saving_pct=100 * (1 - new["used_bytes"] / old["used_bytes"]),
            qps_factor=new["queries_per_second"] / old["queries_per_second"])), flush=True)
        if not args.wet:
            assert parity == len(queries), "top ten changed on the deterministic workload"


if __name__ == "__main__":
    main()
