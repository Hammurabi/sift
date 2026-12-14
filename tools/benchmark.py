"""Build a small, deterministic search workload. No Internet, models or third-party modules."""
import argparse
import json
import os
import platform
import random
import subprocess
import tempfile
import time
from pathlib import Path


def documents(count):
    rng = random.Random(83)
    topics = ("solar", "radio", "optics", "ecology", "geology", "algebra", "robotics", "statistics")
    for i in range(count):
        topic = topics[i % len(topics)]
        tokens = " ".join(f"w{rng.randrange(4096)}" for _ in range(96))
        yield {
            "url": f"https://journal{i % 113}.example/notes/{i}",
            "title": f"{topic.capitalize()} notebook {i}",
            "text": f"{topic} field notes {i} {tokens} observation {i % 97}",
            "quality": round(rng.random(), 4),
            "lang": "en",
            "timestamp": 1794240000 + i,
            "tier": ("full", "passage", "compact", "compact")[i % 4],
        }


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("--documents", type=int, default=10000)
    p.add_argument("--iterations", type=int, default=500)
    a = p.parse_args()
    if not 100 <= a.documents <= 1000000:
        p.error("choose between 100 and 1000000 documents")
    binary = a.binary.resolve(strict=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    with tempfile.TemporaryDirectory(prefix="sift-benchmark-") as temp:
        root = Path(temp)
        fixture = root / "input.jsonl"
        with fixture.open("w", encoding="utf8", newline="\n") as fp:
            for d in documents(a.documents):
                print(json.dumps(d, separators=(",", ":")), file=fp)

        def call(*args):
            return json.loads(subprocess.check_output(
                [binary, "--dir", root / "store", *args], env=env))

        t = time.perf_counter()
        report = call("import", fixture)
        elapsed = time.perf_counter() - t
        assert report["indexed"] == a.documents, report
        assert call("check")["integrity"] == "ok"
        queries = ["solar", '"radio field"', "w313", "w999 OR w177", "ecology -w107",
                   "observation 42", "w25 site:journal5.example", "intitle:robotics"]
        args = ["bench", "--iterations", str(a.iterations)]
        for q in queries:
            args.extend(["--query", q])
        result = call(*args)
        result.update(input_bytes=fixture.stat().st_size, import_seconds=elapsed,
                      documents_per_second=a.documents / elapsed, machine=platform.machine(),
                      system=platform.system(), python=platform.python_version())
        print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
