"""Elasticsearch, one shard with native BM25 and exact pretokenized terms."""
from engines_http import Container, batches, encode, records, stored


class Engine(Container):
    version = "8.17.6"
    image = "docker.elastic.co/elasticsearch/elasticsearch@sha256:d954ee9958a1c5ff4098820fefdaca32c0cf19c573662ec89ba04bd122c19901"
    target = "/usr/share/elasticsearch/data"
    port = 9200
    env = {"discovery.type": "single-node", "xpack.security.enabled": "false",
           "xpack.ml.enabled": "false", "ingest.geoip.downloader.enabled": "false",
           "ES_JAVA_OPTS": "-Xms2g -Xmx2g -XX:ActiveProcessorCount=1"}
    notes = ("Body only, whitespace analyzer, BM25 OR, no request cache, one shard, zero replicas. "
             "Entire data directory including _source, metadata and translog.")

    def ready(self):
        status = self.request("GET", "/_cluster/health?wait_for_status=yellow&timeout=2s")
        return status["status"] in ("yellow", "green")

    def build(self, path):
        self.request("PUT", "/pages", {
            "settings": {"number_of_shards": 1, "number_of_replicas": 0,
                         "refresh_interval": "-1"},
            "mappings": {"dynamic": False, "properties": {
                "body": {"type": "text", "analyzer": "whitespace"}}}})
        self.append(path)

    def append(self, path):
        for batch in batches(records(path)):
            body = bytearray()
            for row in batch:
                body += encode({"create": {"_id": row.pop("id")}}) + b"\n"
                body += encode(row) + b"\n"
            reply = self.request("POST", "/pages/_bulk", bytes(body), "application/x-ndjson")
            if reply["errors"] or len(reply["items"]) != len(batch):
                raise RuntimeError("incomplete Elasticsearch bulk operation")
        for operation in ("_refresh", "_flush"):
            if self.request("POST", "/pages/" + operation)["_shards"]["failed"]:
                raise RuntimeError(f"Elasticsearch {operation} failed")

    def count(self):
        return self.request("GET", "/pages/_count")["count"]

    def query(self, words, k):
        if not words:
            return []
        params = {"_source": False, "size": k, "track_total_hits": False,
                  "query": {"match": {"body": {"query": " ".join(words), "operator": "or"}}}}
        reply = self.request("POST", "/pages/_search?request_cache=false", params)
        if reply["timed_out"] or reply["_shards"]["failed"]:
            raise RuntimeError("incomplete Elasticsearch search")
        return [int(hit["_id"]) for hit in reply["hits"]["hits"]]

    def get(self, id):
        return stored(self.request("GET", f"/pages/_source/{int(id)}"))
