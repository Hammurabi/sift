"""Persistent, local pipe protocol for the two native BM25 adapters."""
import subprocess
import threading
from pathlib import Path

BIN = Path(__file__).resolve().parents[2] / "target" / "suite"


class Native:
    supports_mixed = True
    segment_suffixes = ()
    stored_suffixes = ()
    opaque_suffixes = ()

    def __init__(self, root: Path, cpu: int):
        self.root = root
        self._lock = threading.Lock()
        self._writer = threading.Lock()
        self._start()

    def _start(self):
        self.proc = subprocess.Popen(
            [*self.command, self.root, "read"], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, text=True, encoding="utf-8", bufsize=1,
        )
        try:
            if self._line() != "READY":
                raise RuntimeError("Unexpected startup response")
        except BaseException:
            self.close()
            raise

    def _line(self):
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError(f"Native reader exited unexpectedly ({self.proc.poll()})")
        return line.removesuffix("\n")

    def _call(self, *args):
        with self._lock:
            self.proc.stdin.write("\t".join(map(str, args)) + "\n")
            self.proc.stdin.flush()
            return self._line()

    def build(self, path: Path):
        # A separate writer allows requests against the last durable snapshot
        # during ingestion. Include writer startup, commit and reader refresh.
        with self._writer:
            subprocess.run([*self.command, self.root, "write", path], check=True)
            if self._call("REFRESH") != "READY":
                raise RuntimeError("Failed to refresh native index")

    append = build

    def count(self):
        return int(self._call("COUNT"))

    def query(self, words, k):
        if not 1 <= len(words) <= 8 or not 1 <= k <= 100:
            raise ValueError("Unsupported query size")
        if any(not word or any(c.isspace() for c in word) for word in words):
            raise ValueError("Expected normalized query tokens")
        return list(map(int, self._call("QUERY", k, *words).split()))

    def get(self, id):
        raw = self._call("GET", int(id))
        if not raw:
            raise KeyError(id)
        url, title, body = raw.split("\t")
        return url, title, body

    def storage(self):
        # Count logical bytes once, after the writer and its merge threads have
        # finished. The ID index shares dictionaries with the indexed body.
        # Removing the row store leaves an upper bound, not body-only postings.
        with self._writer:
            files = {p: p.stat().st_size for p in self.root.rglob("*") if p.is_file()}
        total = sum(files.values())
        result = {"total_bytes": total, "index_bytes": None}
        if any(p.suffix in self.opaque_suffixes for p in files):
            return result
        # Every segment needs a matching set of stored-field components.
        # Never estimate missing pieces from the sizes of neighboring files.
        families = [{p.with_suffix("") for p in files if p.suffix == suffix}
                    for suffix in self.segment_suffixes + self.stored_suffixes]
        if not families or not families[0] or any(f != families[0] for f in families):
            return result
        stored = sum(n for p, n in files.items() if p.suffix in self.stored_suffixes)
        if 0 < stored < total:
            result.update(stored_fields_bytes=stored, index_proxy_bytes=total - stored)
            positions = sum(n for p, n in files.items() if p.suffix == ".pos")
            if positions:
                result["positions_bytes"] = positions
        return result

    def cold_restart(self):
        self.close()
        self._start()

    def close(self):
        with self._lock:
            self.proc.stdin.close()
            try:
                self.proc.wait(timeout=20)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
                raise
            finally:
                self.proc.stdout.close()
