"""Repeat the v4 low-space, WAL, interruption and streaming fixtures on v5."""
from hashlib import sha256
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile


def fixture(name):
    return runpy.run_path(str(Path(__file__).with_name(name + ".py")))


def run(binary):
    data = dict(binary_sha256=sha256(binary.read_bytes()).hexdigest())
    with tempfile.TemporaryDirectory() as work:
        root = Path(work).resolve()
        allocation = fixture("allocation21")
        faults = allocation["faults"]
        faults["FLAGS"].append("--exact-phrases")
        data["allocation"] = allocation["check"](faults["Fixture"](binary, root), root)
        for key in ("windows", "volume", "wal"):
            store = root / ("exact-" + key)
            result = fixture(key + "21")["exercise"](binary, store, exact=True)
            check = json.loads(subprocess.check_output([binary, "--dir", store, "check"], timeout=60))
            if not check.get("exact_phrases") or check["integrity"] != "ok":
                raise RuntimeError("incorrect recovery format")
            data[key] = dict(result or {}, verified=check["draft_documents"])
    return data


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("run without -O")
    print(json.dumps(run(Path(sys.argv[1]).resolve(strict=True))))
