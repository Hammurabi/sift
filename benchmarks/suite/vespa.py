"""Single-node Vespa. Pull the release first with bash benchmarks/suite/vespa.sh.

The adapter uses only the local Docker CLI and HTTP on loopback. Deployment
is through Vespa's ZIP Deploy API, without a separate CLI or model download.
https://docs.vespa.ai/en/reference/api/deploy-v2.html
https://docs.vespa.ai/en/reference/operations/self-managed/tools.html
"""
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection, HTTPException
from io import BytesIO
from itertools import islice
from uuid import uuid4
import json
import platform
import subprocess
import threading
import time
import zipfile

# Docker Hub's release-specific Linux manifests, resolved for Vespa 8.733.3.
DIGESTS = {
    "x86_64": "a4777b21fc3100a295e8be504605ce3085b65dcd58f49ac72360e5e4b11a621c",
    "aarch64": "b24788181ac0f8a18cfb2f37d49674d30dc7dbb59a2abb95ad8c068cacdec37c",
}
ARCH = {"amd64": "x86_64", "arm64": "aarch64"}.get(platform.machine().lower(),
                                                   platform.machine().lower())
IMAGE = "vespaengine/vespa@sha256:" + DIGESTS[ARCH]
HOST = "127.0.0.1"
SERVICES = """<services version="1.0">
  <container id="query" version="1.0">
    <search/>
    <document-api/>
    <document-processing/>
    <nodes><node hostalias="single"/></nodes>
  </container>
  <content id="pages" version="1.0">
    <redundancy>1</redundancy>
    <documents><document type="page" mode="index"/></documents>
    <nodes><node distribution-key="0" hostalias="single"/></nodes>
  </content>
</services>"""
HOSTS = '<hosts><host name="vespa-container"><alias>single</alias></host></hosts>'


SCHEMA = """schema page {
    document page {
        field externalid type long { indexing: summary }
        field address type string { indexing: summary }
        field heading type string { indexing: summary }
        field body type string {
            indexing: index | summary
            index: enable-bm25
            stemming: none
            normalizing: none
        }
    }
    fieldset default { fields: body }
    rank-profile lexical {
        first-phase { expression: bm25(body) }
    }
}"""
DOC = "/document/v1/suite/page/docid/"


def package():
    out = BytesIO()
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as app:
        app.writestr("hosts.xml", HOSTS)
        app.writestr("services.xml", SERVICES)
        app.writestr("schemas/page.sd", SCHEMA)
    return out.getvalue()


def docker(*args, timeout=90):
    return subprocess.run(["docker", *args], check=True, timeout=timeout,
                          stdout=subprocess.PIPE, text=True).stdout.strip()


