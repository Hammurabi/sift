"""Incremental, immutable SIFT shards with optional hierarchical query routing.

Python 3.10+ and the adjacent federate.py. See docs/shards15.md.
"""
import argparse
import concurrent.futures as futures
import contextlib
import datetime
import gzip
import hashlib
from html.parser import HTMLParser
import io
import json
import math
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
import unicodedata
from urllib.parse import urlunsplit
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))
import federate

MIB = 1 << 20
MAX_BODY, MAX_ROW = MIB // 2, 4 * MIB
MAX_LEAF, MAX_ROWS = 256 * MIB, 50_000
WIDTH, FAN = 65536, 8  # bytes per Bloom summary, leaves per parent
PLAIN = re.compile(r"[A-Za-z0-9]+(?: +[A-Za-z0-9]+)*")
ALNUM = re.compile(r"[^\W_]+", re.UNICODE)


def require(ok, message):
    if not ok:
        raise ValueError(message)


def encode(x):
    return json.dumps(x, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def canonical(url):
    require(isinstance(url, str) and len(url.encode()) <= 8192 and url.strip() == url
            and not re.search(r"[\\\x00-\x20\x7f]", url), "invalid URL")
    scheme, host, port, path, query = federate.identity(url)
    require(not any(re.sub("(?i)%2e", ".", part) in (".", "..") for part in path.split("/")),
            "normalize URL dot segments before submission")
    host = "[" + host + "]" if ":" in host else host.encode("idna").decode("ascii")
    if port != (443 if scheme == "https" else 80):
        host += ":" + str(port)
    return urlunsplit((scheme, host, path, query, ""))


def partition(url, n):
    return int.from_bytes(hashlib.blake2b(url.encode(), digest_size=8).digest(), "big") % n


def lines(stream):
    while True:
        line = stream.readline(MAX_ROW + 1)
        if not line:
            return
        require(len(line) <= MAX_ROW, "oversized JSON row")
        if line.strip():
            yield json.loads(line)


class Text(HTMLParser):
    def __init__(self):
        super().__init__()
        self.parts, self.hidden = [], 0

    def handle_data(self, data):
        if not self.hidden:
            self.parts.append(data)

    def handle_starttag(self, tag, attrs):
        if tag in ("script", "style", "noscript", "template"):
            self.hidden += 1

    def handle_endtag(self, tag):
        if tag in ("script", "style", "noscript", "template"):
            self.hidden = max(0, self.hidden - 1)


def headers(parts):
    result = {}
    for line in parts:
        name, sep, value = line.partition(b":")
        require(sep, "invalid header")
        name = name.lower().strip()
        require(name != b"content-length" or name not in result, "duplicate length")
        result[name] = value.strip()
    return result


def response(payload):
    block, sep, data = payload.partition(b"\r\n\r\n")
    require(sep and len(block) <= 65536, "bad HTTP envelope")
    status, *fields = block.split(b"\r\n")
    h = headers(fields)
    kind = h.get(b"content-type", b"").split(b";")[0].strip().lower()
    if (not re.match(br"HTTP/\S+ 2\d\d\b", status) or kind not in (b"text/html", b"text/plain")
            or b"transfer-encoding" in h or h.get(b"content-encoding", b"identity") != b"identity"):
        return ""
    text = data.decode("utf-8")
    if kind == b"text/plain":
        return text
    parser = Text()
    parser.feed(text)
    parser.close()
    return " ".join(" ".join(parser.parts).split())


def warc(stream, stats):
    while True:
        version = stream.readline(32)
        if not version:
            return
        require(version in (b"WARC/1.0\r\n", b"WARC/1.1\r\n"), "invalid WARC version")
        left, parts = 65536, []
        while True:
            line = stream.readline(left + 1)
            require(line.endswith(b"\r\n") and len(line) <= left, "truncated or oversized WARC headers")
            left -= len(line)
            if line == b"\r\n":
                break
            parts.append(line)
        h = headers(parts)
        size = h.get(b"content-length", b"")
        require(re.fullmatch(br"[0-9]{1,10}", size), "invalid WARC size")
        size = int(size)
        kind = h.get(b"warc-type")
        text = ""
        if kind in (b"conversion", b"response") and size <= MAX_ROW:
            payload = stream.read(size)
            require(len(payload) == size, "truncated WARC")
            try:
                text = payload.decode("utf-8") if kind == b"conversion" else response(payload)
            except UnicodeDecodeError:
                pass
        else:
            while size:
                part = stream.read(min(size, 65536))
                require(part, "truncated WARC payload")
                size -= len(part)
        require(stream.read(4) == b"\r\n\r\n", "truncated WARC terminator")
        if not text.strip() or len(text.encode()) > MAX_BODY:
            stats["skipped"] += 1
            continue
        row = dict(url=h.get(b"warc-target-uri", b"").decode(), text=text,
                   lang=h.get(b"warc-identified-content-language", b"").decode())
        if b"warc-date" in h:
            date = datetime.datetime.fromisoformat(h[b"warc-date"].decode().replace("Z", "+00:00"))
            require(date.tzinfo, "missing WARC timezone")
            row["timestamp"] = int(date.timestamp())
        yield row


def source(path, stats, fmt):
    with contextlib.ExitStack() as stack:
        f = sys.stdin.buffer if str(path) == "-" else stack.enter_context(open(path, "rb"))
        if f.peek(2).startswith(b"\x1f\x8b"):
            f = stack.enter_context(gzip.GzipFile(fileobj=f, mode="rb"))
        if fmt == "auto":
            fmt = "warc" if f.peek(8).startswith(b"WARC/") else "jsonl"
        yield from (warc(f, stats) if fmt == "warc" else lines(f))


def tokens(s):
    folded = unicodedata.normalize("NFKD", s.casefold())
    return ALNUM.findall("".join(c for c in folded if not unicodedata.combining(c)))


def probes(word):
    a, b = struct.unpack("<II", hashlib.blake2s(word.encode(), digest_size=8).digest())
    return tuple((a + i * (b | 1)) % (8 * WIDTH) for i in range(4))


def bloom_insert(bits, row):
    for field in ("text", "body", "title", "url", "description"):
        for word in set(tokens(row.get(field, ""))):
            for bit in probes(word):
                bits[bit // 8] |= 1 << (bit % 8)


def checked(path, expected):
    with path.open("rb") as f:
        data = f.read(WIDTH + 1)
    require(len(data) == WIDTH and digest(data) == expected, "damaged route summary")
    return data


def write_summary(path, data):
    path.write_bytes(data)
    return digest(data)


def manifest(root):
    path = root / "catalog.json"
    if not path.exists():
        return None
    require(path.stat().st_size <= MIB, "oversized catalog")
    cat = json.loads(path.read_bytes())
    require(cat["version"] == 1 and 1 <= cat["count"] <= 256, "unsupported catalog")
    for section, cap in [("leaves", cat["count"]), ("groups", (cat["count"] + FAN - 1) // FAN)]:
        for i, item in cat[section].items():
            require(i in {str(n) for n in range(cap)} and re.fullmatch("[0-9a-f]{32}", item["rev"]),
                    "invalid catalog entry")
    require({int(i) // FAN for i in cat["leaves"]} == set(map(int, cat["groups"])), "inconsistent groups")
    return cat


def leaf(root, cat, i):
    return root / cat["leaves"][str(i)]["rev"] / f"part-{i}"


def routes(root, cat, query, route):
    all_ids = sorted(map(int, cat["leaves"]))
    selected, probes_read = [], 0
    words = query.lower().split()
    if not route or not PLAIN.fullmatch(query) or {"or", "not", "and"}.intersection(words):
        return all_ids, 0
    test = [probes(w) for w in set(words)]

    def maybe(bits):
        return all(all(bits[p // 8] & (1 << (p % 8)) for p in word) for word in test)

    for g, item in cat["groups"].items():
        probes_read += 1
        if maybe(checked(root / item["rev"] / f"group-{g}", item["sha"])):
            for i in range(int(g) * FAN, int(g) * FAN + FAN):
                if str(i) in cat["leaves"]:
                    probes_read += 1
                    if maybe(checked(leaf(root, cat, i) / "filter", cat["leaves"][str(i)]["sha"])):
                        selected.append(i)
    return sorted(selected), probes_read


def execute(binary, store, args, timeout, compact=False):
    env = {k: v for k, v in os.environ.items() if not k.startswith("SIFT_")}
    if compact:
        env["SIFT_CHAMPIONS"] = "1"
    result = subprocess.run([binary, "--dir", store, *args], env=env, capture_output=True,
                            timeout=timeout, check=True)
    return json.loads(result.stdout)


def compile_leaf(binary, folder, count, compact):
    store = folder / "store"
    if compact:
        args = ["--impact", "--target-page-bytes", "256", "compile",
                folder / "rows.jsonl.gz", "--terms", "8192", "--tier", "auto"]
    else:
        args = ["import", folder / "rows.jsonl.gz", "--tier", "full"]
    status = execute(binary, store, args, 900)
    require(status["stop"] == "complete" and status["submitted"] == count and
            status["indexed"] + status["duplicate"] == count, "incomplete shard import")
    if not compact:
        execute(binary, store, ["pack"], 900)
    require(execute(binary, store, ["check"], 900)["integrity"] == "ok", "failed shard check")
    indexed = execute(binary, store, ["stats"], 900)["documents"]
    require(indexed == status["indexed"] and indexed > 0, "missing rows in shard")
    return indexed


def update(root, records, binary, count=None, compact=None, compiler=compile_leaf):
    root.mkdir(exist_ok=True, parents=True)
    lock = root / "writer.lock"
    with lock.open("x") as owner:
        owner.write(str(os.getpid()))
    rev = uuid.uuid4().hex
    target = root / rev
    try:
        cat = manifest(root)
        if cat is None:
            cat = dict(version=1, count=count if count is not None else 9,
                       compact=bool(compact), leaves={}, groups={})
        n = cat["count"]
        require(1 <= n <= 256 and count in (None, n) and compact in (None, cat["compact"]),
                "shard count and build mode are fixed when the catalog is created")
        touched = set()
        target.mkdir()
        with contextlib.closing(sqlite3.connect(target / "stage.db")) as db:
            db.executescript("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA cache_size=-8192;"
                             "CREATE TABLE rows(k INTEGER,url TEXT,row BLOB,PRIMARY KEY(k,url)) WITHOUT ROWID;")
            totals = {}

            def put(i, doc, initial=False):
                url = doc["url"]
                old = db.execute("SELECT length(row) FROM rows WHERE k=? AND url=?", (i, url)).fetchone()
                if old:
                    totals[i][0] -= 1
                    totals[i][1] -= old[0]
                if doc.get("_delete") is True:
                    db.execute("DELETE FROM rows WHERE k=? AND url=?", (i, url))
                    return
                require("_delete" not in doc and not ("text" in doc and "body" in doc), "invalid update")
                text = doc.get("text", doc.get("body"))
                require(isinstance(text, str) and text.strip() and len(text.encode()) <= MAX_BODY,
                        "empty or oversized body")
                if not initial and "time" not in doc and not doc.get("timestamp"):
                    doc["timestamp"] = int(time.time())
                data = encode(doc) + b"\n"
                require(len(data) <= MAX_ROW, "oversized replay record")
                totals[i][0] += 1
                totals[i][1] += len(data)
                require(totals[i][0] <= MAX_ROWS and totals[i][1] <= MAX_LEAF,
                        "shard over capacity, choose a larger count in a new directory")
                db.execute("INSERT OR REPLACE INTO rows VALUES(?,?,?)", (i, url, data))

            for doc in records:
                doc["url"] = url = canonical(doc["url"])
                i = partition(url, n)
                if i not in touched:
                    touched.add(i)
                    totals[i] = [0, 0]
                    if str(i) in cat["leaves"]:
                        h = hashlib.sha256()
                        with gzip.open(leaf(root, cat, i) / "rows.jsonl.gz", "rb") as stream:
                            for existing in lines(stream):
                                put(i, existing, True)
                                h.update(encode(existing) + b"\n")
                        require(h.hexdigest() == cat["leaves"][str(i)]["replay"], "damaged replay stream")
                put(i, doc)
            require(touched, "no eligible changes")
            for i in sorted(touched):
                size, _ = totals[i]
                if size == 0:
                    cat["leaves"].pop(str(i), None)
                    continue
                out = target / f"part-{i}"
                out.mkdir()
                bits = bytearray(WIDTH)
                h = hashlib.sha256()
                with gzip.open(out / "rows.jsonl.gz", "wb", compresslevel=3) as stream:
                    for data, in db.execute("SELECT row FROM rows WHERE k=? ORDER BY url", (i,)):
                        h.update(data)
                        stream.write(data)
                        bloom_insert(bits, json.loads(data))
                indexed = compiler(binary, out, size, cat["compact"])
                cat["leaves"][str(i)] = dict(rev=rev, rows=size, indexed=indexed,
                    sha=write_summary(out / "filter", bits), replay=h.hexdigest())
        (target / "stage.db").unlink()
        for g in sorted({i // FAN for i in touched}):
            parent = 0
            children = [i for i in range(g * FAN, g * FAN + FAN) if str(i) in cat["leaves"]]
            if not children:
                cat["groups"].pop(str(g), None)
                continue
            for i in children:
                data = checked(leaf(root, cat, i) / "filter", cat["leaves"][str(i)]["sha"])
                parent |= int.from_bytes(data, "little")
            sha = write_summary(target / f"group-{g}", parent.to_bytes(WIDTH, "little"))
            cat["groups"][str(g)] = dict(rev=rev, sha=sha)
        cat["generation"] = rev
        with (target / "next").open("xb") as f:
            f.write(encode(cat))
            f.flush()
            os.fsync(f.fileno())
        os.replace(target / "next", root / "catalog.json")
        return dict(generation=rev, touched=sorted(touched), shards=n, compact=cat["compact"],
                    rows=sum(d["rows"] for d in cat["leaves"].values()),
                    indexed=sum(d["indexed"] for d in cat["leaves"].values()))
    except Exception:
        if not (root / "catalog.json").exists() or manifest(root)["generation"] != rev:
            shutil.rmtree(target, ignore_errors=True)
        raise
    finally:
        lock.unlink()


def features(query, row):
    q = set(tokens(query))
    denom = max(1, len(q))
    ranks = list(row["ranks"].values())
    values = [1 / min(ranks), min(1.0, len(ranks) / 4)]
    for name in ("title", "snippet", "url"):
        value = row.get(name, "")
        require(isinstance(value, str) and len(value) <= 65536, "bad result field")
        values += [len(q & set(tokens(value))) / denom, float(query.casefold() in value.casefold())]
    return [round(255 * v) for v in values]


def fit(records):
    # Pairwise logistic loss with bounded one-pass updates. Each signed
    # coefficient shares a single scale, so ranking needs integer dots only.
    w, pairs = [1.0, 0.1] + [0.0] * 6, 0
    for sample in records:
        q, rows = sample["q"], sample["results"]
        require(1 <= len(rows) <= 100 and isinstance(q, str) and 0 < len(q) <= 2048, "bad training list")
        data = []
        for i, row in enumerate(rows):
            grade = row["grade"]
            require(type(grade) is int and 0 <= grade <= 10, "expected integer grades 0..10")
            rank = row.get("ranks", {"sample": i + 1})
            require(isinstance(rank, dict) and 1 <= len(rank) <= 272 and
                    all(type(r) is int and 1 <= r <= 100 for r in rank.values()), "invalid training ranks")
            data.append((grade, features(q, dict(row, ranks=rank))))
        for grade, a in data:
            for other, b in data:
                if grade <= other:
                    continue
                x = [(u - v) / 255 for u, v in zip(a, b)]
                logit = sum(s * t for s, t in zip(w, x))
                step = 0.4 / math.sqrt(1 + pairs / 32) / (1 + math.exp(min(logit, 40)))
                w = [s * 0.9999 + step * t for s, t in zip(w, x)]
                pairs += 1
    require(pairs > 0, "need at least one pair with different grades")
    scale = max(map(abs, w))
    return dict(version=1, pairs=pairs, weights=[round(127 * v / scale) for v in w])


def rerank(query, results, model):
    weights = model["weights"]
    require(model["version"] == 1 and len(weights) == 8 and
            all(type(w) is int and -127 <= w <= 127 for w in weights), "invalid ranking model")
    for row in results:
        row["rank_i8"] = sum(x * w for x, w in zip(features(query, row), weights))
    results.sort(key=lambda r: -r["rank_i8"])  # stable ties preserve RRF order


def search(root, binary, query, route=False, limit=10, workers=4, timeout=15, nodes=(), model=None):
    require(query.strip() and len(query.encode()) <= 2048, "invalid query")
    require(1 <= limit <= 100 and 1 <= workers <= 32 and 0 < timeout <= 120, "invalid search limits")
    cat = manifest(root)
    require(cat is not None, "no published catalog")
    chosen, summaries = routes(root, cat, query, route)
    require(len(nodes) <= 16 and len({name.upper() for name, _, _ in nodes}) == len(nodes) and
            not any(name.lower().startswith("local_") for name, _, _ in nodes), "duplicate or reserved node name")
    require(len({(u.scheme, u.hostname, u.port or (443 if u.scheme == "https" else 80))
                 for _, u, _ in nodes}) == len(nodes), "duplicate node address")
    errors, responded, lists = {}, [], []
    depth = min(3 * limit, 100)

    def local(i):
        store = leaf(root, cat, i) / "store"
        return execute(binary, store, ["search", "--lexical", "--limit", str(depth), "--", query],
                       timeout, cat["compact"])["results"]

    with futures.ThreadPoolExecutor(max_workers=workers + bool(nodes)) as pool:
        if nodes:
            body = encode(dict(q=query, lexical=True, limit=depth))
            remote = pool.submit(federate.search, nodes, body, len(nodes) * depth, timeout)
        pending = {pool.submit(local, i): f"local_{i}" for i in chosen}
        for job in futures.as_completed(pending):
            name = pending[job]
            try:
                rows = job.result()
                require(isinstance(rows, list) and len(rows) <= depth, "bad result list")
                for row in rows:
                    federate.identity(row["url"])
                lists.append((name, rows))
                responded.append(name)
            except (subprocess.SubprocessError, OSError, TypeError, ValueError, KeyError) as e:
                errors[name] = type(e).__name__
        if nodes:
            data = remote.result()
            errors.update(data["errors"])
            responded.extend(data["responded"])
            # Preserve per-node rank evidence instead of giving all remote
            # shards one shared vote. Duplicate URLs use the best node's text.
            for name in data["responded"]:
                rows = [r for r in data["results"] if name in r["ranks"]]
                lists.append((name, sorted(rows, key=lambda row: row["ranks"][name])))
    results = federate.fuse(sorted(lists), depth)
    if model is not None:
        rerank(query, results, model)
    return dict(generation=cat["generation"], selected=chosen, summaries_read=summaries,
                local_shards=len(cat["leaves"]), responded=sorted(responded), errors=errors,
                partial=bool(errors), approximate_routing=bool(summaries), results=results[:limit])


def test_federation(root, binary, url):
    from http.server import BaseHTTPRequestHandler, HTTPServer
    from threading import Thread

    class Reply(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path != "/api/search" or data["q"] != "zephyr" or not data["lexical"]:
                self.send_error(400)
                return
            body = encode({"results": [dict(url=url, title="remote match")]})
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with HTTPServer(("127.0.0.1", 0), Reply) as server:
        worker = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        worker.start()
        try:
            # Exercise the real transport without reading a user's node key.
            from urllib.parse import urlsplit
            node = ("mirror", urlsplit(f"http://127.0.0.1:{server.server_port}"), None)
            out = search(root, binary, "zephyr", True, nodes=[node])
            assert not out["partial"] and len(out["results"]) == 1
            assert len(out["results"][0]["ranks"]) == 2
            error = search(root, binary, "unknown", True, nodes=[node])
            assert error["partial"] and "mirror" in error["errors"]
        finally:
            server.shutdown()
            worker.join()


def self_test(binary):
    def fixture(_, out, n, compact):
        with gzip.open(out / "rows.jsonl.gz") as f:
            assert len(list(lines(f))) == n
        return n

    def record(kind, url, data):
        return (b"WARC/1.1\r\nWARC-Type: " + kind + b"\r\nWARC-Target-URI: " + url
                + b"\r\nContent-Length: " + str(len(data)).encode() + b"\r\n\r\n" + data + b"\r\n\r\n")

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        f = root / "mixed.warc.gz"
        a = "https://a.example/p1"
        b = next("https://b.example/p" + str(i) for i in range(100)
                 if partition("https://b.example/p" + str(i), 16) // FAN != partition(a, 16) // FAN)
        html = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>violet river</p><script>hidden</script>"
        raw = record(b"conversion", a.encode(), "zephyr بغداد".encode())
        f.write_bytes(gzip.compress(raw) + gzip.compress(record(b"response", b.encode(), html)))
        rows = list(source(f, {"skipped": 0}, "auto"))
        assert len(rows) == 2 and rows[-1]["text"] == "violet river"
        out = update(root, rows, binary, 16, compiler=compile_leaf if binary else fixture)
        assert out["indexed"] == 2
        old = manifest(root)
        assert routes(root, old, "zephyr", True) == ([partition(a, 16)], 3)
        assert len(routes(root, old, "violet OR zephyr", True)[0]) == 2
        if binary:
            result = search(root, binary, "zephyr", True)
            assert result["results"][0]["url"] == a and not result["partial"]
            test_federation(root, binary, a)
            compiled = root / "compact-ci"
            summary = update(compiled, rows, binary, 16, compact=True)
            assert summary["indexed"] == 2
            live = search(compiled, binary, "zephyr", True)
            assert live["results"][0]["url"] == a and not live["partial"]

        def edit(*changes):
            return update(root, changes, binary, compiler=compile_leaf if binary else fixture)

        edit(dict(url=a + "#new", text="amber clock"))
        new = manifest(root)
        assert routes(root, new, "zephyr", True)[0] == []
        assert routes(root, old, "zephyr", True)[0] == [partition(a, 16)]
        assert routes(root, new, "amber", True)[0] == [partition(a, 16)]
        assert leaf(root, old, partition(b, 16)) == leaf(root, new, partition(b, 16))
        if binary:
            assert not search(root, binary, "zephyr")["results"]
            assert search(root, binary, "amber")["results"][0]["url"] == a
        try:
            update(root, [dict(url=a, text="failed")], binary,
                   compiler=lambda *_: require(False, "simulated failure"))
            raise AssertionError("publication should fail")
        except ValueError as e:
            assert str(e) == "simulated failure"
        assert manifest(root) == new and not (root / "writer.lock").exists()
        try:
            list(warc(io.BytesIO(raw[:-2]), {"skipped": 0}))
            raise AssertionError("truncation should fail")
        except ValueError:
            pass
        assert edit(dict(url=a, _delete=True))["rows"] == 1
        if binary:
            assert not search(root, binary, "amber")["results"]
        candidates = [dict(url=a, title="clouds", grade=0), dict(url=b, title="violet river", grade=3)]
        model = fit([dict(q="violet river", results=candidates)] * 8)
        fused = federate.fuse([("node", candidates)], 2)
        rerank("violet river", fused, model)
        assert fused[0]["url"] == b and len(model["weights"]) == 8
        damaged = leaf(root, manifest(root), partition(b, 16)) / "filter"
        damaged.write_bytes(b"bad")
        try:
            routes(root, manifest(root), "violet", True)
            raise AssertionError("corruption should fail")
        except ValueError:
            pass
    return dict(self_test="passed", native=bool(binary))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dir", type=Path)
    parser.add_argument("--binary")
    parser.add_argument("--self-test", action="store_true")
    sub = parser.add_subparsers(dest="action")
    up = sub.add_parser("update")
    up.add_argument("source")
    up.add_argument("--format", choices=("jsonl", "warc", "auto"), default="auto")
    up.add_argument("--shards", type=int)
    up.add_argument("--compact", action="store_true", default=None)
    query = sub.add_parser("search")
    query.add_argument("q")
    query.add_argument("--route", action="store_true")
    query.add_argument("--node", action="append", default=[], metavar="NAME=URL")
    query.add_argument("--workers", type=int, default=4)
    query.add_argument("--limit", type=int, default=10)
    query.add_argument("--timeout", type=float, default=15)
    query.add_argument("--model", type=Path)
    train = sub.add_parser("fit")
    train.add_argument("source")
    args = parser.parse_args()
    if args.self_test:
        result = self_test(args.binary)
    elif args.action == "fit":
        result = fit(source(args.source, {}, "jsonl"))
    elif not args.dir or not args.action:
        parser.error("supply --dir and an action")
    elif args.action == "update":
        stats = {"skipped": 0}
        result = update(args.dir, source(args.source, stats, args.format),
                        args.binary or "sift", args.shards, args.compact)
        result.update(stats)
    else:
        if args.model is not None:
            require(args.model.stat().st_size < 4096, "oversized model")
        model = json.loads(args.model.read_bytes()) if args.model else None
        result = search(args.dir, args.binary or "sift", args.q, args.route, args.limit, args.workers,
                        args.timeout, [federate.node(s) for s in args.node], model)
    print(json.dumps(result, allow_nan=False))
    return int(bool(result.get("partial")))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, KeyError, TypeError, OSError, EOFError, sqlite3.Error, subprocess.SubprocessError) as exc:
        sys.exit("shards15: " + str(exc))
