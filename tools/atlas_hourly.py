#!/usr/bin/env python3
"""Publish incremental Atlas Balanced files from a live capture feed (Linux)."""
import argparse
from contextlib import closing, contextmanager
import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import struct
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from atlas_build import build_bucket

# Decimal bytes. Charge old and candidate files throughout the build.
# The separate live store has a 2 TB operating budget.
MAX_ATLAS = 900_000_000_000
MAX_SPOOL = 90_000_000_000
RESERVE = 5_000_000_000
BUCKET = 4096
MAX_COMPRESSED = 14 << 20
HASH = re.compile(r"[a-f0-9]{64}")


def require(ok, message):
    if not ok:
        raise ValueError(message)


def utc():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")


def fingerprint(path):
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def sync(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


@contextmanager
def lock(path, exclusive=True, nonblock=False):
    with path.open("a+b") as handle:
        op = fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH
        fcntl.flock(handle, op | (fcntl.LOCK_NB if nonblock else 0))
        yield


def entries(report):
    for bucket in report.get("buckets", {}).values():
        yield from bucket["files"]


def load(index):
    path = index / "current.json"
    if not path.exists():
        return {}
    doc = json.loads(path.read_bytes())
    require(doc["format"] == 1 and doc["profile"] == "balanced", "unknown Atlas manifest")
    require(all(HASH.fullmatch(item["sha256"]) for item in entries(doc)), "invalid object hash")
    require(sum(item["documents"] for item in entries(doc)) == doc["documents"],
            "invalid manifest document count")
    return doc


def summary(doc):
    return {k: v for k, v in doc.items() if k != "buckets"}


def gc(objects, report):
    # Only content-addressed directories within this deployment are managed.
    keep = {f["sha256"] for f in entries(report)}
    for d in objects.iterdir():
        if HASH.fullmatch(d.name) and not d.is_symlink() and d.is_dir() and d.name not in keep:
            shutil.rmtree(d)


def reusable(objects, bucket, token, force):
    if force or not bucket or bucket["token"] != token:
        return False
    for f in bucket["files"]:
        path = objects / f["sha256"] / "atlas.sft"
        if not path.is_file() or path.stat().st_size != f["bytes"]:
            return False
    return True


def capture(dbfile, work, objects, old, force):
    """Spool one consistent SQLite cut and release WAL readers before compiling."""
    kept, changed, total = {}, [], 0
    uri = dbfile.resolve().as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True, timeout=30)) as db:
        db.execute("PRAGMA query_only=ON")
        db.execute("BEGIN")
        meta = db.execute("SELECT version FROM atlas_feed_meta WHERE id=1").fetchone()
        require(meta == (1,), "live store needs --atlas-feed from its first capture")
        store = db.execute("SELECT store FROM sift_epoch WHERE id=1").fetchone()[0].hex()
        require(not old or old["store"] == store, "store changed, select a new Atlas directory")
        expected = db.execute(
            "SELECT n_full+n_passage+n_compact FROM live_counts WHERE id=1").fetchone()[0]
        as_of = utc()
        for number, version in db.execute("SELECT bucket,token FROM atlas_versions ORDER BY bucket"):
            require(number >= 0 and len(version) == 16, "invalid bucket version")
            key, token = str(number), version.hex()
            prev = old.get("buckets", {}).get(key)
            if reusable(objects, prev, token, force):
                kept[key] = prev
                continue
            lo = number * BUCKET
            source = work / (key + ".input")
            count = 0
            with source.open("xb") as stream:
                for payload, in db.execute(
                        "SELECT payload FROM atlas_feed WHERE id>? AND id<=? ORDER BY id",
                        (lo, lo + BUCKET)):
                    require(0 < len(payload) <= MAX_COMPRESSED, "invalid capture size")
                    total += len(payload) + 4
                    require(total <= MAX_SPOOL, "delta exceeds spool budget, previous snapshot retained")
                    if count % 128 == 0:
                        require(shutil.disk_usage(work).free > RESERVE, "insufficient spool space")
                    stream.write(struct.pack("<I", len(payload)))
                    stream.write(payload)
                    count += 1
            changed.append((key, token, source, count))
        db.rollback()
    require(sum(x["documents"] for b in kept.values() for x in b["files"])
            + sum(c[3] for c in changed) == expected, "live count differs from capture feed")
    return store, as_of, expected, kept, changed, total


def publish(index, objects, work, report):
    target = work / "next.json"
    with target.open("x", encoding="utf-8") as file:
        json.dump(report, file, allow_nan=False, sort_keys=True, separators=(",", ":"))
        file.write("\n")
        file.flush()
        os.fsync(file.fileno())
    # Searches hold a shared lock while reading the old generation. Only the
    # pointer switch and garbage collection require exclusive access.
    with lock(index / ".readers"):
        os.replace(target, index / "current.json")
        sync(index)
        gc(objects, report)


