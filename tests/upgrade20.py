"""Open a real 0.19a multi-range store, then edit and compact it with 0.20a."""
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile

capture = runpy.run_path(str(Path(__file__).with_name("ram_bootstrap.py")))["capture"]


def exercise(old, current, store):
    def call(binary, *args, data=b""):
        return json.loads(subprocess.check_output(
            [binary, "--dir", store, "--ram-mib", "512", *args], input=data, timeout=120))

    items = []
    for i in range(5000):
        phrase = "desert observatory" if i % 731 == 0 else "polar observatory"
        items.append(capture(str(i), f"Bulletin {i}\nA {phrase} at elevation {i + 33}"))
    flags = ("--balanced", "--snapshot-swap", "--staged", "--ram-bootstrap")
    ingest = ("import", "-", "--format", "wet")
    call(old, *flags, *ingest, data=b"".join(items))
    baseline = call(old, "check")
    assert baseline["draft_files"] == 2

    def answers(binary):
        return [[(row["id"], row["url"]) for row in
                 call(binary, "search", "--lexical", "--", q)["results"]]
                for q in ["desert", '"desert observatory"', "polar -desert", "bulletin"]]

    before = answers(old)
    assert before[0] and before[1]
    opened = call(current, "check")
    assert opened["draft_identity"] == baseline["draft_identity"]
    assert opened["dynamic_budget"] is False
    assert opened["active_slot_bytes"] == opened["draft_slot_bytes"]
    assert answers(current) == before
    replacement = capture("0", "Pastures\nA unique heliotrope in bloom.", 2026)
    assert call(current, *ingest, data=replacement)["updated"] == 1
    assert call(current, "atlas", "refresh")["compiled_documents"] == 1
    after = answers(current)
    assert len(after[0]) == len(before[0]) - 1
    assert call(current, "--compact-atlas", "atlas", "refresh")["compacted_buckets"] == 1
    assert answers(current) == after
    assert call(current, "search", "--lexical", "heliotrope")["results"][0]["url"].endswith("/0")
    final = call(current, "check")
    assert final["draft_documents"] == 5000 and final["dynamic_budget"] is False


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        exercise(*map(lambda s: Path(s).resolve(strict=True), sys.argv[1:]), Path(work))
    print("Verified 0.19a readers, edits, mixed generations, and compaction with 0.20a.")
