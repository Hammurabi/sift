"""Optional loopback embedding and reranking service for SIFT. See docs/models.md."""
import argparse
import concurrent.futures as futures
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import queue
import re
import threading
import time

EMBED = "/v1/embeddings"
RERANK = "/v1/rerank"
MAX_BODY = 3 * 1024 * 1024  # Includes room for JSON escapes in 100 x 4096 bytes.


class Transformers:
    def __init__(self, cfg, names):
        os.environ.update(HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1",
                          TOKENIZERS_PARALLELISM="false")
        import torch
        from transformers import AutoModel, AutoModelForSequenceClassification, AutoTokenizer

        self.torch, self.cfg, self.models = torch, cfg, {}
        torch.set_num_threads(cfg.threads)
        if cfg.device == "cuda":
            torch.cuda.set_per_process_memory_fraction(cfg.cuda_fraction)
        root = cfg.dir.resolve(strict=True)
        for route, name in names.items():
            if not re.fullmatch(r"[a-zA-Z0-9_-][a-zA-Z0-9_.-]{0,127}", name):
                raise ValueError("use a simple versioned directory name for each model")
            source = (root / name).resolve(strict=True)
            if source.parent != root or not source.is_dir():
                raise ValueError("model must be a directory inside --dir")
            local = dict(local_files_only=True, trust_remote_code=False)
            tokenizer = AutoTokenizer.from_pretrained(source, **local)
            loader = AutoModel if route == EMBED else AutoModelForSequenceClassification
            model, info = loader.from_pretrained(
                source, **local, use_safetensors=True, output_loading_info=True,
                dtype=torch.float16 if cfg.fp16 else torch.float32,
            )
            if info["missing_keys"] or info.get("mismatched_keys"):
                raise ValueError(f"{name} has missing or incompatible model weights")
            if tokenizer.pad_token_id is None:
                raise ValueError(f"{name} has no padding token")
            if route == EMBED and model.config.hidden_size < cfg.dim:
                raise ValueError("encoder is narrower than --dim")
            if route == RERANK and model.config.num_labels not in (1, 2):
                raise ValueError("expected one logit or two classes with positive class 1")
            if cfg.max_length > getattr(model.config, "max_position_embeddings", cfg.max_length):
                raise ValueError(f"reduce --max-length for {name}")
            self.models[route] = (tokenizer, model.eval().to(cfg.device))
            self.infer(route, ["test"] if route == EMBED else [("test", "text")])

    def infer(self, route, rows):
        tokenizer, model = self.models[route]
        torch, cfg = self.torch, self.cfg
        inputs = (rows,) if route == EMBED else tuple(map(list, zip(*rows)))
        batch = tokenizer(*inputs, padding=True, truncation=True, max_length=cfg.max_length,
                          return_tensors="pt").to(cfg.device)
        with torch.inference_mode():
            output = model(**batch)
            if route == EMBED:
                hidden = output.last_hidden_state[:, :, :cfg.dim].float()
                summed = (hidden * batch["attention_mask"].unsqueeze(-1)).sum(1)
                # L2 normalization removes the common denominator of masked mean pooling.
                result = torch.nn.functional.normalize(summed, dim=1)
                if result.shape != (len(rows), cfg.dim) or (result.norm(dim=1) == 0).any():
                    raise ValueError("invalid embedding")
            else:
                logits = output.logits.float()
                result = logits[:, 0].sigmoid() if logits.size(1) == 1 else logits.softmax(1)[:, 1]
            if not torch.isfinite(result).all():
                raise ValueError("nonfinite model output")
            return result.tolist()


