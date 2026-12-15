"""Lucene 9.12.3 component accounting on controlled synthetic fixtures.

From the repository root run bash benchmarks/suite/lucene.sh, then
python3 -I benchmarks/suite/diagnostic13.py. The regular writer is a separate
control. The diagnostic writers disable compound files for flush and merge,
then merge into a single segment. This is a storage test, not a timing test.
"""
import hashlib
import json
import os
import subprocess
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[2]
JAVA = ["java", "-Xmx384m", "-XX:ActiveProcessorCount=1", "-cp",
        os.pathsep.join(str(ROOT / p) for p in ("target/suite/lucene","target/suite/lucene/*")), "SuiteLucene"]
EXTENSIONS = {
    "fields": {"fdt", "fdm", "fdx"},
    "terms": {"tim", "tip", "tmd"},
    "docs": {"doc"},
    "positions": {"pos", "pay"},
    "norms": {"nvd", "nvm"},
    "docvalues": {"dvd", "dvm"},
    "compound": {"cfs", "cfe"},
}


def account(path):
    sizes = {k: 0 for k in (*EXTENSIONS, "other")}
    for file in path.iterdir():
        ext = file.suffix[1:]
        key = next((name for name, group in EXTENSIONS.items() if ext in group), "other")
        sizes[key] += file.stat().st_size
    return {k: v for k, v in sizes.items() if v}


def fixture(kind):
    # Equal-width tokens and equal document lengths. Uniform terms have TF=1.
    # For 1024 documents there are eight full 128-ID blocks per uniform term.
    n = 1027 if kind == "tail" else 1024
    bodies = []
    for i in range(n):
        counts = {"singleton": (i,), "pair": (i // 2,), "uniform": (0,),
                  "tail": (0,), "mixed": (i, i // 2, i // 16, 0)}[kind]
        bodies.append([f"word{j:02d}x{counts[j % len(counts)]:04d}" for j in range(64)])
    data = "".join(f"{i+1}\thttps://bench.example/{i+1}\trecord {i+1}\t{' '.join(body)}\n"
                   for i, body in enumerate(bodies))
    # Include post-block boundaries, singleton probes, misses, and OR queries.
    probes = [bodies[i][j] for i in (0, 127, 128, n - 1) for j in range(4)]
    probes += ["absent", bodies[0][0] + "\t" + bodies[-1][0]]
    commands = "".join(f"QUERY\t10\t{probe}\n" for probe in probes)
    sets = list(map(set, bodies))
    expected = []
    for probe in probes:
        terms = probe.split("\t")
        matches = {i + 1 for i, words in enumerate(sets) if words.intersection(terms)}
        expected.append((sum(terms[0] in words for words in sets), matches))
    return data.encode("utf-8"), n, commands, expected


def run(path, *args, commands=""):
    result = subprocess.run([*JAVA, path, *args], input=commands, capture_output=True,
                            text=True, encoding="utf-8", timeout=120)
    if result.returncode:
        raise RuntimeError(result.stderr or result.stdout)
    return result.stdout.splitlines()


def measure(root, kind, schema, codec):
    data, n, commands, expected = fixture(kind)
    source = root / f"{kind}.tsv"
    source.write_bytes(data)
    path = root / f"{kind}-{schema}-{codec}"
    path.mkdir()
    control = schema == "control"
    if control:
        run(path, "write", source)
        lines = run(path, "read", commands="COUNT\n" + commands)
        if lines[:2] != ["READY", str(n)]:
            raise ValueError("Invalid control reader")
        hits = lines[2:]
    else:
        lines = run(path, "diagnostic", source, schema, codec, commands=commands)
        marker, size, verified, mapping = lines[0].split("\t")
        if (marker, int(verified), int(mapping)) != ("SIZE", n, n * 4):
            raise ValueError("Invalid field verification count")
        hits = []
        for line, (df, _) in zip(lines[1:], expected, strict=True):
            tag, actual, payload = line.split("\t")
            if tag != "HITS" or int(actual) != df:
                raise ValueError("Unexpected term frequency")
            hits.append(payload)
    for hit, (_, matches) in zip(hits, expected, strict=True):
        ids = list(map(int, hit.split()))
        if len(set(ids)) != len(ids) or len(ids) != min(10, len(matches)) or not matches.issuperset(ids):
            raise ValueError("Unexpected result IDs")
    buckets = account(path)
    total = sum(buckets.values())
    if not control and ("compound" in buckets or int(size) != total):
        raise ValueError("Lucene directory and filesystem byte totals disagree or CFS present")
    result = {"n": n, "bytes": total, "components": buckets}
    if not control:
        result.update(verified=n, id_parity=len(hits), id_map_payload_ram=int(mapping))
    return result, hits


def main():
    rows = {}
    with tempfile.TemporaryDirectory(prefix="sift-diagnostic13-") as tmp:
        root = Path(tmp)
        rows["control"], control = measure(root, "mixed", "control", "best")
        for schema in ("body", "fields"):
            for codec in ("speed", "best"):
                row, hits = measure(root, "mixed", schema, codec)
                if hits != control:
                    raise ValueError("Body ranking changed across field or codec settings")
                rows[f"{schema}_{codec}"] = row
        for kind in ("singleton", "pair", "uniform", "tail"):
            rows[kind], _ = measure(root, kind, "body", "best")
    print("DIAG13 " + json.dumps({
        "lucene": "9.12.3", "input": "generated, 64 terms/doc, fixed widths",
        "mixed_sha256": hashlib.sha256(fixture("mixed")[0]).hexdigest(),
        "control": "original writer, normal compound file policy",
        "trials": "one segment, no CFS, stored ID vs int[] parity, all fields checked",
        "fields": "URL and title additionally indexed with whitespace analysis, body queries only",
        "comparison": "singleton and pair DF 1/2, uniform DF 1024, tail DF 1027, body best",
        "rows": rows,
    }, separators=(",", ":"), sort_keys=True))


if __name__ == "__main__":
    main()
