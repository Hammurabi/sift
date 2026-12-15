"""PISA lexical benchmark. The suite attaches its separate display store."""
import os
from pathlib import Path
from subprocess import PIPE, DEVNULL, Popen, run
from tempfile import TemporaryDirectory
from threading import Lock

BIN = Path(__file__).resolve().parents[2] / "target/suite/pisa/sift_pisa"
FILES = ("postings", "scores", "forward.termlex")


class Engine:
    version = "pisa-engine/pisa@180d5a8fecd2f69b93229c467440385577e9eb98"
    notes = ("Static nonpositional SIMD-BP128, raw Block-Max WAND 128, BM25 k1=0.9 b=0.4, "
             "whitespace tokens. Index includes lexicon and WAND data. SQLite display store separate. "
             "PISA warms its mappings on open.")
    supports_mixed = False

    def __init__(self, root: Path, cpu: int):
        if not os.access(BIN, os.X_OK):
            raise RuntimeError("Run bash benchmarks/suite/pisa.sh or restore executable permissions")
        self.directory = root / "pisa-index"
        self.directory.mkdir()
        self._lock = Lock()
        self.process = None
        self.size = 0

    def build(self, path):
        with TemporaryDirectory(dir=self.directory) as temp, path.open("rb") as source:
            run([BIN, "build"], cwd=temp, stdin=source, stdout=DEVNULL, check=True)
            for name in FILES:
                file = Path(temp) / name
                with file.open("rb") as stream:
                    os.fsync(stream.fileno())
                file.rename(self.directory / name)
        for folder in (self.directory, self.directory.parent):
            fd = os.open(folder, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
        self.cold_restart()

    def cold_restart(self):
        self.close()
        self.process = Popen([BIN, "serve"], cwd=self.directory, stdin=PIPE, stdout=PIPE)
        ready = self.process.stdout.readline().split()
        if len(ready) != 2 or ready[0] != b"ready" or not ready[1].isdigit():
            self.close()
            raise RuntimeError(f"PISA failed to open index: {ready!r}")
        self.size = int(ready[1])

    def count(self):
        return self.size

    def query(self, words, k):
        if not 1 <= k <= 100 or any("\n" in w or "\r" in w for w in words):
            raise ValueError("invalid query")
        request = f"{k} {' '.join(words)}\n".encode("utf-8")
        with self._lock:
            self.process.stdin.write(request)
            self.process.stdin.flush()
            reply = self.process.stdout.readline()
        if not reply.endswith(b"\n"):
            raise RuntimeError("PISA server exited mid-query")
        return list(map(int, reply.split()))

    def storage(self):
        sizes = {p.name: p.stat().st_size for p in self.directory.iterdir()}
        total = sum(sizes.values())
        return dict(total_bytes=total, index_bytes=total, postings_bytes=sizes["postings"],
                    lexicon_bytes=sizes["forward.termlex"], wand_bytes=sizes["scores"])

    def close(self):
        if self.process is not None:
            process, self.process = self.process, None
            process.communicate(timeout=15)
            if process.returncode:
                raise RuntimeError(f"PISA server exited with status {process.returncode}")


def smoke():
    with TemporaryDirectory() as temp:
        path = Path(temp) / "docs.tsv"
        index = Path(temp) / "index"
        index.mkdir()
        with path.open("w", encoding="utf-8") as stream:
            for i in range(1, 517):
                tag = {1: "red", 2: "blue", 516: "عربي"}.get(i, "common")
                stream.write(f"{i}\thttps://bench.example/{i}\trecord\t{tag} term{i}\n")
        engine = Engine(index, 0)
        try:
            engine.build(path)
            assert engine.count() == 516
            assert engine.query(["عربي"], 10) == [516]
            assert set(engine.query(["red", "blue"], 10)) == {1, 2}
            assert engine.query(["record", "missing"], 10) == []
            assert len(engine.query(["common"], 100)) == 100
            engine.cold_restart()
            assert engine.query(["term127"], 10) == [127]
            print("PISA benchmark smoke test passed", engine.storage())
        finally:
            engine.close()


if __name__ == "__main__":
    smoke()