class Batcher(threading.Thread):
    """One model call at a time. Group adjacent requests until the batch or deadline fills."""
    def __init__(self, cfg, backend):
        super().__init__(daemon=True)
        self.cfg, self.backend = cfg, backend
        self.pending = queue.Queue(cfg.pending)
        self.start()

    def submit(self, route, rows):
        future = futures.Future()
        self.pending.put_nowait((route, rows, future))
        return future

    def run(self):
        carry = None
        limit = self.cfg.batch_size
        while True:
            route, rows, future = carry or self.pending.get()
            carry = None
            jobs = [(rows, future)]
            count = len(rows)
            until = time.monotonic() + self.cfg.gather_ms / 1000
            while count < limit and time.monotonic() < until:
                try:
                    item = self.pending.get(timeout=max(0, until - time.monotonic()))
                except queue.Empty:
                    break
                if item[0] != route or count + len(item[1]) > limit:
                    carry = item
                    break
                jobs.append(item[1:])
                count += len(item[1])
            live = [(r, f) for r, f in jobs if f.set_running_or_notify_cancel()]
            inputs = [x for r, _ in live for x in r]
            results = []
            try:
                for start in range(0, len(inputs), limit):
                    chunk = inputs[start:start + limit]
                    output = self.backend.infer(route, chunk)
                    if len(output) != len(chunk):
                        raise ValueError("incomplete batch")
                    results.extend(output)
            except Exception:
                for _, future in live:
                    future.set_exception(RuntimeError("inference failed"))
                continue
            offset = 0
            for rows, future in live:
                future.set_result(results[offset:offset + len(rows)])
                offset += len(rows)


def check_text(text, budget):
    if not isinstance(text, str) or len(text.encode("utf-8")) > budget:
        raise ValueError("invalid text")
    return text


def parse_input(route, obj, name, dim):
    if not isinstance(obj, dict) or obj.get("model") != name:
        raise ValueError("unknown model")
    if route == EMBED:
        if obj.get("encoding_format", "float") != "float" or obj.get("dimensions", dim) != dim:
            raise ValueError("invalid embedding shape")
        return [check_text(obj.get("input"), 8192)]
    query = check_text(obj.get("query"), 4096)
    docs = obj.get("documents")
    if not isinstance(docs, list) or not 1 <= len(docs) <= 100 or obj.get("top_n", len(docs)) != len(docs):
        raise ValueError("expected complete reranking")
    return [(query, check_text(doc, 4096)) for doc in docs]


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass  # Never log the request payload or URL.

    def allowed(self):
        return self.headers.get("Host") == f"127.0.0.1:{self.server.server_port}" and "Origin" not in self.headers

    def reply(self, status, obj):
        body = json.dumps(obj, allow_nan=False, separators=(",", ":")).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path != "/health" or not self.allowed():
            return self.reply(404, {})
        worker = self.server.worker
        self.reply(200 if worker.is_alive() else 503,
                   {"device": worker.cfg.device, "models": self.server.names,
                    "pending": worker.pending.qsize(), "dimension": worker.cfg.dim})

    def do_POST(self):
        if not self.allowed():
            return self.reply(403, {})
        route = RERANK if self.path == "/rerank" else self.path
        name = self.server.names.get(route)
        if not name:
            return self.reply(404, {})
        lengths = self.headers.get_all("Content-Length", [])
        if "Transfer-Encoding" in self.headers or len(lengths) != 1 or not re.fullmatch(r"[0-9]{1,8}", lengths[0]):
            return self.reply(400, {})
        size = int(lengths[0])
        if size > MAX_BODY:
            return self.reply(413, {})
        if self.headers.get_content_type() != "application/json":
            return self.reply(415, {})
        try:
            body = self.rfile.read(size)
            if len(body) != size:
                return self.reply(400, {})
            rows = parse_input(route, json.loads(body.decode()), name, self.server.worker.cfg.dim)
            task = self.server.worker.submit(route, rows)
            output = task.result(timeout=25)
        except (ValueError, RecursionError):
            return self.reply(400, {"error": "invalid model request"})
        except queue.Full:
            return self.reply(429, {"error": "queue full"})
        except futures.TimeoutError:
            if "task" in locals():
                task.cancel()
            return self.reply(503, {"error": "timeout"})
        except RuntimeError:
            return self.reply(503, {"error": "inference failed"})
        if route == EMBED:
            self.reply(200, {"model": name, "data": [{"index": 0, "embedding": output[0]}]})
        else:
            self.reply(200, {"results": [{"index": i, "relevance_score": s} for i, s in enumerate(output)]})


