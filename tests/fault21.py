"""Linux publication and restart tests using real indexes and simulated I/O errors.

    python3 -I tests/fault21.py ./target/release/sift
    python3 -I tests/fault21.py ./target/release/sift --cycles 10000 --workers 4

The default runs each fault once. Extra seeded trials use private store copies
and exercise either a pending addition or compaction after a withdrawal.
This is process and syscall fault injection, not physical power-loss testing.
"""
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
from pathlib import Path
import argparse
import http.client
import json
import os
import random
import runpy
import shutil
import signal
import subprocess
import sys
import tempfile
import time

HERE = Path(__file__).resolve().parent
capture = runpy.run_path(str(HERE / "ram_bootstrap.py"))["capture"]
free_port = runpy.run_path(str(HERE / "runtime.py"))["free_port"]
WET = ["--staged", "import", "-", "--format", "wet"]
REFRESH = ["atlas", "refresh"]
ORIGIN = "https://example.test/"
ADDITION = capture("east", "Expedition\nSelenographic studies", 2026)
FLAGS = ["--balanced", "--snapshot-swap", "--ram-mib", "128"]


def require(ok, detail):
    if not ok:
        raise AssertionError(detail)


class Fixture:
    def __init__(self, binary, root):
        self.binary = binary
        self.root = root
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("SIFT_", "FAULT21_"))}
        self.library = root / "fault21.so"
        subprocess.run(["cc", "-O2", "-Wall", "-Werror", "-fPIC", "-shared", HERE / "fault21.c",
                        "-o", self.library, "-ldl"], check=True, timeout=30)
        self.initial, self.pending, self.final = [root / name for name in ("initial", "pending", "final")]
        data = (capture("north", "Survey\nCorundum deposits")
                + capture("south", "Orchid expedition\nTropical vegetation"))
        row = self.call(self.initial, "--max-storage", "16MiB", "--ram-bootstrap", *WET, data=data)
        require(row["indexed"] == 2, row)
        require(self.call(self.initial, "remove", ORIGIN + "south")["removed"], "withdrawal failed")
        self.call(self.initial, *REFRESH)
        self.before = self.identity(self.initial, 1)
        shutil.copytree(self.initial, self.pending)
        require(self.call(self.pending, *WET, data=ADDITION)["indexed"] == 1, "addition failed")
        shutil.copytree(self.pending, self.final)
        self.call(self.final, *REFRESH)
        self.after = self.identity(self.final, 2)
        require(self.before != self.after, "unchanged reference identity")
        self.verify_hits(self.final)

    def cli(self, store):
        return [self.binary, "--dir", store, *FLAGS]

    def call(self, store, *args, data=b""):
        task = subprocess.run([*self.cli(store), *args], env=self.env, input=data,
                              capture_output=True, timeout=30)
        require(task.returncode == 0, (args, task.stderr))
        return json.loads(task.stdout)

    def inject(self, store, mode):
        proof = store.parent / "fault.log"
        proof.write_bytes(b"")
        return dict(self.env, LD_PRELOAD=str(self.library), FAULT21_STORE=str(store),
                    FAULT21_MODE=mode, FAULT21_PROOF=str(proof)), proof

    def identity(self, store, count):
        report = self.call(store, "check")
        require(report["integrity"] == "ok" and report["draft_documents"] == count, report)
        return report["draft_identity"]

    def verify_hits(self, store):
        for term, path in (("corundum", "north"), ("orchid", None), ("selenographic", "east")):
            page = self.call(store, "search", "--lexical", "--", term)
            urls = [row["url"] for row in page["results"]]
            require(urls == ([ORIGIN + path] if path else []), (term, urls))

    def trial(self, mode, compact, shift=0, detailed=False):
        writing = mode in ("wal", "wal-kill")
        source = self.initial if writing else (self.final if compact else self.pending)
        args = WET if writing else (["--compact-atlas"] if compact else []) + REFRESH
        with tempfile.TemporaryDirectory(dir=self.root) as work:
            store = Path(work) / "store"
            shutil.copytree(source, store)
            env, proof = self.inject(store, mode)
            env["FAULT21_SHIFT"] = str(shift)
            task = subprocess.run([*self.cli(store), *args], input=ADDITION if writing else b"",
                                  env=env, capture_output=True, timeout=30)
            details = (mode, compact, shift, task.returncode, task.stderr, task.stdout[:200])
            require(proof.stat().st_size, ("injection missed", details))
            require(b"panicked" not in task.stderr, details)
            if mode in ("wal-kill", "retire-kill"):
                require(task.returncode == -signal.SIGKILL, details)
            elif mode == "wal" and task.returncode == 0:
                row = json.loads(task.stdout)
                require(row["full"] == 1 and not row["indexed"], details)
            else:
                require(task.returncode > 0, details)
            # Each call reopens the store in a new process. Verify the last
            # published identity before replaying only unacknowledged writes.
            expected = self.after if compact else self.before
            require(self.identity(store, 2 if compact else 1) == expected, details)
            if writing:
                require(self.call(store, *WET, data=ADDITION)["indexed"] == 1, details)
            ready = self.call(store, *(["--compact-atlas"] if compact else []), *REFRESH)
            require(ready["documents"] == 2, ready)
            require(self.identity(store, 2) == self.after, details)
            require(len(list(store.rglob("atlas.sft"))) == ready["files"], "orphan snapshot")
            if detailed:
                require(self.call(store, "stats")["atlas"]["draft_reserved_bytes"] == 0, details)
                self.verify_hits(store)
        return mode

    def logical_limit(self):
        # Eight MiB of seeds fit the parser. The SQL pages and simultaneous
        # checkpoint and WAL overhead exceed the store's 16 MiB ceiling.
        store = self.root / "bounded"
        shutil.copytree(self.final, store)
        path = self.root / "seed-list"
        with path.open("w") as out:
            for i in range(7800):
                print(f"https://station{i}.example/" + "z" * 1024, file=out)
        require(path.stat().st_size < 8 << 20, "seed fixture exceeds parser limit")
        task = subprocess.run([*self.cli(store), "seeds", path, "--max-queue", "1"],
                              env=self.env, capture_output=True, timeout=60)
        require(task.returncode > 0 and b"panicked" not in task.stderr
                and any(s in task.stderr.lower() for s in (b"checkpoint", b"full", b"space")),
                (task.returncode, task.stderr))
        require(self.call(store, "seeds") == {"registered": 0, "waiting": 0}, "partial seed commit")
        require(self.call(store, "stats")["queue"] == 0, "partial queue commit")
        require(self.identity(store, 2) == self.after, "budget refusal changed published data")

    def location(self):
        store = self.root / "absent"
        task = subprocess.run([*self.cli(store), "--required-mount", self.root / "missing", "init"],
                              env=self.env, capture_output=True, timeout=10)
        require(task.returncode > 0 and not store.exists() and b"mount" in task.stderr,
                "initialized on a missing mount")
        store.mkdir()
        (store / "sift.id").write_text("different")
        task = subprocess.run([*self.cli(store), "--store-id", "expected", "init"],
                              env=self.env, capture_output=True, timeout=10)
        require(task.returncode > 0 and b"identity" in task.stderr and not (store / "sift.sqlite3").exists(),
                "initialized on the wrong volume")

    def corrupt(self):
        store = self.root / "corrupt"
        shutil.copytree(self.final, store)
        shard = next(store.rglob("atlas.sft"))
        with shard.open("r+b") as output:
            output.seek(-1, os.SEEK_END)
            value = output.read(1)[0]
            output.seek(-1, os.SEEK_END)
            output.write(bytes([value ^ 1]))
        env, proof = self.inject(store, "blocks")
        task = subprocess.run([*self.cli(store), "--no-crawl", "--no-seed",
                               "--bind", f"127.0.0.1:{free_port()}"], env=env,
                              capture_output=True, timeout=10)
        require(proof.stat().st_size and task.returncode > 0 and b"panicked" not in task.stderr
                and b"Verifying read-only" in task.stderr, ("damaged store fallback", task.stderr))

    def provision(self, store):
        # Keep child output separate from the machine-readable test report.
        address = ("127.0.0.1", free_port())
        command = [*self.cli(store), "--no-crawl", "--no-seed", "--recovery-reserve", "64KiB",
                   "--bind", "%s:%s" % address]
        proc = subprocess.Popen(command, env=self.env, stdout=subprocess.DEVNULL)
        try:
            deadline = time.monotonic() + 10
            while proc.poll() is None and time.monotonic() < deadline:
                client = http.client.HTTPConnection(*address, timeout=2)
                try:
                    client.request("GET", "/api/stats")
                    volume = json.loads(client.getresponse().read())["volume"]
                except ConnectionRefusedError:
                    time.sleep(.05)
                    continue
                finally:
                    client.close()
                require(volume["recovery_bytes"] == 65536, "missing recovery reserve")
                require(self.call(store, "stop")["stop_requested"], "stop refused")
                require(proc.wait(timeout=15) == 0, "unclean reserve shutdown")
                return
            raise AssertionError(("reserve provisioning failed", proc.poll()))
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=10)

    def restart(self, mode):
        store = self.root / ("restart-" + mode)
        shutil.copytree(self.final, store)
        if mode == "blocks":
            self.provision(store)
        env, proof = self.inject(store, mode)
        address = ("127.0.0.1", free_port())
        command = [*self.cli(store), "--no-crawl", "--no-seed", "--bind", "%s:%s" % address]
        proc = subprocess.Popen(command, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            # Require successful search only after the actual fault or failed space probe.
            deadline = time.monotonic() + 10
            passed = 0
            while passed < 12:
                if proc.poll() is not None:
                    raise AssertionError(("startup under pressure", mode, proc.returncode,
                                          proc.communicate()[1]))
                require(time.monotonic() < deadline, "automatic read-only restart timed out")
                time.sleep(.05)
                if not proof.stat().st_size:
                    continue
                term, wanted = [("corundum", "north"), ("orchid", None), ("selenographic", "east")][passed % 3]
                client = http.client.HTTPConnection(*address, timeout=2)
                try:
                    client.request("GET", "/api/search?lexical=true&q=" + term)
                    reply = client.getresponse()
                    payload = reply.read()
                except (OSError, http.client.RemoteDisconnected):
                    if passed:
                        raise
                    continue
                finally:
                    client.close()
                require(reply.status == 200, (reply.status, payload[:200]))
                hits = [r["url"] for r in json.loads(payload)["results"]]
                require(hits == ([ORIGIN + wanted] if wanted else []), (term, hits))
                passed += 1
            client = http.client.HTTPConnection(*address, timeout=2)
            try:
                client.request("GET", "/api/stats")
                report = json.loads(client.getresponse().read())["volume"]
                require(report["read_only"] and not report["recovery_bytes"], report)
            finally:
                client.close()
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait(timeout=10)
        require(self.identity(store, 2) == self.after, "identity changed after forced shutdown")
        self.verify_hits(store)
        return passed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--cycles", type=int, default=0, help="additional seeded failure trials")
    parser.add_argument("--seed", type=int, default=2101)
    parser.add_argument("--workers", type=int, default=1)
    args = parser.parse_args()
    require(sys.platform == "linux" and 1 <= args.workers <= 16 and args.cycles >= 0,
            "use Linux with 1 to 16 workers and nonnegative cycles")
    binary = args.binary.resolve(strict=True)
    modes = ["write", "quota", "partial", "sync", "directory", "worker-kill",
             "wal", "wal-kill", "preallocate"]
    with tempfile.TemporaryDirectory(prefix="sift-fault21-") as work:
        suite = Fixture(binary, Path(work).resolve())
        suite.logical_limit()
        for mode in modes:
            suite.trial(mode, False, detailed=True)
            if not mode.startswith("wal"):
                suite.trial(mode, True, detailed=True)
        suite.trial("retire-kill", True, detailed=True)
        suite.location()
        suite.corrupt()
        passed = {mode: suite.restart(mode) for mode in ("wal", "blocks", "inodes")}
        rng = random.Random(args.seed)
        jobs = []
        for _ in range(args.cycles):
            mode = rng.choice(modes)
            jobs.append((mode, not mode.startswith("wal") and rng.choice([True, False]), rng.getrandbits(31)))
        counts = Counter()
        with ThreadPoolExecutor(args.workers) as pool:
            for i, mode in enumerate(pool.map(lambda job: suite.trial(*job), jobs), 1):
                counts[mode] += 1
                if i % 500 == 0:
                    print("Verified", i, "randomized trials", file=sys.stderr, flush=True)
        print(json.dumps(dict(binary_sha256=sha256(binary.read_bytes()).hexdigest(),
                              injected=modes + ["retire-kill"], budget_rejection=True,
                              volume_identity=True, corrupt_fallback_refused=True, reserve_released=True,
                              restart_searches=passed,
                              seed=args.seed, extra_cycles=sum(counts.values()), faults=counts)))


if __name__ == "__main__":
    main()