def refresh(root, exe, force=False):
    index = root / "atlas"
    dbfile = root / "live" / "sift.sqlite3"
    require(dbfile.is_file(), "live database missing, start sift-live.service first")
    objects = index / "objects"
    objects.mkdir(parents=True, exist_ok=True)
    start = time.monotonic()
    with lock(index / ".build", nonblock=True):
        old = load(index)
        # Reclaim only incomplete builds from a terminated prior invocation.
        for path in index.glob(".refresh-*"):
            if path.is_dir() and not path.is_symlink():
                shutil.rmtree(path)
        with lock(index / ".readers"):
            gc(objects, old)
        used = sum(f["bytes"] for f in entries(old))
        with tempfile.TemporaryDirectory(dir=index, prefix=".refresh-") as tmp:
            work = Path(tmp)
            store, cut, expected, buckets, changed, spooled = capture(
                dbfile, work, objects, old, force)
            for key, token, source, count in changed:
                require(shutil.disk_usage(index).free > RESERVE, "insufficient build space")
                with tempfile.TemporaryDirectory(dir=work) as raw:
                    scratch = Path(raw)
                    out = scratch / "output"
                    out.mkdir()
                    built = build_bucket(exe, source, out, scratch)
                    require(sum(f["documents"] for f in built) == count,
                            "bucket contains missing or duplicate captures")
                    files = []
                    for info in built:
                        h = info["sha256"]
                        require(HASH.fullmatch(h), "invalid shard digest")
                        path = out / info["name"]
                        require(path.stat().st_size == info["bytes"] and fingerprint(path) == h,
                                "published shard identity mismatch")
                        dest = objects / h
                        if dest.exists():
                            saved = dest / "atlas.sft"
                            if not saved.is_file() or fingerprint(saved) != h:
                                sync(path)
                                os.replace(path, saved)
                                sync(dest)
                        else:
                            used += info["bytes"]
                            require(used <= MAX_ATLAS, "snapshot space budget exceeded")
                            stage = scratch / h
                            stage.mkdir()
                            os.replace(path, stage / "atlas.sft")
                            sync(stage / "atlas.sft")
                            sync(stage)
                            os.rename(stage, dest)
                        files.append({k: info[k] for k in ("bytes", "documents", "sha256")})
                    buckets[key] = {"token": token, "files": files}
                source.unlink()
            report = dict(format=1, profile="balanced", store=store, captured_utc=cut,
                          published_utc=utc(), documents=expected, buckets=buckets,
                          rebuilt_buckets=len(changed), spooled_bytes=spooled,
                          build_seconds=round(time.monotonic()-start, 3))
            report["shards"] = sum(1 for _ in entries(report))
            report["bytes"] = sum(f["bytes"] for f in entries(report))
            require(sum(f["documents"] for f in entries(report)) == expected,
                    "refusing incomplete publication")
            sync(objects)
            publish(index, objects, work, report)
            return summary(report)


def read(root, exe, args):
    index = root / "atlas"
    with lock(index / ".readers", exclusive=False):
        current = load(index)
        require(current, "no published snapshot yet")
        if args.action == "status":
            return summary(current)
        objects = index / "objects"
        if args.action == "verify":
            for entry in entries(current):
                folder = objects / entry["sha256"]
                require(fingerprint(folder / "atlas.sft") == entry["sha256"], "snapshot changed")
                info = json.loads(subprocess.check_output(
                    [exe, "--dir", folder, "atlas", "check"], timeout=180))
                require(info["integrity"] == "ok" and info["profile"] == "Balanced"
                        and info["documents"] == entry["documents"]
                        and info["bytes"] == entry["bytes"], "snapshot check failed")
            return dict(integrity="ok", **summary(current))
        # Search one shard at a time, retaining only the leading rows. Scores
        # are local BM25. This tool is intended for snapshot inspection.
        hits, partial = [], 0
        for entry in entries(current):
            folder = objects / entry["sha256"]
            cmd = [exe, "--dir", folder, "atlas", "search", "--limit", str(args.limit)]
            if args.evidence_only:
                cmd.append("--evidence-only")
            page = json.loads(subprocess.check_output(cmd + ["--", args.query], timeout=180))
            partial += int(page["partial"])
            for hit in page["results"]:
                hit["shard"] = entry["sha256"]
                hits.append(hit)
            hits.sort(key=lambda hit: (-hit["score"], hit["url"]))
            del hits[args.limit:]
        return dict(captured_utc=current["captured_utc"], shards=current["shards"],
                    partial_shards=partial, scoring="shard-local BM25", results=hits)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("refresh", "status", "verify", "search"))
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--binary", type=Path, default=Path("/opt/sift/bin/sift"))
    parser.add_argument("--force", action="store_true", help="rebuild even unchanged buckets")
    parser.add_argument("--query")
    parser.add_argument("--limit", type=int, default=10)
    parser.add_argument("--evidence-only", action="store_true")
    args = parser.parse_args()
    if args.action == "search" and (not args.query or not 1 <= args.limit <= 100):
        parser.error("search requires --query and a limit in 1..100")
    os.umask(0o077)
    root = args.root.resolve(strict=True)
    exe = args.binary.resolve(strict=args.action != "status")
    if args.action == "refresh":
        result = refresh(root, exe, args.force)
    else:
        result = read(root, exe, args)
    print(json.dumps(result, ensure_ascii=False, allow_nan=False))


if __name__ == "__main__":
    try:
        main()
    except BlockingIOError:
        sys.exit("another Atlas refresh owns the lock")
    except (ValueError, KeyError, OSError, sqlite3.Error, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"Atlas job failed: {error}")
