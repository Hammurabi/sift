"""Build checked Atlas Balanced shards for one staged live-crawl bucket.

The caller supplies a private, empty output directory and owns publication.
One shard is the usual case. Split unusually large inputs at document
boundaries so the reader never needs a shard larger than its native limits.
"""
from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
from tempfile import TemporaryDirectory
import zlib


MIB = 1 << 20
MAX_ROW = 13 * MIB
CHUNK_BYTES = 32 * MIB
MAX_DOCUMENTS = 4096
FIELDS = {"url", "title", "text", "quality", "lang", "timestamp"}
COMPILER = ("--terms", "8192", "--tail-terms", "57343", "--script-tail", "131072",
            "--field-terms", "2048", "--supplement-bytes", "36000000",
            "--phrase-bytes", "3200000", "--evidence-bytes", "10000000",
            "--deep-evidence", "--layered-evidence")

# Only retry explicit size limits. I/O, permission and consistency errors
# must fail the refresh, even if a smaller input might hide the problem.
CAPACITY = {
    "split compilation at 40M tokens",
    "split compilation at 2M tokens in the vocabulary or 96 MiB of keys",
    "split oversized documents into smaller stores",
    "split large atlas frame", "atlas documents overflow", "oversized predictor",
    "atlas column limit exceeded", "atlas size limit exceeded",
}


class _CapacityError(RuntimeError):
    pass


def _require(ok, message):
    if not ok:
        raise ValueError(message)


def _records(path):
    seen = set()
    with path.open("rb") as stream:
        while header := stream.read(4):
            _require(len(header) == 4, "truncated feed length")
            size, = struct.unpack("<I", header)
            _require(0 < size <= MAX_ROW + MIB, "invalid feed length")
            _require(len(seen) < MAX_DOCUMENTS, "too many documents in one bucket")
            data = stream.read(size)
            _require(len(data) == size, "truncated feed payload")
            decoder = zlib.decompressobj()
            try:
                raw = decoder.decompress(data, MAX_ROW)
            except zlib.error as exc:
                raise ValueError("corrupt Atlas feed payload") from exc
            _require(len(raw) < MAX_ROW and decoder.eof and not decoder.unused_data
                     and not decoder.unconsumed_tail, "invalid or oversized feed member")
            row = json.loads(raw.decode("utf-8"))
            _require(isinstance(row, dict) and row.keys() == FIELDS and b"\n" not in raw
                     and b"\r" not in raw, "invalid feed fields or framing")
            _require(all(type(row[k]) is str for k in ("url", "title", "text", "lang"))
                     and 0 < len(row["url"].encode()) <= 8192
                     and 0 < len(row["text"].encode()) <= 2 * MIB
                     and type(row["timestamp"]) is int and row["timestamp"] > 0
                     and type(row["quality"]) in (int, float) and 0 <= row["quality"] <= 1,
                     "invalid feed document")
            _require(row["url"] not in seen, "duplicate URL in feed bucket")
            seen.add(row["url"])
            yield row["url"], raw + b"\n"


def _run(exe, directory, work, *args):
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    env.update(SIFT_IMPACT_POSTINGS_BYTES="32", TMPDIR=str(work), SQLITE_TMPDIR=str(work))
    result = subprocess.run([exe, "--dir", directory, "--ram-mib", "1024", *args],
                            stdin=subprocess.DEVNULL, capture_output=True, env=env, timeout=1800)
    if result.returncode:
        error = result.stderr.decode("utf-8", "replace").strip()
        try:
            detail = json.loads(error)["error"]
        except (ValueError, KeyError, TypeError):
            detail = error
        if result.returncode == 1 and str(detail).split(": ")[-1] in CAPACITY:
            raise _CapacityError(detail)
        raise RuntimeError(f"SIFT exited with status {result.returncode}: {error[-1500:]}")
    return json.loads(result.stdout)


def _identity(store, batch):
    """Compare feed order and recompute the native ID, URL and body hash."""
    digest = sha256()
    uri = (store / "sift.sqlite3").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        rows = db.execute("SELECT id,url,digest FROM docs ORDER BY id")
        for i, ((url, _), (doc_id, stored, body)) in enumerate(zip(batch, rows, strict=True), 1):
            _require(i == doc_id and url == stored and len(body) == 32, "unexpected feed identity")
            digest.update(struct.pack("<Q", i) + url.encode() + b"\0" + body)
    return digest.hexdigest()


def _build(exe, batch, out, scratch, name):
    n = len(batch)
    with TemporaryDirectory(dir=out) as stage:
        atlas = Path(stage) / "snapshot"
        with TemporaryDirectory(dir=scratch) as work:
            work = Path(work)
            stream, store = work / "pages.jsonl", work / "compiled"
            with stream.open("xb") as target:
                target.writelines(raw for _, raw in batch)
            report = _run(exe, store, work, "--staged", "--impact", "--target-page-bytes",
                          "256", "--premium-percent", "0", "compile", stream,
                          "--format", "jsonl", "--tier", "auto", "--limit", str(MAX_DOCUMENTS + 1),
                          *COMPILER)
            _require(report["stop"] == "complete" and report["compiler"]["documents"] == n
                     and all(report[k] == n for k in ("records", "submitted", "indexed"))
                     and all(report[k] == 0 for k in ("updated", "duplicate", "blocked",
                                                     "rejected", "oversized", "full")),
                     "feed compile omitted or altered documents")
            expected = _identity(store, batch)
            built = _run(exe, atlas, work, "atlas", "build", store, "--profile", "balanced")
            _require(built["verified_documents"] == n, "Atlas writer verification failed")

        # Reopen independently after the source and its SQLite files are gone.
        checked = _run(exe, atlas, Path(stage), "atlas", "check")
        path = atlas / "atlas.sft"
        size = path.stat().st_size
        _require(checked["integrity"] == "ok" and checked["profile"] == built["profile"] == "Balanced"
                 and checked["bytes"] == built["bytes"] == size > 0
                 and checked["documents"] == built["documents"] == n
                 and checked["docs_sha256"] == built["docs_sha256"] == expected
                 and checked["columns"] == built["verified_operands"] > 0
                 and checked["columns_blake3"] == built["columns_blake3"],
                 "independent Atlas verification failed")
        digest = sha256()
        with path.open("rb") as source:
            while block := source.read(MIB):
                digest.update(block)
        path.rename(out / name)
        return dict(name=name, sha256=digest.hexdigest(), bytes=size, documents=n)


def build_bucket(exe: Path, input_path: Path, out: Path, scratch: Path) -> list[dict]:
    """Read little-endian u32 length + zlib JSON frames in document order."""
    exe, input_path, out, scratch = (Path(p).resolve(strict=True)
                                     for p in (exe, input_path, out, scratch))
    _require(out.is_dir() and not any(out.iterdir()), "expected an empty staging directory")
    _require(scratch.is_dir(), "expected an existing scratch directory")
    output = []

    def emit(rows):
        try:
            output.append(_build(exe, rows, out, scratch, f"{len(output):04d}.sft"))
            return
        except _CapacityError:
            if len(rows) == 1:
                raise
        middle = len(rows) // 2
        emit(rows[:middle])
        emit(rows[middle:])

    try:
        batch, size = [], 0
        for url, raw in _records(input_path):
            if batch and size + len(raw) > CHUNK_BYTES:
                emit(batch)
                batch, size = [], 0
            batch.append((url, raw))
            size += len(raw)
        if batch:
            emit(batch)
        return output
    except Exception:
        for item in output:
            (out / item["name"]).unlink(missing_ok=True)
        raise
