"""Charge a live generation larger than half a fixed budget, then replace a range.

This deterministic high-entropy fixture tests admission, independently of WET accuracy.
"""
import json
from pathlib import Path
import random
import runpy
import subprocess
import sys
import tempfile

capture = runpy.run_path(str(Path(__file__).with_name("ram_bootstrap.py")))["capture"]


def tight_budget(binary, root):
    """The update fits. A full-range rewrite and a large seed file do not."""
    base = [binary, "--dir", root, "--ram-mib", "1024"]
    def run(*args, data=b""):
        return subprocess.run([*base, *args], input=data, capture_output=True, timeout=180)
    def call(*args, data=b""):
        result = run(*args, data=data)
        assert not result.returncode, (args, result.stderr)
        return json.loads(result.stdout)

    n = 20_000
    rng = random.Random(200)
    alphabet = tuple(map(chr, range(0x4e00, 0x9fff)))
    entries = (capture(str(i), f"Record {i} on lunar mapping\n" +
                       "".join(rng.choices(alphabet, k=294))) for i in range(n))
    feed = ("--staged", "import", "-", "--format", "wet")
    report = call("--balanced", "--snapshot-swap", "--max-storage", "16MiB", "--ram-bootstrap",
                  *feed, data=b"".join(entries))["bootstrap"]["report"]
    assert report["publication_peak_bytes"] <= 16 << 20
    edit = capture(str(n-1), "Cartography\nA unique selenographic map.", 2026)
    assert call(*feed, data=edit)["updated"] == 1
    refreshed = call("atlas", "refresh")
    assert refreshed["compiled_documents"] == 1 and refreshed["compacted_buckets"] == 0
    assert call("search", "--lexical", "--", "selenographic")["results"][0]["url"].endswith(f"/{n-1}")
    before = call("check")["draft_identity"]
    compact = run("--compact-atlas", "atlas", "refresh")
    assert compact.returncode and b"remaining slot capacity" in compact.stderr, compact.stderr
    assert call("check")["draft_identity"] == before
    seeds = root.parent / "sites.txt"
    seeds.write_text("".join(f"https://station{i}.example/" + "z"*512 + "\n"
                             for i in range(6000)), encoding="utf-8")
    rejected = run("seeds", seeds, "--max-queue", "1")
    assert rejected.returncode and b"WAL checkpoint" in rejected.stderr, rejected.stderr
    assert call("seeds") == {"registered": 0, "waiting": 0}
    assert call("stats")["queue"] == 0
    assert sum(p.stat().st_size for p in root.rglob("*") if p.is_file()) <= 16 << 20


def exercise(binary, root):
    base = [binary, "--dir", root, "--ram-mib", "1024"]
    def call(*args, data=b""):
        return json.loads(subprocess.check_output([*base, *args], input=data, timeout=180))
    def amount():
        return sum(p.stat().st_size for p in root.rglob("*") if p.is_file())

    n = 20_000
    rng = random.Random(200)
    alphabet = tuple(map(chr, range(0x4e00, 0x9fff)))
    entries = (capture(str(i), f"Record {i} on lunar mapping\n" +
                       "".join(rng.choices(alphabet, k=264))) for i in range(n))
    feed = ("--staged", "import", "-", "--format", "wet")
    report = call("--balanced", "--snapshot-swap", "--max-storage", "20MB", "--ram-bootstrap",
                  *feed, data=b"".join(entries))["bootstrap"]["report"]
    budget = call("stats")["budget_bytes"]
    assert budget == 20_000_000 and report["documents"] == n, (budget, report)
    assert budget // 2 < report["bytes"] < amount() <= budget, (report, amount())
    assert report["publication_peak_bytes"] <= budget
    initial = amount()
    assert call(*feed, data=capture(str(n-1), "Cartography\nA unique selenographic map.", 2026))["updated"] == 1
    edit = call("atlas", "refresh")
    assert edit["compiled_documents"] == 1 and edit["publication_peak_bytes"] <= budget
    compact = call("--compact-atlas", "atlas", "refresh")
    assert compact["compacted_buckets"] == 1 and compact["publication_peak_bytes"] <= budget
    assert call("check")["draft_documents"] == n and amount() <= budget
    assert call("search", "--lexical", "--", "selenographic")["results"][0]["url"].endswith(f"/{n-1}")
    print(json.dumps(dict(documents=n, configured=budget, active=report["bytes"],
          published=initial, bootstrap_peak=report["publication_peak_bytes"],
          edit_peak=edit["publication_peak_bytes"], swap_peak=compact["publication_peak_bytes"],
          settled=amount())))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        tight_budget(Path(sys.argv[1]).resolve(strict=True), Path(work) / "tight")
    with tempfile.TemporaryDirectory() as work:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(work))
