"""One word appears more than 2^24 times in a single input window."""
from hashlib import sha256
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile

capture = runpy.run_path(str(Path(__file__).resolve().parents[1]/"tests"/"ram_bootstrap.py"))["capture"]


def run(binary, root):
    def call(*args):
        return json.loads(subprocess.check_output([binary, "--dir", root/"db", "--ram-mib","2048",
                                                   *args], timeout=180))

    wet = root / "input.wet"
    n, repeats = 80, 240_000
    with wet.open("wb") as stream:
        for i in range(n):
            stream.write(capture(str(i), f"Bulletin {i}\n" + "a " * repeats + f"end{i}"))
    row = call("--balanced", "--snapshot-swap", "--exact-phrases", "--staged",
               "import", wet, "--format", "wet", "--publish-pages", "80")
    if row["indexed"] != n or row["publications"] != 1:
        raise RuntimeError(row)
    before = call("check")
    if not before["exact_phrases"] or before["draft_files"] < 2:
        raise RuntimeError(before)
    call("--compact-atlas", "atlas", "refresh")
    after = call("check")
    if after["draft_identity"] != before["draft_identity"] or after["draft_files"] < 2:
        raise RuntimeError(after)
    for i in (0, n-1):
        results = call("search", "--lexical", "--", f'"a a end{i}"')
        if results["partial"] or [h["url"] for h in results["results"]] != [f"https://example.test/{i}"]:
            raise RuntimeError("lost phrase at tail of repeated document")
    return dict(binary_sha256=sha256(binary.read_bytes()).hexdigest(), pages=n,
                occurrences=n*repeats, input_windows=row["publications"],
                ranges_before=before["draft_files"], ranges_after=after["draft_files"],
                identity=before["draft_identity"], verified_tails=2)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        print(json.dumps(run(Path(sys.argv[1]).resolve(strict=True), Path(work))))
