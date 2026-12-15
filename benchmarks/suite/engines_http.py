"""Loopback-only transport for the disposable container benchmarks."""
import http.client
import json
import os
import secrets
import subprocess
import threading
import time
from itertools import islice


def encode(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def batches(records, size=1000):
    stream = iter(records)
    while batch := list(islice(stream, size)):
        yield batch


class HTTP:
    def __init__(self, port, headers=None):
        self.conn = http.client.HTTPConnection("127.0.0.1", int(port), timeout=120)
        self.headers = headers or {}

    def request(self, method, path, body=None, content_type="application/json", lines=False):
        if body is not None and not isinstance(body, bytes):
            body = encode(body)
        headers = dict(self.headers)
        if body is not None:
            headers["Content-Type"] = content_type
        self.conn.request(method, path, body, headers)
        reply = self.conn.getresponse()
        payload = reply.read()
        if not 200 <= reply.status < 300:
            raise RuntimeError(f"{method} {path[:100]} HTTP {reply.status}: {payload[:512]!r}")
        if lines:
            return [json.loads(line) for line in payload.splitlines()]
        return json.loads(payload)

    def close(self):
        self.conn.close()


def records(path):
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            key, url, title, body = line.rstrip("\n").split("\t", 3)
            yield dict(id=key, url=url, title=title, body=body)


def stored(record):
    return record["url"], record["title"], record["body"]


class Container:
    """One disposable server per corpus. Keep the data on the host for sizing."""
    env = {}
    headers = {}
    command = ()

    def __init__(self, root, cpu):
        self.container = "sift-bench-" + secrets.token_hex(10)
        self.data = root / "data"
        self.data.mkdir()
        self.clients = []
        self.local = threading.local()
        self.key = secrets.token_hex(20)
        self.configure()
        args = ["docker", "run", "--detach", "--pull=never", "--name", self.container,
                "--cpuset-cpus", str(cpu), "--memory", "6g",
                "--publish", f"127.0.0.1::{self.port}",
                "--mount", f"type=bind,src={self.data},dst={self.target}"]
        # Keep benchmark files owned by the caller. Elastic needs membership
        # in group 0 for read access to its packaged configuration.
        if os.getuid():
            args.extend(["--user", f"{os.getuid()}:0"])
        else:
            self.data.chmod(0o770)
        for key, value in self.env.items():
            args.extend(["--env", f"{key}={value}"])
        try:
            subprocess.run([*args, self.image, *self.command], check=True, stdout=subprocess.DEVNULL)
            self.wait()
        except BaseException:
            self.close()
            raise

    def configure(self):
        pass

    def wait(self):
        address = subprocess.check_output(["docker", "port", self.container, f"{self.port}/tcp"],
                                          text=True).strip()
        if not address.startswith("127.0.0.1:"):
            raise RuntimeError("benchmark requires a loopback-only service")
        self.host_port = int(address.split(":")[1])
        deadline = time.monotonic() + 180
        while True:
            try:
                if self.ready():
                    return
            except (OSError, RuntimeError, http.client.HTTPException, json.JSONDecodeError):
                self.disconnect()
            if time.monotonic() > deadline:
                logs = subprocess.run(["docker", "logs", "--tail", "15", self.container],
                                      capture_output=True, text=True)
                raise RuntimeError((logs.stdout + logs.stderr).replace(self.key, "***"))
            time.sleep(0.4)

    def request(self, *args, **kwargs):
        if not hasattr(self.local, "http"):
            self.local.http = HTTP(self.host_port, self.headers)
            self.clients.append(self.local.http)
        return self.local.http.request(*args, **kwargs)

    def storage(self):
        total = 0
        for path in self.data.rglob("*"):
            try:
                if path.is_file() and not path.is_symlink():
                    total += path.stat().st_size
            except FileNotFoundError:
                # A background compaction may have retired a segment.
                continue
        return {"total_bytes": total, "index_bytes": None}

    def disconnect(self):
        for client in self.clients:
            client.close()
        self.clients.clear()
        self.local = threading.local()

    def cold_restart(self):
        self.disconnect()
        subprocess.run(["docker", "restart", "--time", "60", self.container],
                       check=True, stdout=subprocess.DEVNULL)
        self.wait()

    def close(self):
        self.disconnect()
        subprocess.run(["docker", "rm", "-f", self.container], check=False, stdout=subprocess.DEVNULL)
