"""Typesense union search with server-side duplicate removal (v30+)."""
import time

from engines_http import Container, batches, encode, records, stored


class Engine(Container):
    version = "30.2"
    image = "typesense/typesense@sha256:610f2d34b1f93d00762869da2c67736775e5798d19a2c8b91b014b8a0cc1e110"
    target = "/data"
    port = 8108
    notes = ("Body only, native Unicode analysis. Typos, prefixes and split/join off. "
             "Native union across individual terms, text-match ordering, not BM25. "
             "All persisted data including RocksDB, Raft and stored fields. "
             "The in-memory search index is rebuilt on restart.")

    def configure(self):
        self.env = {"TYPESENSE_API_KEY": self.key, "TYPESENSE_DATA_DIR": self.target,
                    "TYPESENSE_ENABLE_SEARCH_ANALYTICS": "false"}
        self.headers = {"X-TYPESENSE-API-KEY": self.key}

    def ready(self):
        return self.request("GET", "/health")["ok"]

    def build(self, path):
        self.request("POST", "/collections", {"name": "pages", "fields": [
            {"name": "body", "type": "string"},
            {"name": "url", "type": "string", "index": False, "optional": True},
            {"name": "title", "type": "string", "index": False, "optional": True}]})
        self.append(path)

    def append(self, path):
        for batch in batches(records(path)):
            reply = self.request("POST", "/collections/pages/documents/import?action=create",
                                 b"\n".join(map(encode, batch)), "text/plain", lines=True)
            if len(reply) != len(batch) or any(not row["success"] for row in reply):
                raise RuntimeError("incomplete Typesense JSONL import")

    def count(self):
        return self.request("GET", "/collections/pages")["num_documents"]

    def cold_restart(self):
        expected = self.count()
        super().cold_restart()
        # The health endpoint can turn green while the Raft log is replaying.
        # Include recovery in reopen_s and never time searches on a partial set.
        deadline = time.monotonic() + 180
        current = self.count()
        if current != expected:
            print("Typesense recovering", current, "of", expected, flush=True)
        while current != expected:
            if current > expected or time.monotonic() > deadline:
                raise RuntimeError(f"Typesense restored {current} of {expected} documents")
            time.sleep(0.25)
            current = self.count()

    def query(self, words, k):
        if not words:
            return []
        terms = list(dict.fromkeys(words))
        searches = [{"collection": "pages", "q": word, "query_by": "body",
                     "num_typos": 0, "prefix": False, "split_join_tokens": "off",
                     "drop_tokens_threshold": 0, "highlight_fields": "none",
                     "include_fields": "id", "per_page": k} for word in terms]
        response = self.request("POST", f"/multi_search?per_page={k}&use_cache=false",
                                {"union": len(terms) > 1, "searches": searches})
        if len(terms) == 1 and "results" in response:
            response = response["results"][0]
        if "hits" not in response or response.get("search_cutoff"):
            raise RuntimeError(f"Typesense search failed: {response.get('error', 'cutoff')}")
        return [int(hit["document"]["id"]) for hit in response["hits"]]

    def get(self, id):
        return stored(self.request("GET", f"/collections/pages/documents/{int(id)}"))
