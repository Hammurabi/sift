"""Evaluate ranked SIFT results with graded relevance labels, locally or from a saved run."""
import argparse
from http.client import HTTPConnection
import json
import math
from pathlib import Path
import statistics
import time


def read_rows(path):
    rows = {}
    for line_no, line in enumerate(path.read_text("utf-8").splitlines(), 1):
        if not line.strip():
            continue
        row = json.loads(line)
        q = row["q"]
        if not isinstance(q, str) or not q.strip() or q in rows:
            raise ValueError(f"{path}:{line_no} invalid or duplicate query")
        rows[q] = row
    if not rows:
        raise ValueError(f"{path} is empty")
    return rows


def score(judgments, urls, k):
    if not isinstance(judgments, dict) or not all(
        type(g) is int and 0 <= g <= 3 for g in judgments.values()
    ):
        raise ValueError("grades must be integers in 0..3")
    if not isinstance(urls, list) or any(not isinstance(u, str) for u in urls):
        raise ValueError("expected a ranked URL list")
    positives = sum(g > 0 for g in judgments.values())
    if not positives:
        raise ValueError("each query requires at least one positive judgment")

    def dcg(grades):
        return sum((2**g - 1) / math.log2(i + 2) for i, g in enumerate(grades))

    grades, seen = [], set()
    for url in urls[:k]:
        grades.append(0 if url in seen else judgments.get(url, 0))
        seen.add(url)
    ideal = sorted(judgments.values(), reverse=True)[:k]
    found = sum(g > 0 for g in grades)
    return {
        "ndcg": dcg(grades) / dcg(ideal),
        "rr": next((1 / rank for rank, g in enumerate(grades, 1) if g > 0), 0),
        "precision": found / k,
        "recall": found / positives,
        "unjudged": sum(u not in judgments for u in urls[:k]),
        "returned": len(grades),
    }


def search(port, query, k, lexical):
    conn = HTTPConnection("127.0.0.1", port, timeout=65)
    body = json.dumps({"q": query, "limit": k, "lexical": lexical})
    start = time.perf_counter()
    try:
        conn.request("POST", "/api/search", body, {
            "Content-Type": "application/json", "Cache-Control": "no-store",
        })
        response = conn.getresponse()
        data = json.load(response)
        elapsed = (time.perf_counter() - start) * 1000
        if response.status != 200:
            raise RuntimeError(f"search failed with HTTP {response.status}")
    finally:
        conn.close()
    return {
        "q": query, "urls": [hit["url"] for hit in data["results"]],
        "warnings": data.get("warnings", []), "ms": elapsed,
        "semantic": bool(data.get("semantic")), "reranked": bool(data.get("reranked")),
    }


def summarize(labels, run, k):
    if labels.keys() != run.keys():
        raise ValueError("query sets in labels and results differ")
    rows = {q: score(j["grades"], run[q]["urls"], k) for q, j in labels.items()}
    result = {"queries": len(rows), "cutoff": k}
    for name in ("ndcg", "rr", "precision", "recall"):
        result["mrr" if name == "rr" else name] = statistics.mean(r[name] for r in rows.values())
    for name in ("unjudged", "returned"):
        result[name] = sum(r[name] for r in rows.values())
    for field in ("warnings", "semantic", "reranked"):
        if all(field in r for r in run.values()):
            result[field + "_queries"] = sum(bool(r[field]) for r in run.values())
    if all("ms" in r for r in run.values()):
        times = sorted(r["ms"] for r in run.values())
        result["median_ms"] = statistics.median(times)
        result["p95_ms"] = times[math.ceil(len(times) * .95) - 1]
    return result, rows


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("labels", type=Path)
    p.add_argument("--k", type=int, default=10)
    p.add_argument("--port", type=int, default=8787)
    p.add_argument("--per-query", action="store_true")
    source = p.add_mutually_exclusive_group()
    source.add_argument("--run", type=Path, help="offline JSONL rows with q and urls")
    source.add_argument("--lexical", action="store_true", help="disable neural services")
    p.add_argument("--save", type=Path, help="save live results to a new JSONL file")
    cfg = p.parse_args()
    if not 1 <= cfg.k <= 100 or not 1 <= cfg.port <= 65535 or (cfg.run and cfg.save):
        p.error("use 1..100 for --k, a valid port, and --save only with live search")
    labels = read_rows(cfg.labels)
    run = read_rows(cfg.run) if cfg.run else {
        q: search(cfg.port, q, cfg.k, cfg.lexical) for q in labels
    }
    result, rows = summarize(labels, run, cfg.k)
    if cfg.save:
        with cfg.save.open("x", encoding="utf-8") as f:
            for row in run.values():
                print(json.dumps(row), file=f)
    if cfg.per_query:
        result["details"] = rows
    print(json.dumps(result, indent=2, allow_nan=False))


if __name__ == "__main__":
    main()
