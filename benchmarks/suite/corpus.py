#!/usr/bin/env python3
"""Build the common local input for all search adapters. Python 3.12, stdlib only.

python3 -I benchmarks/suite/corpus.py web /tmp/web --limit 100000
python3 -I benchmarks/suite/corpus.py scifact /tmp/scifact
python3 -I benchmarks/suite/corpus.py arabic /tmp/arabic

The public WET objects are consumed directly from HTTPS. Only normalized
passages and benchmark metadata are retained. Do not publish the fixtures.
"""
import argparse
from collections import defaultdict
from contextlib import closing
import csv
from email.utils import parsedate_to_datetime
import gzip
import hashlib
import http.client
import io
import json
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
import time
import unicodedata
import urllib.error
import urllib.request
import zipfile

CC = "https://data.commoncrawl.org/"
PREFIX = "crawl-data/CC-MAIN-2026-47/"
FIRST = PREFIX + ("segments/1793958855894.80/wet/"
                  "CC-MAIN-20261117034338-20261117064338-00739.warc.wet.gz")
SCIFACT = "https://public.ukp.informatik.tu-darmstadt.de/thakur/BEIR/datasets/scifact.zip"
XQUAD = ("https://raw.githubusercontent.com/google-deepmind/xquad/"
         "7d30520c717524000f0d9d2f9c10a069acd9d285/xquad.ar.json")
WORDS = re.compile(r"[^\W_]+")
EXCLUDE = set("""or and not near to title body record bench example https
a an are as at be by for from has have how in is it of on our that the this
was were what when where who which why will with your
عن في هو هي من إلى أو و ما هذا هذه متى كان كانت هل على التي الذي""".split())
MAX_BODY = 1536


def download(url):
    """Back off on transient failures. Do not substitute a different corpus."""
    for attempt in range(5):
        request = urllib.request.Request(url, headers={
            "User-Agent": "SIFT-Corpus/1.0", "Accept-Encoding": "identity"})
        delay = 10 * (2 ** attempt)
        try:
            return urllib.request.urlopen(request, timeout=120)
        except urllib.error.HTTPError as error:
            error.close()
            if error.code not in (429, 500, 502, 503, 504) or attempt == 4:
                raise
            retry = error.headers.get("Retry-After")
            if retry:
                seconds = int(retry) if retry.isdigit() else parsedate_to_datetime(retry).timestamp() - time.time()
                delay = max(delay, seconds)
                if delay > 300:
                    raise
        except (OSError, http.client.HTTPException):
            if attempt == 4:
                raise
        print(f"Temporary download failure, retrying in {delay:.0f}s", file=sys.stderr, flush=True)
        time.sleep(delay)


def small(url, cap=32 << 20):
    with download(url) as stream:
        data = stream.read(cap + 1)
        if len(data) > cap:
            raise ValueError("dataset exceeds size limit")
        return data


def normalize(text):
    return WORDS.findall(unicodedata.normalize("NFC", text).lower())


def passage(text):
    """Keep a prefix ending at a whole word, capped in bytes after normalization."""
    used = 0
    words = []
    for word in normalize(text[:8192]):
        cost = len(word.encode()) + bool(words)
        if used + cost > MAX_BODY:
            break
        used += cost
        words.append(word)
    return " ".join(words)


def keywords(text):
    return list(dict.fromkeys(w for w in normalize(text)
                              if w not in EXCLUDE and len(w) < 40 and not w.isdecimal()))[:8]


def wet_objects():
    yield FIRST
    with download(CC + PREFIX + "wet.paths.gz") as source, gzip.GzipFile(fileobj=source) as paths:
        for raw in paths:
            key = raw.decode("ascii").strip()
            if not re.fullmatch(re.escape(PREFIX) + r"segments/[\d.]+/wet/CC-MAIN-[\d-]+\.warc\.wet\.gz", key):
                raise ValueError("unexpected Common Crawl object path")
            if key != FIRST:
                yield key


def wet_records(stream):
    """Parse concatenated WET members by byte count, never by splitting on WARC text."""
    while first := stream.readline(32):
        if first.rstrip(b"\r\n") not in (b"WARC/1.0", b"WARC/1.1"):
            raise ValueError("invalid WET boundary")
        headers = {}
        for _ in range(128):
            line = stream.readline(16385)
            if not line or len(line) > 16384:
                raise EOFError("missing or oversized WET header")
            if line in (b"\n", b"\r\n"):
                break
            key, sep, value = line.partition(b":")
            if not sep or key.lower() == b"content-length" and key.lower() in headers:
                raise ValueError("invalid WET header")
            headers[key.lower()] = value.strip()
        else:
            raise ValueError("too many WET headers")
        size = headers.get(b"content-length", b"")
        if not size.isdigit() or int(size) > 64 << 20:
            raise ValueError("invalid WET length")
        remaining = int(size)
        lang = headers.get(b"warc-identified-content-language", b"").split(b",", 1)[0].lower()
        url = headers.get(b"warc-target-uri", b"").split(b"#", 1)[0]
        keep = (headers.get(b"warc-type") == b"conversion" and lang in (b"eng", b"en")
                and url.startswith((b"https://", b"http://")))
        block = stream.read(min(remaining, 32768)) if keep else b""
        remaining -= len(block)
        while remaining:
            chunk = stream.read(min(remaining, 65536))
            if not chunk:
                raise EOFError("short WET payload")
            remaining -= len(chunk)
        if stream.read(4) != b"\r\n\r\n":
            raise EOFError("missing WET terminator")
        if keep:
            yield url, block.decode("utf-8", "ignore")


