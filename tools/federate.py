"""Search independent SIFT nodes concurrently. Requires only Python 3.9+."""
import argparse
import http.client
import ipaddress
import json
import math
import os
import queue
import re
import sys
import threading
import time
from urllib.parse import urlsplit


MAX_BYTES = 2 * 1024 * 1024


def node(spec):
    name, _, address = spec.partition("=")
    if not re.fullmatch(r"[a-zA-Z][a-zA-Z0-9_]{0,31}", name):
        raise ValueError("supply each node as NAME=URL")
    endpoint = urlsplit(address)
    if (endpoint.scheme not in ("http", "https") or not endpoint.hostname
            or endpoint.username is not None or endpoint.path not in ("", "/")
            or endpoint.query or endpoint.fragment or endpoint.port == 0):
        raise ValueError("supply an HTTP(S) origin without credentials or path")
    if endpoint.scheme == "http" and endpoint.hostname != "localhost":
        # Plain HTTP is intended for local nodes and trusted private networks.
        ip = ipaddress.ip_address(endpoint.hostname)
        if not ip.is_loopback and not any(ip in ipaddress.ip_network(cidr)
                                          for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16")):
            raise ValueError("use HTTPS or a loopback/private SIFT address")
    token = os.environ.get(f"SIFT_NODE_{name.upper()}_KEY")
    if token is not None and not re.fullmatch(r"[!-~]{1,512}", token):
        raise ValueError(f"invalid key for node {name}")
    return name, endpoint, token


def identity(url):
    if not isinstance(url, str) or not url or len(url) > 8192:
        raise ValueError("invalid result URL")
    u = urlsplit(url)
    if u.scheme not in ("http", "https") or not u.hostname or u.username is not None:
        raise ValueError("invalid result URL")
    # Ignore fragments, normalize host and default port, retain exact query.
    return (u.scheme, u.hostname, u.port or (443 if u.scheme == "https" else 80),
            u.path or "/", u.query)


def request(endpoint, key, body, timeout):
    transport = http.client.HTTPSConnection if endpoint.scheme == "https" else http.client.HTTPConnection
    conn = transport(endpoint.hostname, endpoint.port, timeout=timeout)
    headers = {"Content-Type": "application/json", "Connection": "close"}
    if key:
        headers["Authorization"] = "Bearer " + key
    try:
        # http.client neither follows redirects nor consults proxy variables.
        conn.request("POST", "/api/search", body, headers)
        reply = conn.getresponse()
        if reply.status != 200:
            return None, f"HTTP {reply.status}"
        raw = reply.read(MAX_BYTES + 1)
        if len(raw) > MAX_BYTES:
            return None, "oversized response"
        data = json.loads(raw)
        rows = data.get("results") if isinstance(data, dict) else None
        if not isinstance(rows, list) or len(rows) > 100:
            raise ValueError("invalid result list")
        for row in rows:
            if not isinstance(row, dict):
                raise ValueError("invalid result object")
            identity(row.get("url"))
        # Round-trip validation prevents non-finite scores spoiling the output.
        json.dumps(rows, allow_nan=False)
        return rows, None
    finally:
        conn.close()


def fuse(lists, limit):
    matches = {}
    for name, rows in lists:
        for rank, row in enumerate(rows, 1):
            key = identity(row["url"])
            best, ranks = matches.setdefault(key, ((rank, name, row), {}))
            if name in ranks:
                continue
            ranks[name] = rank
            if (rank, name) < best[:2]:
                matches[key] = ((rank, name, row), ranks)
    ordered = []
    for (rank, source, row), ranks in matches.values():
        rrf = math.fsum(1 / (60 + r) for r in ranks.values())
        ordered.append(dict(row, source=source, ranks=ranks, rrf=rrf))
    ordered.sort(key=lambda row: (-row["rrf"], min(row["ranks"].values()), row["url"]))
    return ordered[:limit]


def search(nodes, body, limit, timeout):
    messages = queue.Queue()

    def run(name, endpoint, key):
        try:
            rows, error = request(endpoint, key, body, timeout)
        except TimeoutError:
            rows, error = None, "timeout"
        except (ValueError, RecursionError, OverflowError, OSError, http.client.HTTPException):
            rows, error = None, "connection or response error"
        messages.put((name, rows, error))

    # A daemon worker cannot prolong the CLI past a hanging DNS lookup or
    # slowly dripping response. The deadline is shared by all nodes.
    end = time.monotonic() + timeout
    for args in nodes:
        threading.Thread(target=run, args=args, daemon=True).start()
    successes, failures = {}, {name: "timeout" for name, _, _ in nodes}
    for _ in nodes:
        try:
            name, rows, error = messages.get(timeout=max(0, end - time.monotonic()))
        except queue.Empty:
            break
        if error:
            failures[name] = error
        else:
            del failures[name]
            successes[name] = rows
    return {"results": fuse(sorted(successes.items()), limit),
            "responded": sorted(successes), "errors": failures, "partial": bool(failures)}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--node", action="append", required=True, metavar="NAME=URL",
                   help="repeat for up to 16 SIFT nodes, optional SIFT_NODE_NAME_KEY")
    p.add_argument("--timeout", type=float, default=3, help="total network deadline in seconds")
    p.add_argument("--limit", type=int, default=10, help="number of fused results")
    p.add_argument("--category")
    p.add_argument("--lang")
    p.add_argument("--lexical", action="store_true")
    p.add_argument("query")
    args = p.parse_args()
    if not 0 < args.timeout <= 120 or not 1 <= args.limit <= 100 or len(args.node) > 16:
        p.error("use 1..16 nodes, 1..100 results and a positive timeout up to 120 seconds")
    if not args.query.strip() or len(args.query.encode()) > 2048:
        p.error("use a nonempty query of at most 2048 UTF-8 bytes")
    try:
        nodes = [node(spec) for spec in args.node]
    except ValueError as e:
        p.error(str(e))
    if len({name.upper() for name, _, _ in nodes}) != len(nodes):
        p.error("use unique node names")
    origins = {(u.scheme, u.hostname, u.port or (443 if u.scheme == "https" else 80))
               for _, u, _ in nodes}
    if len(origins) != len(nodes):
        p.error("use distinct node addresses")
    data = {"q": args.query, "limit": min(100, 3 * args.limit), "lexical": args.lexical}
    for field in ("category", "lang"):
        if getattr(args, field):
            data[field] = getattr(args, field)
    result = search(nodes, json.dumps(data).encode(), args.limit, args.timeout)
    print(json.dumps(result, allow_nan=False))
    return 0 if result["responded"] else 1


if __name__ == "__main__":
    sys.exit(main())
