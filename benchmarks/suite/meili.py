"""Meilisearch federated same-index union, one HTTP request per query."""
import time
from engines_http import Container, batches, records, stored


class Engine(Container):
    version = "1.15.2"
    image = "getmeili/meilisearch@sha256:fe500cf9cca05cb9f027981583f28eccf17d35d94499c1f8b7b844e7418152fc"
    target = "/meili_data"
    port = 7700
    notes = ("Body only, native Unicode tokenization, prefix and typo matching off. "
             "One federated query per term in one request, best-hit union, not BM25. "
             "All persistent data files including task DB and stored fields.")

    def configure(self):
        self.env = {"MEILI_NO_ANALYTICS": "true", "MEILI_MASTER_KEY": self.key,
                    "MEILI_MAX_INDEXING_THREADS": "1", "MEILI_MAX_INDEXING_MEMORY": "2GiB"}
        self.headers = {"Authorization": "Bearer " + self.key}

    def ready(self):
        return self.request("GET", "/health")["status"] == "available"

    def wait_task(self, job):
        end = time.monotonic() + 600
        while True:
            result = self.request("GET", f"/tasks/{job['taskUid']}")
            if result["status"] == "succeeded":
                return
            if result["status"] in ("failed", "canceled") or time.monotonic() > end:
                raise RuntimeError(f"Meilisearch task failed or timed out: {result.get('error')}")
            time.sleep(0.05)

    def build(self, path):
        self.wait_task(self.request("POST", "/indexes", {"uid": "pages", "primaryKey": "id"}))
        self.wait_task(self.request("PATCH", "/indexes/pages/settings", {
            "searchableAttributes": ["body"], "prefixSearch": "disabled",
            "typoTolerance": {"enabled": False}}))
        self.append(path)

    def append(self, path):
        jobs = [self.request("POST", "/indexes/pages/documents", batch)
                for batch in batches(records(path), 4000)]
        for job in jobs:
            self.wait_task(job)

    def count(self):
        return self.request("GET", "/indexes/pages/stats")["numberOfDocuments"]

    def query(self, words, k):
        if not words:
            return []
        queries = [{"indexUid": "pages", "q": word, "attributesToRetrieve": ["id"]}
                   for word in dict.fromkeys(words)]
        reply = self.request("POST", "/multi-search", {
            "federation": {"limit": k}, "queries": queries})
        return [int(hit["id"]) for hit in reply["hits"]]

    def get(self, id):
        return stored(self.request("GET", f"/indexes/pages/documents/{int(id)}"))
