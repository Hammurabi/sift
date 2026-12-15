"""Held-out XQuAD retrieval with a multilingual E5 ONNX encoder and the SIFT CLI.

Only the optional fitting split supplies training vectors. No remote code,
model server, raw text or vector arrays are required in the final report.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
from urllib.request import Request, urlopen

import numpy as np
import onnxruntime as ort
import tokenizers

REV = "7d30520c717524000f0d9d2f9c10a069acd9d285"
XQUAD = "https://raw.githubusercontent.com/google-deepmind/xquad/" + REV
REPOS = ("Xenova/multilingual-e5-small", "intfloat/multilingual-e5-small")
GRAPHS = ("onnx/model_quantized.onnx", "onnx/model.onnx")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def fetch(url, limit):
    for attempt in range(3):
        try:
            with urlopen(Request(url, headers={"User-Agent":"SIFT-evaluation/0.12"}), timeout=90) as stream:
                if not stream.url.startswith("https://"):
                    raise ValueError("invalid redirect")
                data = stream.read(limit + 1)
                if not data or len(data) > limit:
                    raise ValueError("empty or oversized response")
                return data
        except OSError:
            if attempt == 2:
                raise
            time.sleep(2**attempt)


def asset(repo, rev, name, entry):
    if name not in ("tokenizer.json", *GRAPHS) or not re.fullmatch("[0-9a-f]{40}", rev):
        raise ValueError("invalid model path")
    data = fetch(f"https://huggingface.co/{repo}/resolve/{rev}/{name}", 600 << 20)
    digest = sha(data)
    lfs = entry.get("lfs") or {}
    if lfs:
        if digest != lfs["sha256"]:
            raise ValueError("unexpected LFS checksum")
    else:
        blob = b"blob " + str(len(data)).encode() + b"\0" + data
        if hashlib.sha1(blob, usedforsecurity=False).hexdigest() != entry["blobId"]:
            raise ValueError("unexpected Git checksum")
    return data, digest


def encoder(args):
    errors = []
    for repo in [args.repo] if args.repo else REPOS:
        suffix = "/revision/"+args.revision if args.revision else ""
        try:
            meta = json.loads(fetch(f"https://huggingface.co/api/models/{repo}{suffix}?blobs=true", 4 << 20))
            rev = meta["sha"]
            if args.revision and args.revision != rev:
                raise ValueError("unexpected model revision")
            files = {item["rfilename"]: item for item in meta["siblings"]}
            graph = next(name for name in ([args.graph] if args.graph else GRAPHS) if name in files)
            raw, checksum = asset(repo, rev, "tokenizer.json", files["tokenizer.json"])
            tok = tokenizers.Tokenizer.from_str(raw.decode("utf-8"))
            tok.enable_truncation(max_length=512)
            tok.enable_padding(pad_id=tok.token_to_id("<pad>"), pad_token="<pad>")
            model, model_sha = asset(repo, rev, graph, files[graph])
            config = ort.SessionOptions()
            config.intra_op_num_threads = config.inter_op_num_threads = 1
            session = ort.InferenceSession(model, sess_options=config, providers=["CPUExecutionProvider"])
            names = {x.name for x in session.get_inputs()}
            if not names <= {"input_ids", "attention_mask", "token_type_ids"}:
                raise ValueError("unexpected ONNX inputs")
            return tok, session, dict(repo=repo, revision=rev, graph=graph, tokenizer_sha256=checksum,
                                     model_sha256=model_sha, tokenizers=tokenizers.__version__,
                                     numpy=np.__version__, onnxruntime=ort.__version__)
        except (OSError, StopIteration, KeyError) as exc:
            errors.append((repo, type(exc).__name__, str(exc)[:120]))
    raise RuntimeError(f"Unable to obtain verified ONNX encoder: {errors}")


def embed(tok, session, texts):
    vectors = []
    for start in range(0, len(texts), 8):
        rows = tok.encode_batch(texts[start:start+8])
        ids = np.asarray([row.ids for row in rows], dtype=np.int64)
        mask = np.asarray([row.attention_mask for row in rows], dtype=np.int64)
        inputs = dict(input_ids=ids, attention_mask=mask, token_type_ids=np.zeros_like(ids))
        y = session.run(None, {i.name:inputs[i.name] for i in session.get_inputs()})[0]
        if y.shape != (*ids.shape, 384):
            raise ValueError(f"unexpected E5 hidden state shape {y.shape}")
        pooled = (y * mask[...,None]).sum(axis=1) / mask.sum(axis=1, keepdims=True)
        norm = np.linalg.norm(pooled, axis=1, keepdims=True)
        if not np.all(np.isfinite(norm) & (norm > 0)):
            raise ValueError("bad encoder output")
        # Preserve native dot products. The last 128 coordinates carry no information.
        vectors.append(np.pad(pooled/norm, ((0,0),(0,128))).astype(np.float32))
    return np.concatenate(vectors)


def corpus():
    groups = {}
    hashes = {}
    for lang in ("ar", "en"):
        raw = fetch(f"{XQUAD}/xquad.{lang}.json", 16 << 20)
        hashes[lang] = sha(raw)
        groups[lang] = {}
        for topic in json.loads(raw)["data"]:
            for paragraph in topic["paragraphs"]:
                questions = {x["id"]:x["question"] for x in paragraph["qas"]}
                key = min(questions, key=lambda x:sha(x.encode()))
                if key in groups[lang]:
                    raise ValueError("duplicate question ID")
                groups[lang][key] = (paragraph["context"], questions[key])
    keys = sorted(groups["ar"], key=lambda x:sha(("sift12"+x).encode()))
    if set(keys) != set(groups["en"]) or len(keys)!=240:
        raise ValueError("XQuAD language versions are not aligned")
    return groups, hashes, keys


def cli(binary, directory, env, *args, data=None):
    p = subprocess.run([binary, "--dir", directory, *args], env=env, input=data,
                       capture_output=True, timeout=120)
    if p.returncode:
        raise RuntimeError(f"{args[0]} failed: {p.stderr[:500]!r}")
    return json.loads(p.stdout)


def build(binary, path, env, docs, lang, vectors):
    raw = "".join(json.dumps(dict(url=f"https://bench.example/p{i}", title="record",
             text=doc, tier="full", lang=lang, quality=0.5, timestamp=1790000000,
             embedding=vectors[i].tolist()))+"\n" for i, doc in enumerate(docs))
    result = cli(binary, path, env, "import", "-", "--format", "jsonl", data=raw.encode())
    if result["indexed"] != len(docs):
        raise ValueError("fixture rejected")
    cli(binary, path, env, "pack")
    if cli(binary, path, env, "check")["integrity"] != "ok":
        raise ValueError("index failed verification")
    stats = cli(binary, path, env, "stats")
    if stats["vectors"] != len(docs):
        raise ValueError("vector count mismatch")
    return stats["database_used_bytes"]


def query(binary, path, env, q, vector, target, fallbacks, channel):
    args = ["--lexical"] if vector is None else ["--vector", json.dumps(vector.tolist())]
    reply = cli(binary, path, env, "search", q, "--limit", "100", *args)
    if reply["warnings"]:
        raise ValueError(f"unexpected warnings: {reply['warnings']}")
    # SIFT excludes nonpositive neighbors. Keep every query in the denominator,
    # even if the engine returned an empty list or only lexical matches.
    if vector is not None and not reply["semantic"]:
        fallbacks.setdefault(channel, []).append(target)
    elif env.get("SIFT_FUSION") == "adaptive" and "fusion" not in reply:
        raise ValueError("adaptive fusion did not execute")
    urls = [hit["url"] for hit in reply["results"]]
    url = f"https://bench.example/p{target}"
    return urls.index(url)+1 if url in urls else 0


def metrics(ranks):
    n = len(ranks)
    return dict(n=n, recall1=sum(r==1 for r in ranks)/n,
                recall10=sum(0<r<=10 for r in ranks)/n,
                mrr10=sum(1/r for r in ranks if 0<r<=10)/n,
                ndcg10=sum(1/math.log2(r+1) for r in ranks if 0<r<=10)/n)


def evaluate(args, root):
    groups, hashes, keys = corpus()
    tok, session, encoder_info = encoder(args)
    print("ENCODER12", json.dumps(encoder_info), flush=True)
    # Partition by aligned parent ID before fitting. A held-out paragraph
    # and its translation always stay together.
    split = 140
    test = keys[split:]
    docs, questions, codes, queries = {}, {}, {}, {}
    for lang in ("ar", "en"):
        docs[lang] = [groups[lang][key][0] for key in keys]
        questions[lang] = [" ".join(re.findall(r"[^\W_]+", groups[lang][key][1].lower())) for key in test]
        codes[lang] = embed(tok, session, ["passage: "+doc for doc in docs[lang]])
        queries[lang] = embed(tok, session, ["query: "+q for q in questions[lang]])
    del session
    env = {k:v for k,v in os.environ.items() if not k.startswith("SIFT_")}
    models = dict(sql={}, packed={"SIFT_VECTOR_INDEX":"packed"})
    if args.residual:
        train = root/"train.npy"
        projection = root/"pq.json"
        np.save(train, np.concatenate([codes[lang][:split] for lang in ("ar","en")]))
        subprocess.run([sys.executable, "-I", Path(__file__).with_name("projections.py"),
                        "fit", train, projection, "--bits", "256", "--clusters", "32", "--residual",
                        "--iterations", "4"], check=True, env=env)
        models["residual"] = {"SIFT_VECTOR_INDEX":"packed","SIFT_VECTOR_PROJECTION":str(projection)}
    sizes = {}
    runs = {}
    for destination in ("ar","en"):
        bodies = docs[destination][split:]
        vectors = codes[destination][split:]
        for name, flags in models.items():
            path = root/(destination+name)
            sizes[path.name] = build(args.binary, path, env|flags, bodies, destination, vectors)
        for source in ("ar","en"):
            direction = source+"-"+destination
            rows, fallbacks = [], {}
            for i,(q,x) in enumerate(zip(questions[source], queries[source], strict=True)):
                ids = (-vectors @ x).argsort(kind="stable").tolist()
                row = dict(id=test[i], cosine=ids.index(i)+1)
                def ask(name, text, vec, **extra):
                    channel = name if name != "sql" else ("adaptive" if extra else ("hybrid" if text else "vector"))
                    return query(args.binary, root/(destination+name), env|models[name]|extra, text, vec, i,
                                 fallbacks, channel)
                row["lexical"] = ask("sql", q, None)
                row["lexical_or"] = ask("sql", " OR ".join(q.split()[:24]), None)
                row["vector"] = ask("sql", "", x)
                row["hybrid"] = ask("sql", q, x)
                row["adaptive"] = ask("sql", q, x, SIFT_FUSION="adaptive")
                row["packed"] = ask("packed", q, x, SIFT_FUSION="adaptive")
                if row["packed"] != row["adaptive"]:
                    raise ValueError("packed positive rank differs from SQL on small exact scan")
                if args.residual:
                    row["residual"] = ask("residual", q, x, SIFT_FUSION="adaptive")
                rows.append(row)
            summary = {k:metrics([r[k] for r in rows]) for k in rows[0] if k!="id"}
            print("CROSS12", json.dumps(dict(direction=direction, metrics=summary, no_semantic=fallbacks)), flush=True)
            print("RANKS12", json.dumps([direction,[list(row.values()) for row in rows],
                                         list(rows[0])],separators=(",",":")), flush=True)
            runs[direction] = dict(metrics=summary, ranks=rows, no_semantic=fallbacks)
    info = dict(xquad=XQUAD, sha256=hashes, encoder=encoder_info, live_bytes=sizes,
                documents_per_index=len(test), split=split, version=subprocess.check_output(
                    [args.binary,"--version"],text=True,env=env).strip(),
                attribution="XQuAD, Artetxe et al. (2020), derived from SQuAD v1.1, CC BY-SA 4.0")
    print("METADATA12", json.dumps(info), flush=True)
    return dict(info, runs=runs)


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=Path)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--repo", choices=REPOS)
    p.add_argument("--revision")
    p.add_argument("--graph", choices=GRAPHS)
    p.add_argument("--residual", action="store_true")
    args=p.parse_args()
    if args.revision and (not args.repo or not re.fullmatch("[0-9a-f]{40}",args.revision)):
        p.error("--revision needs --repo and a 40-character Git revision")
    if args.output.exists():
        p.error("choose a new output path")
    args.binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory() as tmp:
        result = evaluate(args, Path(tmp))
    with args.output.open("x",encoding="utf8") as f:
        json.dump(result, f, indent=2, sort_keys=True, allow_nan=False)
        f.write("\n")