def web_rows(key):
    # A failed transfer may be replayed from the beginning. Skip only complete
    # records already delivered to the caller. No WET checkpoint on disk.
    seen = 0
    for attempt in range(3):
        try:
            with download(CC + key) as source, gzip.GzipFile(fileobj=source) as stream:
                for index, row in enumerate(wet_records(stream)):
                    if index < seen:
                        continue
                    seen += 1
                    yield row
            return
        except urllib.error.HTTPError:
            raise
        except (OSError, EOFError, http.client.HTTPException):
            if attempt == 2:
                raise
            time.sleep(15 * (2 ** attempt))


class Fixture:
    def __init__(self, file):
        self.file = file
        self.count = 0
        self.sha = hashlib.sha256()
        self.queries = []
        self.body_bytes = 0

    def emit(self, body):
        if not body or len(body.encode()) > MAX_BODY:
            raise ValueError("invalid body size")
        self.count += 1
        self.body_bytes += len(body.encode())
        line = f"{self.count}\thttps://bench.example/{self.count}\trecord\t{body}\n".encode()
        self.file.write(line)
        self.sha.update(line)
        return self.count


def web(out, limit, scratch):
    sources = []
    query_pool = {}
    # At large scales limit RAM to a SQLite page cache. This disposable
    # dedup table contains 128-bit hashes only and is outside measured stores.
    temporary = ":memory:" if limit <= 1_000_000 else str(scratch / "seen.db")
    with closing(sqlite3.connect(temporary)) as db:
        db.executescript("""
            PRAGMA journal_mode=OFF;
            PRAGMA synchronous=OFF;
            PRAGMA cache_size=-65536;
            CREATE TABLE seen(uri BLOB PRIMARY KEY, body BLOB UNIQUE) WITHOUT ROWID;
        """)
        for key in wet_objects():
            sources.append(key)
            print(f"WET {len(sources)} at {out.count} pages", file=sys.stderr, flush=True)
            with closing(web_rows(key)) as rows:
                for url, text in rows:
                    body = passage(text)
                    if len(body) < 160 or body.count(" ") < 24:
                        continue
                    pair = (hashlib.blake2b(url, digest_size=16).digest(),
                            hashlib.blake2b(body.encode(), digest_size=16).digest())
                    if db.execute("INSERT OR IGNORE INTO seen VALUES(?,?)", pair).rowcount != 1:
                        continue
                    doc = out.emit(body)
                    # Keep a deterministic sample spread across the full input.
                    # Sampling only retained words guarantees a lexical hit.
                    if doc <= 240 or doc % max(1, limit // 1500) == 0:
                        words = [w for w in keywords(body) if w.isascii() and w.isalpha() and len(w) >= 3]
                        size = (1, 1, 2, 2, 3, 3, 4, 5)[doc % 8]
                        if len(words) >= size:
                            query_pool.setdefault(tuple(words[:size]), pair[1].hex())
                    if doc == limit:
                        break
            if out.count == limit:
                break
        if out.count != limit:
            raise RuntimeError(f"exhausted WET manifest after {out.count} usable pages")
    out.queries = [{"words": list(words)}
                   for words in sorted(query_pool, key=query_pool.get)[:240]]
    return {
        "attribution": "Common Crawl November 2026, CC-MAIN-2026-47",
        "license": "https://commoncrawl.org/terms-of-use (source publishers retain rights)",
        "source": CC + PREFIX + "wet.paths.gz", "objects": sources,
        "selection": "Pinned WET object, then manifest order. First language eng/en. "
                     "Unique source URI without fragment and unique normalized prefix. "
                     "At least 160 characters and 25 words. Web order and prefix biased.",
        "query_policy": "1-5 content words from indexed prefixes, selected by body hash. "
                        "Known-hit throughput probes, no judgments or query logs.",
    }


def scifact(out, limit):
    raw = small(SCIFACT)
    if hashlib.md5(raw, usedforsecurity=False).hexdigest() != "5f7d1de60b170fc8027bb7898e2efca1":
        raise ValueError("unexpected BEIR SciFact archive checksum")
    ids, unique = {}, {}
    qrels = defaultdict(dict)
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        with archive.open("scifact/corpus.jsonl") as rows:
            for row in rows:
                data = json.loads(row)
                body = passage(data["title"] + " " + data["text"])
                if body not in unique:
                    if out.count >= limit:
                        continue
                    unique[body] = out.emit(body)
                ids[str(data["_id"])] = unique[body]
        with archive.open("scifact/qrels/test.tsv") as rows:
            reader = csv.reader(io.TextIOWrapper(rows, encoding="utf-8"), delimiter="\t")
            next(reader)
            for qid, doc, score in reader:
                if doc in ids and int(score) > 0:
                    qrels[qid][str(ids[doc])] = int(score)
        with archive.open("scifact/queries.jsonl") as rows:
            for row in rows:
                data = json.loads(row)
                labels = qrels.get(str(data["_id"]))
                if labels:
                    out.queries.append({"words": keywords(data["text"]), "relevant": labels})
    if limit >= 5183 and (len(ids) != 5183 or len(out.queries) != 300):
        raise ValueError("unexpected SciFact test dimensions")
    return {
        "source": SCIFACT, "source_sha256": hashlib.sha256(raw).hexdigest(),
        "attribution": "BEIR SciFact, Wadden et al. (2020), Thakur et al. (2021)",
        "license": "Claims CC BY 4.0, abstracts ODC-By 1.0. https://github.com/allenai/scifact/blob/master/LICENSE.md",
        "selection": "Corpus order. Title prepended to abstract. Equal normalized prefixes share IDs.",
        "query_policy": "Official BEIR test qrels projected onto available document IDs. "
                        "Clipped text and shortened questions make this an adapted evaluation.",
    }


def arabic(out, limit):
    raw = small(XQUAD)
    git_blob = b"blob " + str(len(raw)).encode() + b"\0" + raw
    if hashlib.sha1(git_blob, usedforsecurity=False).hexdigest() != "068917b57858131f2fea1bb3e49bee6251f19f8d":
        raise ValueError("unexpected XQuAD Arabic source")
    passages = [p for topic in json.loads(raw)["data"] for p in topic["paragraphs"]]
    if len(passages) != 240:
        raise ValueError("unexpected XQuAD dimensions")
    ids = {}
    for p in passages[:limit]:
        body = passage(p["context"])
        if body in ids:
            continue
        doc = ids[body] = out.emit(body)
        for qa in sorted(p["qas"], key=lambda q: hashlib.sha256(q["id"].encode()).digest()):
            words = keywords(qa["question"])
            if words and qa["answers"]:
                out.queries.append({"words": words, "relevant": {str(doc): 1}})
                break
    return {
        "source": XQUAD, "source_sha256": hashlib.sha256(raw).hexdigest(),
        "attribution": "XQuAD Arabic, Artetxe et al. (2020), derived from SQuAD v1.1",
        "license": "CC BY-SA 4.0 https://creativecommons.org/licenses/by-sa/4.0/",
        "selection": "Professionally translated Wikipedia paragraphs in XQuAD order.",
        "query_policy": "One question per paragraph by SHA-256 of question ID. "
                        "Its annotated parent paragraph is the sole positive. Other passages "
                        "are distractors. Adapted QA retrieval, not exhaustive relevance judgments.",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dataset", choices=("web", "scifact", "arabic"))
    parser.add_argument("dest", type=Path)
    parser.add_argument("--limit", type=int, help="web default 100000, labeled default all")
    args = parser.parse_args()
    limit = args.limit if args.limit is not None else (100000 if args.dataset == "web" else 100000000)
    if not 1 <= limit <= 100000000:
        parser.error("limit must be between 1 and 100,000,000")
    args.dest.mkdir(parents=True, exist_ok=True)
    if any(args.dest.iterdir()):
        parser.error("destination must be empty")
    with tempfile.TemporaryDirectory(dir=args.dest) as folder:
        scratch = Path(folder)
        with (scratch / "docs.tsv").open("wb") as docs:
            out = Fixture(docs)
            if args.dataset == "web":
                metadata = web(out, limit, scratch)
            elif args.dataset == "scifact":
                metadata = scifact(out, limit)
            else:
                metadata = arabic(out, limit)
        if not out.queries or any(not q["words"] for q in out.queries):
            raise ValueError("no usable queries, increase the document limit")
        queries = (json.dumps(out.queries, ensure_ascii=False, separators=(",", ":")) + "\n").encode()
        (scratch / "queries.json").write_bytes(queries)
        metadata.update(dataset=args.dataset, documents=out.count, queries=len(out.queries),
                        docs_sha256=out.sha.hexdigest(), queries_sha256=hashlib.sha256(queries).hexdigest(),
                        body_bytes=out.body_bytes, max_body_bytes=MAX_BODY,
                        normalization="NFC, lowercase, alphanumeric tokens, ASCII spaces. "
                                      "First whole-word prefix up to 1536 UTF-8 bytes. "
                                      "Queries keep up to eight distinct terms after filtering.")
        (scratch / "meta.json").write_text(json.dumps(metadata, indent=2, ensure_ascii=False) + "\n",
                                           encoding="utf-8", newline="\n")
        for name in ("docs.tsv", "queries.json", "meta.json"):
            (scratch / name).replace(args.dest / name)
    print(json.dumps({key: metadata[key] for key in ("dataset", "documents", "queries", "docs_sha256")}))


if __name__ == "__main__":
    main()