class Server(ThreadingHTTPServer):
    def __init__(self, cfg, names, backend):
        super().__init__(("127.0.0.1", cfg.port), Handler)
        self.slots = threading.BoundedSemaphore(cfg.pending + 2)
        self.names = names
        self.worker = Batcher(cfg, backend)

    def process_request(self, request, client_address):
        if not self.slots.acquire(blocking=False):
            self.shutdown_request(request)
            return
        request.settimeout(5)
        super().process_request(request, client_address)

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.slots.release()


def self_test(cfg):
    import http.client

    class Mock:
        def infer(self, route, rows):
            assert len(rows) <= cfg.batch_size
            if route == EMBED:
                return [[float(len(row))] * cfg.dim for row in rows]
            return [float(q == doc) for q, doc in rows]

    cfg.port, cfg.batch_size, cfg.gather_ms = 0, 2, 25
    with Server(cfg, {EMBED: "e", RERANK: "r"}, Mock()) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()

        def call(path, obj=None, status=200):
            conn = http.client.HTTPConnection(*server.server_address, timeout=5)
            conn.request("GET" if obj is None else "POST", path, json.dumps(obj),
                         {"Content-Type": "application/json"})
            response = conn.getresponse()
            data = json.loads(response.read())
            conn.close()
            assert response.status == status, (response.status, data)
            return data

        try:
            assert call("/health")["dimension"] == cfg.dim
            req = dict(model="e", input="abc", dimensions=cfg.dim)
            assert call(EMBED, req)["data"][0]["embedding"] == [3.] * cfg.dim
            call(EMBED, dict(req, model="other"), 400)
            call(EMBED, dict(req, input="x" * 8193), 400)
            call(EMBED, dict(req, dimensions=17), 400)
            req = dict(model="r", query="b", documents=["a", "b", "c"], top_n=3)
            assert call("/rerank", req)["results"][1] == {"index": 1, "relevance_score": 1.}
            call(RERANK, dict(req, top_n=2), 400)
            one = server.worker.submit(EMBED, ["a"])
            two = server.worker.submit(EMBED, ["bbb"])
            assert one.result(2)[0][0] == 1 and two.result(2)[0][0] == 3
        finally:
            server.shutdown()
    print("SIFT model API self-test passed")


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--dir", type=Path, help="parent of trusted local model directories")
    p.add_argument("--embed-model")
    p.add_argument("--rerank-model")
    p.add_argument("--device", choices=["cpu", "cuda"], default="cpu")
    p.add_argument("--fp16", action="store_true")
    p.add_argument("--cuda-fraction", type=float, default=0.8)
    p.add_argument("--dim", type=int, choices=[128, 256, 512], default=256)
    p.add_argument("--threads", type=int, default=2)
    p.add_argument("--max-length", type=int, default=256)
    p.add_argument("--batch-size", type=int, default=8)
    p.add_argument("--pending", type=int, default=8)
    p.add_argument("--gather-ms", type=int, default=2)
    p.add_argument("--port", type=int, default=8765)
    p.add_argument("--self-test", action="store_true")
    cfg = p.parse_args()
    if cfg.self_test:
        return self_test(cfg)
    names = {k: v for k, v in [(EMBED, cfg.embed_model), (RERANK, cfg.rerank_model)] if v}
    if not cfg.dir or not names:
        p.error("supply --dir and at least one of --embed-model or --rerank-model")
    if not (1 <= cfg.pending <= 32 and 1 <= cfg.batch_size <= 64 and 0 <= cfg.gather_ms <= 50
            and 8 <= cfg.max_length <= 2048 and 1 <= cfg.threads <= 64 and 1 <= cfg.port <= 65535
            and 0 < cfg.cuda_fraction <= 1 and (not cfg.fp16 or cfg.device == "cuda")):
        p.error("invalid limits or device settings, see docs/models.md")
    with Server(cfg, names, Transformers(cfg, names)) as server:
        print(f"Listening on http://127.0.0.1:{cfg.port}", flush=True)
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
