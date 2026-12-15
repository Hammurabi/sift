"""Exercise process budgets against one directory before and after a pack."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory() as root:
        base = [str(binary), "--dir", root]

        def run(*args, data=None):
            return json.loads(subprocess.check_output([*base, *args], input=data))

        for invalid in ("0", "31", "-1", "1048577", "4GB"):
            assert subprocess.run([*base, "init", "--ram-mb", invalid], capture_output=True).returncode
        low = run("init", "--ram-mb", "32")["memory"]
        assert low["ram_mb"] == 32 and not low["hard_limit"]
        assert run("stats")["memory"]["ram_mb"] == 1024
        high = run("--ram-mib", "8192", "stats")["memory"]
        for key in ["sqlite_kib_per_connection", "mmap_bytes_per_connection",
                    "staging_bytes_per_packer", "import_batch_docs", "max_rank_sources_in_memory"]:
            assert low[key] < high[key], (key, low, high)
        for key, amount in low["per_reader_bytes"].items():
            assert amount < high["per_reader_bytes"][key]
        docs = [dict(title=f"Galaxy map {i}", url=f"https://galaxy.example/n/{i}",
                     text=f"Stars and galaxies {i} " + ("spiral telescope observation " * 7),
                     timestamp=4000000000, quality=(i % 50)/50) for i in range(1250)]
        result = run("import", "-", "--ram-mb", "32", "--format", "jsonl",
                     data="".join(json.dumps(d) + "\n" for d in docs).encode())
        assert result["indexed"] == len(docs)
        run("pack", "--ram-mb", "32")
        run("check")
        q = ["search", "stars", "--lexical"]
        small = run(*q, "--ram-mb", "32")
        large = run("--ram-mb", "8192", *q)
        assert small["results"] == large["results"] and small["candidates"] == 1101
        stats = run("--ram-mb", "32", "bench", "--iterations", "20", "--query", "stars")["bounds"]
        assert stats["pruned"] > 0 and stats["cache_bytes"] <= low["per_reader_bytes"]["bounds"]
        print("MEMORY", json.dumps(dict(low=low, high=high, counters=stats)))


if __name__ == "__main__":
    main()
