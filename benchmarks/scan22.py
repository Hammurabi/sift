"""Check all matching URLs against an independent scan of generated token sequences.

No positional control, index-derived labels, or sampling the top ten. The
entire collection fits under the result cap. Exercise the real HTTP parser.
"""
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
import json
from pathlib import Path
import random
import runpy
import subprocess
import sys
import tempfile

RUNTIME = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tests" / "runtime.py"))
SEED = 220109
WORDS = "a a a a a fox fox sun moon grass field cafe crème river lake جامعة بغداد 星 海".split()
WORDS = ["creme" if x == "crème" else x for x in WORDS]
DISPLAY = {"cafe": "CAFÉ", "creme": "crème", "sun": "Sun"}
LAYOUT = (" ", " ", " ", "—", " / ", ", ", "\n")


def sample(shared):
    rng = random.Random(SEED)

    def format_text(words):
        return "".join((rng.choice(LAYOUT) if i else "") + DISPLAY.get(w,w) for i,w in enumerate(words))

    docs, source = {}, {}
    motif = rng.choices(WORDS,k=36)
    for i in range(90):
        body = rng.choices(WORDS, k=70) + motif + rng.choices(WORDS, k=90) + [f"last{i}"]
        if shared:
            body.extend([f"boiler{n}" for n in range(32)] * 12)
        if i == 0:
            body += ["a"] * 1023 + ["b"]
        if i % 4 == 1:
            body += ["zz"] + ["a"] * 64 + ["yy"]
        title = [f"first{i}"] + rng.choices(WORDS, k=8)
        route = ["https", "source", "test", "page", str(i), f"link{i}"]
        url = f"https://source.test/page/{i}/link{i}"
        docs[url] = (body, title, route)
        source[url] = dict(url=url, text=format_text(body), title=" ".join(title),
                           timestamp=1700000000+i, quality=.8, lang="en")
    queries = {}
    padded = {url: tuple(" " + " ".join(field) + " " for field in fields) for url,fields in docs.items()}

    def add(words, field=None):
        value = " ".join(words)
        q = {None:"",1:"intitle:",2:"inurl:"}[field] + '"' + value + '"'
        if len(q.encode("utf8")) <= 2048 and q not in queries:
            token = " " + value + " "
            queries[q] = sorted(url for url,fields in padded.items() if
                                (any(token in f for f in fields) if field is None else token in fields[field]))

    add(["a"]*1023)
    add(["a"]*1022+["b"])
    add(["a"]*1022+["c"])
    add(["zz","yy"])
    for i, (body, title, route) in enumerate(docs.values()):
        add([body[-1],title[0]])
        add([title[-1],route[0]])
        add(route[-3:],2)
        add(title[:4],1)
    values = list(docs.values())
    while len(queries) < 5000:
        body, title, _ = rng.choice(values)
        field = 1 if rng.randrange(8)==0 else None
        text = body if field is None else title
        k = min(rng.choice((2,3,4,5,8,12,16,31,32,33,63,64,65,84,110)),len(text))
        start = rng.randrange(len(text)-k+1)
        words = text[start:start+k]
        if rng.randrange(3)==0:
            words[rng.randrange(k)] = rng.choice(WORDS)
        add(words,field)
    return list(source.values()), queries


def main(binary, root, shared):
    documents, queries = sample(shared)
    base = [binary, "--dir", root/"db", "--ram-mib", "512"]
    for i in range(0,len(documents),30):
        data = "".join(json.dumps(doc) + "\n" for doc in documents[i:i+30])
        row = json.loads(subprocess.check_output([*base, "--balanced", "--snapshot-swap",
            "--exact-phrases", "import", "-"], input=data.encode(), env=RUNTIME["ENV"], timeout=30))
        if row["indexed"] != 30:
            raise RuntimeError(row)
        RUNTIME["call"](base, "atlas", "refresh")
    with RUNTIME["server"](base, "serve", "--query-cache-mib", "0") as get:
        ready = RUNTIME["wait_until"](get, lambda r: (r.get("atlas_reader") or {}).get("documents")
                                      == len(documents), "published generation")["atlas_reader"]

        if shared and not ready["grammar_segments"]:
            raise RuntimeError("no shared rules selected")

        def check(q):
            page = get("/api/search", post=dict(q=q, lexical=True, limit=100))
            if page.get("partial") or not page.get("phrase_exact") or page.get("cached") is not False:
                raise RuntimeError(("unsupported query", q))
            actual = sorted(r["url"] for r in page["results"])
            expected = queries[q]
            if actual != expected:
                raise RuntimeError((q, actual[:5], expected[:5], len(actual),len(expected)))
            return len(actual)
        with ThreadPoolExecutor(max_workers=3) as pool:
            counts = list(pool.map(check, queries))
    return dict(binary_sha256=sha256(binary.read_bytes()).hexdigest(), seed=SEED, pages=len(documents),
                query_digest=sha256(json.dumps(queries,sort_keys=True).encode()).hexdigest(),
                verified=len(queries), nonempty=sum(bool(n) for n in counts), hits=sum(counts),
                max_words=max(len(q.split()) for q in queries), grammar_ranges=ready["grammar_segments"],
                max_bytes=max(len(q.encode()) for q in queries), mismatches=0)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as work:
        binary = Path(sys.argv[1]).resolve(strict=True)
        print(json.dumps(dict(direct=main(binary, Path(work)/"direct", False),
                              shared=main(binary, Path(work)/"shared", True))))
