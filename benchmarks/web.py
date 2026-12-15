"""Pipe one pinned WET object to separate CLI processes without a disk archive."""
from contextlib import ExitStack
from email.utils import parsedate_to_datetime
import errno
import http.client
import json
import os
import subprocess
import time

OBJECT = ("crawl-data/CC-MAIN-2026-47/segments/1793958855894.80/wet/"
          "CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz")
BUDGET = 512 * 1024 * 1024


def open_object():
    # Respect backoff from the public archive. Retry only before starting
    # the CLI, so a partial response cannot double-count previous records.
    for attempt in range(4):
        conn = http.client.HTTPSConnection("data.commoncrawl.org", timeout=120)
        conn.request("GET", "/" + OBJECT, headers={
            "Accept-Encoding": "identity", "User-Agent": "Sift-WET/1.0"})
        response = conn.getresponse()
        if response.status == 200:
            return conn, response
        status = response.status
        hint = response.getheader("Retry-After", "0")
        response.close()
        conn.close()
        if attempt == 3 or status not in (429, 500, 502, 503, 504):
            raise RuntimeError(f"Common Crawl HTTP {status}")
        delay = 15 * 2**attempt
        if hint.isdigit():
            delay = max(delay, int(hint))
        else:
            delay = max(delay, parsedate_to_datetime(hint).timestamp() - time.time())
        if delay > 180:
            raise RuntimeError("Archive requested a longer backoff, try again later")
        print(f"Archive HTTP {status}, waiting {delay:.0f}s", flush=True)
        time.sleep(delay)


def pipe_closed(error):
    # Windows can signal an early reader exit as EINVAL on a pipe write.
    return isinstance(error, BrokenPipeError) or (
        os.name == "nt" and error.errno == errno.EINVAL)


def stream(binaries, stores, limit, env, *, import_options=None):
    """Send the same byte stream to each independent importer with bounded buffers."""
    if not binaries or len(binaries) != len(stores):
        raise ValueError("one destination per binary is required")
    with ExitStack() as stack:
        conn, response = open_object()
        stack.callback(conn.close)
        stack.callback(response.close)
        remaining = int(response.getheader("Content-Length", "0"))
        if not 0 < remaining <= BUDGET:
            raise ValueError("unexpected WET size")
        jobs = []
        if import_options is None:
            import_options = [()] * len(stores)
        for binary, store, flags in zip(binaries, stores, import_options, strict=True):
            job = stack.enter_context(subprocess.Popen(
                [binary, "--dir", store, "import", "-", "--format", "wet",
                 "--tier", "auto", "--limit", str(limit), *flags], env=env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE))
            jobs.append(job)
        active = jobs.copy()
        while remaining and active:
            block = response.read(min(64 * 1024, remaining))
            if not block:
                raise EOFError("incomplete WET stream")
            remaining -= len(block)
            for proc in active.copy():
                try:
                    proc.stdin.write(block)
                except OSError as error:
                    if not pipe_closed(error):
                        raise
                    # A successful prefix import closes stdin at the limit.
                    active.remove(proc)
        response.close()
        reports = []
        for proc in jobs:
            try:
                proc.stdin.close()
            except OSError as error:
                if not pipe_closed(error):
                    raise
            status = proc.wait(timeout=240)
            if status:
                raise subprocess.CalledProcessError(status, proc.args)
            result = json.loads(proc.stdout.read())
            if result["stop"] == "complete" and (remaining or proc not in active):
                raise EOFError("importer finished before reading the WET object")
            if result["stop"] == "limit" and result["submitted"] != limit:
                raise RuntimeError("unexpected importer record count")
            if result["stop"] not in ("complete", "limit"):
                raise RuntimeError(f"import stopped at {result['stop']}")
            result["sources"] = [OBJECT]
            reports.append(result)
        return reports
