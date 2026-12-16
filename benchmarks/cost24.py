"""Measure word-order encodings on the fixed 0.21a million without a candidate store.

Each invocation of the diagnostic sees exactly one 20,000-document window.
The original positional binary is used only for the existing archive selector
and exclusions. The output contains aggregate measurements and input hashes.
"""
import argparse
from hashlib import sha256
import json
import math
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import global21 as g
import unseen20 as wet
from evaluate19 import PREVIOUS, require

ARCHIVE = HERE.parent / "docs" / "global-million-0.21a.json"
IDENTITY = "fe9ce4d7867f661ad61775c8545c07d47dcee02fa2a121368c94498b20b4760c"


def measure(binary, path, pairs):
    """Send canonical URL and unmodified body as two u32-LE length-prefixed fields."""
    message = bytearray()
    with path.open("rb") as source:
        for (url, _), (_, body) in zip(pairs, wet.records(source), strict=True):
            for field in (url.encode("utf-8"), body):
                message.extend(struct.pack("<I", len(field)))
                message.extend(field)
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    output = subprocess.run([binary], input=message, env=env, capture_output=True,
                            timeout=1800, check=False)
    require(output.returncode == 0, f"diagnostic exit {output.returncode}")
    metrics = json.loads(output.stdout)
    require(isinstance(metrics, dict) and all(
        re.fullmatch(r"[a-zA-Z][a-zA-Z0-9_]{0,80}", key) and
        (type(value) is int or (type(value) is float and math.isfinite(value)))
        for key, value in metrics.items()), "expected finite aggregate counters")
    require(metrics.get("documents") == len(pairs) and metrics.get("tokens", 0) > 0,
            "diagnostic did not account for the entire batch")
    return metrics


def run(root, control, example, report, old, save):
    urls, bodies, denied = g.exclusions(root, control)
    with tempfile.TemporaryFile(dir=root) as manifest:
        report["manifest_sha256"] = wet.download(wet.MANIFEST, manifest)
        pool = g.objects(manifest, denied)
    expected = old["objects"]
    require(report["manifest_sha256"] == old["manifest_sha256"] and
            [r["object"] for r in expected] == pool[:len(expected)],
            "manifest or selection order changed")
    n, digest = 0, sha256()
    for record in expected:
        require(shutil.disk_usage(root).free > (2 << 30), "insufficient selector workspace")
        info = {"object": record["object"]}
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            path = Path(tmp) / "batch.wet"
            pairs = g.choose(root, control, info["object"], urls, bodies, path, info)
            require(len(pairs) == g.BATCH and all(info[k] == record[k] for k in
                    ("uncompressed_sha256", "selection_sha256", "source_bytes")),
                    "archive or selected WET input changed")
            for url, body_digest in pairs:
                n += 1
                g.fold(digest, n, url, body_digest)
            probes = json.dumps(wet.questions(path, info["selection_sha256"])).encode()
            info.update(indexed=n, expanded_sha256=digest.hexdigest(),
                        pool_sha256=sha256(probes).hexdigest())
            require(all(info[k] == record[k] for k in ("indexed", "expanded_sha256", "pool_sha256")),
                    "ordered identity or query pool mismatch")
            start = time.monotonic()
            info["metrics"] = measure(example, path, pairs)
            info["measurement_seconds"] = time.monotonic() - start
        totals = report["totals"]
        require(not totals or totals.keys() == info["metrics"].keys(), "counter schema changed")
        for key, value in info["metrics"].items():
            totals[key] = totals.get(key, 0) + value
        report["objects"].append(info)
        report.update(ingested=n, expanded_sha256=digest.hexdigest())
        save()
        print("Verified and measured", n, "pages", flush=True)
    require(n == report["target"] == report["totals"]["documents"] and
            len(urls) == len(bodies) == n + report["prior_excluded"] and
            digest.hexdigest() == old["expanded_sha256"], "global identity mismatch")
    report["complete"] = True
    save()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("control", type=Path)
    parser.add_argument("example", type=Path)
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    control = args.control.resolve(strict=True)
    example = args.example.resolve(strict=True)
    old = json.loads(ARCHIVE.read_text(encoding="utf-8"))
    require(old["complete"] and old["baseline_revision"] == PREVIOUS and
            old["target"] == 1_000_000 and old["prior_excluded"] == 120_955 and
            old["batch_pages"] == g.BATCH == 20_000 and len(old["objects"]) == 50 and
            old["expanded_sha256"] == IDENTITY, "invalid 0.21a control")
    root = args.workspace.resolve()
    require(not root.exists() and not args.output.exists(), "use a fresh workspace and output")
    root.mkdir(parents=True)
    report = dict(revision=os.getenv("GITHUB_SHA"), baseline_revision=PREVIOUS,
                  compared_with=old["revision"], target=old["target"], batch_pages=g.BATCH,
                  prior_excluded=old["prior_excluded"], complete=False, objects=[], totals={},
                  versions={"full": sha256(control.read_bytes()).hexdigest(),
                            "example": sha256(example.read_bytes()).hexdigest()})

    def save():
        with tempfile.NamedTemporaryFile(mode="w", dir=args.output.parent, delete=False) as tmp:
            json.dump(report, tmp, allow_nan=False, separators=(",", ":"))
            tmp.write("\n")
        os.replace(tmp.name, args.output)

    save()
    run(root, control, example, report, old, save)
    print("Verified million-page identity", report["expanded_sha256"], flush=True)


if __name__ == "__main__":
    main()
