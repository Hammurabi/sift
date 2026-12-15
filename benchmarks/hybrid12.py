"""Stream one WET object into a packed hybrid index using a loopback E5 encoder."""
import argparse
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shlex
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
import time

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent/"tools"))
from crosslingual import encoder, embed
sys.path.append(str(HERE))
from discovery import stream, ENV, compare
from validation11 import overlap, rankings


def replay(binary, path):
    revision = "761b726dd34fb83930e26aab4e9ac3899aa1fa78"
    options = argparse.Namespace(repo="Xenova/multilingual-e5-small", revision=revision,
                                 graph="onnx/model_quantized.onnx")
    tok, session, info = encoder(options)
    tok.enable_truncation(max_length=64)
    print("Verified", info["model_sha256"], flush=True)
    count = 0

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        disable_nagle_algorithm = True

        def log_message(self, *args):
            pass

        def do_POST(self):
            nonlocal count
            size = int(self.headers.get("Content-Length", 0))
            if not 0 < size <= 65536 or self.path != "/embed":
                self.send_error(400)
                return
            text = json.loads(self.rfile.read(size))["input"]
            v = embed(tok, session, ["passage: "+text])[0]
            payload = json.dumps({"data":[{"embedding":v.tolist()}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            count += 1
            if count % 2000 == 0:
                print("Encoded", count, flush=True)

    flags = ("--impact", "--target-page-bytes", "512", "--staged")
    env = ENV | dict(SIFT_EMBED_MODEL="e5-small-64tokens", SIFT_EMBED_DIM="512",
                     SIFT_VECTOR_INDEX="packed", SIFT_FUSION="adaptive")
    def cli(*cmd):
        return json.loads(subprocess.check_output([binary, "--dir", path, *cmd], env=env))

    reference = path.parent / "full"

    def full(*cmd):
        return json.loads(subprocess.check_output([binary, "--dir", reference, *cmd], env=ENV))

    started = time.monotonic()
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        worker = Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            endpoint = "http://127.0.0.1:" + str(server.server_port) + "/embed"
            # Scope the encoder to the candidate. Both importers receive identical
            # compressed bytes from one stream and neither saves an archive.
            launcher = path.parent / "hybrid"
            cmd = ["env", "SIFT_EMBED_URL="+endpoint,
                   *(k+"="+v for k,v in env.items() if k.startswith("SIFT_")), str(binary)]
            launcher.write_text('#!/bin/sh\nexec ' + shlex.join(cmd) + ' "$@"\n')
            launcher.chmod(0o700)
            report, control = stream([launcher, binary], [path, reference], 50000, ENV,
                                     import_options=[flags, ("--staged",)])
        finally:
            server.shutdown()
            worker.join()
    cli("pack")
    full("pack")
    elapsed = time.monotonic()-started
    if control["stop"] != "complete" or full("check")["integrity"] != "ok":
        raise ValueError("invalid reference")
    baseline = compare["inspect"](reference, full("stats"))
    if report["stop"] != "complete" or cli("check")["integrity"] != "ok":
        raise ValueError("invalid store")
    stats = cli("stats")
    result = compare["inspect"](path, stats)
    if any(baseline[k] != result[k] for k in ("documents", "docs_sha256")):
        raise ValueError("mismatched populations")
    if stats["vectors"] != result["documents"] or list(path.parent.rglob("*.wet*")):
        raise ValueError("incomplete vector coverage or retained archive")
    with closing(sqlite3.connect((path/"sift.sqlite3").as_uri()+"?mode=ro",uri=True)) as db:
        sizes = dict(db.execute("SELECT d.name,sum(d.pgsize) FROM dbstat d JOIN sqlite_schema s "
                                "ON d.name=s.name WHERE s.tbl_name GLOB 'vector_*' GROUP BY d.name"))
        payload, = db.execute("SELECT sum(length(code)) FROM vector_codes").fetchone()
    if payload != 64*result["documents"]:
        raise ValueError("incorrect code width")
    expected = rankings(full)
    sparse = rankings(cli)
    hits, semantic, hybrid = [], [], []
    for q in compare["QUERIES"]["wet"]:
        query = embed(tok, session, ["query: "+q])[0]
        reply = cli("search", q, "--vector", json.dumps(query.tolist()))
        urls = [hit["url"] for hit in reply["results"]]
        if len(urls) > 10 or len(urls) != len(set(urls)) or not reply["semantic"]:
            raise ValueError("invalid hybrid response")
        hybrid.append(urls)
        hits.append(len(urls))
        semantic.append(reply["semantic"])
    result.update(encoder=info, tokens=64, calls=count, fanout_seconds=elapsed, vector_bytes=sizes,
                  queries=compare["QUERIES"]["wet"], full_bytes=baseline["used_bytes"],
                  lexical_vs_full=overlap(expected["lexical"], sparse["lexical"]),
                  strict_vs_full=overlap(expected["strict"], sparse["strict"]),
                  hybrid_vs_full=overlap(expected["lexical"], hybrid),
                  vectors=stats["vectors"], vector_index=stats["vector_index"], payload_bytes=payload,
                  settings=flags, hits=hits, semantic=semantic, archive=report["sources"][0])
    print("HYBRID12", json.dumps(result, separators=(",",":"), allow_nan=False))


if __name__ == "__main__":
    with TemporaryDirectory() as root:
        replay(Path(sys.argv[1]).resolve(strict=True), Path(root)/"store")
