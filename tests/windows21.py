"""Global WET append across a torn input and more than 32,768 accepted pages."""
import gzip
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile

capture = runpy.run_path(str(Path(__file__).with_name("ram_bootstrap.py")))["capture"]

def exercise(binary, root, *, exact=False):
    def call(*args, data=b"", fail=False):
        result = subprocess.run([binary, "--dir", root, "--ram-mib", "512", *args],
                                input=data, capture_output=True, timeout=180)
        assert bool(result.returncode) == fail, (args, result.stderr, result.stdout[:256])
        return None if fail else json.loads(result.stdout)

    def publish(data, pages, *extra, fail=False):
        return call("--balanced", "--snapshot-swap", "--staged", *(["--exact-phrases"] if exact else []), *extra,
                    "import", "-", "--format", "wet", "--publish-pages", str(pages),
                    data=data, fail=fail)

    def hits(text):
        return [r["url"] for r in call("search", "--lexical", "--", text)["results"]]

    def record(i):
        key = "corundum" if i == 1 else "selenographic" if i == 33000 else "polar"
        return capture(str(i), f"Bulletin {i}\nA {key} observatory near station {i}.")

    start = b"".join(record(i) for i in range(256))
    publish(start, 128, "--ram-bootstrap", fail=True)
    publish(start + b"bad record\r\n", 128, fail=True)
    # Both complete producer batches were durable before the malformed record.
    first = call("check")
    assert first["draft_documents"] == 256 and first["rolling"]
    replay = publish(gzip.compress(start), 128)
    assert replay["publications"] == 0 and replay["duplicate"] == 256
    assert call("check")["draft_identity"] == first["draft_identity"]
    stream = b"".join(record(i) for i in range(33001))
    stats = publish(stream, 4096)
    assert stats["submitted"] == 33001 and stats["indexed"] == 32745
    assert stats["publications"] == 8 and stats["largest_window"] == 4096
    assert stats["stop"] == "complete" and stats["publication_peak_bytes"] > 0
    check = call("check")
    assert check["draft_documents"] == 33001 and check["draft_files"] >= 10
    assert hits("corundum") == ["https://example.test/1"]
    assert hits("selenographic") == ["https://example.test/33000"]

    conflict = capture("1", "An updated document\nCartographic evidence.", 2026)
    duplicate = record(1).replace(b"example.test/1\r\n", b"example.test/another\r\n")
    stats = publish(conflict + duplicate, 32)
    assert stats["skipped_conflicting_urls"] == 1 and stats["duplicate"] == 1
    assert stats["stop"] != "complete" and stats["publications"] == 0
    assert call("check")["draft_identity"] == check["draft_identity"]
    assert call("--staged", "import", "-", "--format", "wet", data=conflict)["updated"] == 1
    publish(record(33001), 32, fail=True)
    call("atlas", "refresh")
    assert hits("cartographic") == ["https://example.test/1"] and not hits("corundum")
    assert call("remove", "https://example.test/1")["removed"]
    assert publish(record(1), 32)["blocked"] == 1
    assert publish(record(33001), 32)["indexed"] == 1
    assert call("check")["draft_documents"] == 33001
    assert not hits("cartographic") and not hits("corundum")

if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        exercise(Path(sys.argv[1]).resolve(strict=True), Path(work) / "db")
    print("Verified 33,001 global pages, append replay, conflicts, recrawls and withdrawals.")
