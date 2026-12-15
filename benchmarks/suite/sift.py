"""Native SIFT reader. Build with bash benchmarks/suite/sift.sh first."""
import json
import os
from pathlib import Path
import subprocess

from sqlite import disk_usage, reader


ROOT = Path(__file__).resolve().parents[2]
ENV = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}


class Engine:
    supports_mixed = True

    def __init__(self, root: Path, cpu: int, variant="sift"):
        if variant not in {"sift", "tokens", "discovery", "sift09", "sift10", "balanced", "direct", "mapped", "uncached", "sift11", "impact", "exact"}:
            raise ValueError(variant)
        self.variant = variant
        self.root = root
        self.path = root / "sift.sqlite3"
        folder = f"target/suite/{variant}" if variant in ("sift09", "sift10", "sift11") else "target/release/examples"
        self.binary = (ROOT / folder / "benchmark_reader").resolve(strict=True)
        self.env = {**ENV, "BENCH_POLICY": variant}
        if variant == "exact":
            self.env["SIFT_IMPACT_POSTINGS_BYTES"] = "0"
        self.proc = None
        self.version = "0.9.0" if variant == "sift09" else "current"
        details = {
            "sift": "Default codec, full display",
            "tokens": "Token codec enabled, full display",
            "sift09": "Release 0.9.0 with benchmark adapter, full display",
            "sift11": "Release 0.11.0, full display",
            "impact": "Impact selection, 800 B target, automatic quality and token codec",
            "exact": "Complete lexical stream, impact display, 800 B target, automatic quality and token codec",
            "sift10": "Release 0.10.0, full display",
            "direct": "Direct packed bulk writer, 4096 documents per batch, full display",
            "mapped": "Immutable mapped snapshot, full display, snapshot bytes included",
            "uncached": "Verified segment cache disabled, full display",
            "balanced": "Lossy balanced 896 B target, automatic quality, 3% premium ceiling, token codec",
            "discovery": "Lossy discovery 640 B target, automatic quality, 3% premium ceiling, token codec",
        }
        self.notes = (
            f"{details[variant]}. Title and URL also indexed (host for sparse pages). "
            f"Native TSV batches of {4096 if variant == 'direct' else 512}, packed BM25 via persistent JSON pipes. "
            "Mixed writes use full lexical Search while pending postings exist. "
            "Index includes packed_* and fts_* B-trees. Total includes WAL/SHM if present."
        )

    def build(self, path):
        self.append(path)
        self.cold_restart()

    def append(self, path):
        subprocess.run([self.binary, self.root, path, self.variant], check=True, env=self.env)

    def cold_restart(self):
        self.close()
        self.proc = subprocess.Popen([self.binary, self.root], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, env=self.env)
        self.version = self.proc.stdout.readline().decode("ascii").strip()
        if not self.version:
            raise RuntimeError("SIFT reader exited before startup")

    def _request(self, value):
        self.proc.stdin.write(json.dumps(value, ensure_ascii=False).encode() + b"\n")
        self.proc.stdin.flush()
        reply = self.proc.stdout.readline()
        if not reply:
            raise RuntimeError("SIFT reader exited before replying")
        return json.loads(reply)

    def query(self, words, k):
        return self._request((words, k))

    def get(self, id):
        return tuple(self._request(id))

    def count(self):
        with reader(self.path) as db:
            return db.execute("SELECT count(*) FROM docs").fetchone()[0]

    def storage(self):
        fields = disk_usage(self.root, self.path, packed=True)
        if self.variant in ("discovery", "balanced", "impact", "exact"):
            with reader(self.path) as db:
                sparse, premium = db.execute("SELECT sparse,premium FROM density_counts").fetchone()
            fields.update(sparse_documents=sparse, premium_documents=premium)
        return fields

    def close(self):
        if self.proc is None:
            return
        proc, self.proc = self.proc, None
        try:
            proc.stdin.close()
            proc.wait(timeout=15)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            proc.stdout.close()