def request(conn, method, path, data=None):
    if isinstance(data, bytes):
        mime = "application/zip"
    else:
        mime = "application/json"
        if data is not None:
            data = json.dumps(data, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    conn.request(method, path, data, {"Content-Type": mime})
    response = conn.getresponse()
    raw = response.read()
    if not 200 <= response.status < 300:
        raise RuntimeError(f"Vespa {method} {path} HTTP {response.status}: {raw[:800]!r}")
    return json.loads(raw)


def wait_for(check, timeout=300):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            if check():
                return
        except (OSError, HTTPException, RuntimeError) as exc:
            last = exc
        time.sleep(1)
    raise TimeoutError(f"Vespa readiness timeout after {timeout}s: {last}") from last


class Engine:
    version = "8.733.3"
    notes = ("Single-node Vespa, no replicas, indexed body only. BM25, grammar:any, "
             "native tokenization, no stemming or normalization. Eight feed workers, "
             "synchronous Proton flush. Logical lengths under var/db/vespa including "
             "document summaries and transaction logs, excluding deployment files. "
             "Index subtotal is Proton's ready index directory. Restart retains OS caches.")

    def __init__(self, root, cpu):
        self.container = "sift-vespa-" + uuid4().hex
        self._local = threading.local()
        self._count = 0
        # Anonymous volume outlives stop/start. Removed with its own container
        # after metrics and retrieval checks, never shared across datasets.
        docker("run", "--detach", "--pull=never", "--name", self.container,
               "--hostname", "vespa-container", "--memory=6g", "--cpuset-cpus", str(cpu),
               "--publish", HOST + "::19071", "--publish", HOST + "::8080",
               "--volume", "/opt/vespa/var", IMAGE)
        try:
            self._start(deploy=True)
        except BaseException:
            self.close()
            raise

    def _port(self, port):
        address = docker("port", self.container, f"{port}/tcp")
        host, number = address.rsplit(":", 1)
        if host != HOST:
            raise RuntimeError(f"Unexpected Docker binding {address!r}")
        return int(number)

    def _start(self, deploy=False):
        control_port = self._port(19071)

        def healthy():
            conn = HTTPConnection(HOST, control_port, timeout=4)
            try:
                result = request(conn, "GET", "/state/v1/health")
                return result.get("status", {}).get("code") == "up"
            finally:
                conn.close()

        wait_for(healthy)
        if deploy:
            conn = HTTPConnection(HOST, control_port, timeout=180)
            try:
                request(conn, "POST", "/application/v2/tenant/default/prepareandactivate",
                        package())
            finally:
                conn.close()
        self._data_port = self._port(8080)
        wait_for(lambda: self.count() == self._count)

    def _send(self, method, path, data=None):
        # http.client connections are single-threaded. One persistent socket
        # per feed/query worker keeps concurrent read and append independent.
        conn = getattr(self._local, "conn", None)
        if conn is None:
            conn = self._local.conn = HTTPConnection(HOST, self._data_port, timeout=65)
        try:
            return request(conn, method, path, data)
        except (OSError, HTTPException):
            conn.close()
            # Idle connections can expire during an unrelated timed phase.
            # Repeat a read once, never retry a potentially committed write.
            if method == "GET" or path == "/search/":
                return request(conn, method, path, data)
            raise

    def _put(self, row):
        serial, url, title, body = row.rstrip("\n").split("\t")
        fields = dict(externalid=int(serial), address=url, heading=title, body=body)
        self._send("POST", DOC + str(fields["externalid"]), {"fields": fields})
        return fields["externalid"]

    def build(self, path):
        self.append(path)

    def append(self, path):
        with path.open(encoding="utf-8") as rows, ThreadPoolExecutor(8) as workers:
            while chunk := list(islice(rows, 512)):
                for serial in workers.map(self._put, chunk):
                    if serial != self._count + 1:
                        raise ValueError("expected contiguous 1-based document IDs")
                    self._count = serial
        wait_for(lambda: self.count() == self._count)
        docker("exec", self.container, "/opt/vespa/bin/vespa-proton-cmd",
               "--local", "triggerFlush", timeout=300)

    def _search(self, yql, hits, **params):
        result = self._send("POST", "/search/",
                            dict(yql=yql, hits=hits, timeout="30s", **params))
        root = result["root"]
        if root.get("errors") or root.get("coverage", {}).get("coverage", 100) < 100:
            raise RuntimeError(f"Incomplete Vespa query: {root.get('errors', root.get('coverage'))}")
        return root

    def count(self):
        root = self._search("select * from page where true", 0)
        return int(root["fields"]["totalCount"])

    def query(self, words, k):
        # grammar:any uses exact OR matching instead of the default weakAnd.
        if not words:
            return []
        root = self._search('select externalid from page where ({grammar:"any"}userInput(@terms))',
                            k, terms=" ".join(words), ranking="lexical")
        return [int(hit["fields"]["externalid"]) for hit in root.get("children", [])]

    def get(self, id):
        fields = self._send("GET", DOC + str(int(id)))["fields"]
        if int(fields["externalid"]) != id:
            raise RuntimeError("Vespa external ID mismatch")
        return fields["address"], fields["heading"], fields["body"]

    def storage(self):
        # Keep sparse file lengths, exclude directory allocation, binaries,
        # deployment packages, application logs and config-server state.
        sizes = docker("exec", self.container, "find", "/opt/vespa/var/db/vespa",
                       "-ignore_readdir_race", "-type", "f", "-printf", "%s %P\\n")
        total = index = 0
        for row in sizes.splitlines():
            length, relative = row.split(" ", 1)
            if relative.partition("/")[0] in {"filedistribution", "config_server", "configserver"}:
                continue
            total += int(length)
            # https://docs.vespa.ai/en/content/proton.html#disk-index
            if "/documents/page/0.ready/index/" in relative:
                index += int(length)
        if total <= 0:
            raise RuntimeError("Vespa reported an empty data directory")
        return {"total_bytes": total, "index_bytes": index or None}

    def cold_restart(self):
        self._disconnect()
        docker("restart", "--time", "60", self.container, timeout=150)
        self._start()

    def _disconnect(self):
        conn = getattr(self._local, "conn", None)
        if conn is not None:
            conn.close()
        self._local = threading.local()

    def close(self):
        self._disconnect()
        if self.container:
            docker("rm", "-fv", self.container)
            self.container = None


if __name__ == "__main__":
    print(IMAGE)
