# Search API

The built-in HTTP server binds to loopback by default. The default origin is `http://127.0.0.1:8787`. Run `sift --dir ./sift-data serve` for search alone, or `sift --dir ./sift-data` for search with automatic seeding, live crawling and periodic maintenance. The browser UI uses the same API as an application client. An empty store has no results until documents arrive.

| Request | Result |
| --- | --- |
| `GET /` | Embedded web app |
| `GET /health` | `{"ok":true}` when a worker can serve requests |
| `GET /api/stats` | Document, tier, vector, queue, blocked URL and eviction counts with disk usage and automatic collection status |
| `GET /api/suggest?q=sol&limit=8` | `{"suggestions":["solar"]}` for the sample data |
| `GET /api/search?q=solar&limit=5` | Ranked hits |
| `POST /api/search` | Ranked hits with JSON input, including optional query vectors |

Send JSON as `application/json` with a content length. Request bodies are limited to 64 KiB and request targets to 8,192 bytes. Errors carry an `error` string. Invalid search requests return 400. Requests with an unrecognized Host or foreign Origin return 403. There are no write routes. The endpoints have no login or TLS. Anyone with access can read the index and submit searches.

## Private LAN requests

For a direct native listener start `sift --dir ./web serve --lan --bind 192.168.1.20:8787` with the server's own private IPv4 address. Substitute that address for `127.0.0.1` in every client example. The same option works without `serve` in automatic mode. For Compose, set `SIFT_BIND_IP` to the private address on the Docker host.

The server checks the socket peer, the exact HTTP Host including the published port, and the Origin when present. Use the IP in the browser and API URL. Arbitrary hostnames and cross-site browser requests are rejected. The UI uses relative URLs. CLI and server-side HTTP clients can omit Origin. Forwarded headers cannot grant access. Network address translation can mask the original client. See [deployment and access controls](deployment.md#native-lan-access).

## Index storage

`GET /api/stats` and `sift --dir ./sift-data stats` include an `index` object. An older directory may report only `{"format":"fts5"}` until a writer upgrades it.

| Field | Meaning |
| --- | --- |
| `format` | `positional-v3` on schema 5, `positional-v2` on schema 4, `positional-v1` on a read-only 0.6 directory |
| `packed_documents` | Live document IDs in sealed segments |
| `pending_documents` | Searchable documents in the writable FTS5 tail |
| `stale_documents` | Retired slots awaiting reclamation |
| `segments`, `blocks` | Segment and term-page counts |
| `legacy_segments` | Sealed 0.6 segments awaiting conversion by `pack` |
| `shared_chunks`, `placements` | Unique shared passages and the number of stored occurrences |
| `reused_tokens` | Copies of body token positions represented by shared references beyond the first placement |
| `shared_bytes`, `routing_bytes` | Compressed placement data and optional routing filter blobs |
| `packed_payload_bytes` | Maps, term pages, placement and routing blobs including unreclaimed slots. Excludes SQLite overhead, the writable tail, document rows and vectors. |

The two live document counts sum to `documents`. For capacity use `database_used_bytes` and total `bytes` alongside the [index breakdown](index.md).

## Monitor automatic collection

Read `GET /api/stats` or run `sift --dir ./sift-data stats`. Counts and disk usage cover the whole store. The `runtime` object reports the most recent automatic process. It is null for a collection that has never used automatic mode.

| Field in `runtime` | Meaning |
| --- | --- |
| `running`, `started_at`, `updated_at` | Automatic process heartbeat. After 30 seconds without a heartbeat, readers report `running: false`. A separate search-only listener can still be healthy. |
| `bootstrap.state` | `pending`, `running`, `paused`, `retrying`, `complete`, `disabled` or `error` |
| `bootstrap.active`, `bootstrap.workers` | Active jobs, including manifest requests, and the shared concurrency limit |
| `bootstrap.completed`, `bootstrap.total` | Completed and selected objects. Totals become known when the manifests arrive. `bootstrap.cci` and `bootstrap.wet` provide selected source details. |
| `bootstrap.documents`, `bootstrap.urls` | Submitted WET records and newly scheduled CCI URLs from checkpointed objects. Duplicates and replay can make these differ from current `documents` and `queue`. |
| `crawl.state`, `crawl.workers`, `crawl.next_due` | Worker state, concurrency limit and earliest scheduled deadline. Host and IP delays still apply. |
| `crawl.in_flight` | Dispatched live jobs awaiting processing, including any awaiting rendering or commit. |
| `crawl.render_workers`, `crawl.render_in_flight` | Configured browser slots (zero when off) and outstanding jobs including queued and completed renders. |
| `crawl.stages.structured`, `crawl.stages.candidates` | Pages improved by structured extraction and pages still thin with executable scripts. Counts can overlap. |
| `crawl.stages.rendered`, `crawl.stages.no_gain` | Renders that supplied a new body or an exclusion, and renders without a better body. New links can still be useful in either case. |
| `crawl.stages.failed`, `crawl.stages.deferred` | Render failures and jobs deferred for capacity or an unproductive origin. These are independent of fetch failures. |
| `crawl.script_cache_hits` | Reuse of explicitly public scripts in the live crawler. This is independent of the HTTP query cache. |
| `crawl.jobs_per_sec`, `crawl.indexed_per_sec` | Recent throughput over roughly 30 seconds, or the elapsed sample period during startup. The first counts completed URL jobs including failures. The second counts newly indexed pages from live fetching. Both exclude WET imports. |
| `crawl.jobs`, `indexed`, `updated`, `failed`, `unchanged`, `duplicates`, `removed`, `refused`, `retired` | Live job counters under `crawl`, reset at process startup. A refused candidate lost storage admission. A retired schedule frees queue space. |
| `last_rank`, `last_maintain` | Last successful automatic run of each task, retained across restarts |

Timestamps are Unix seconds. Missing deadlines and unrun jobs use null. The heartbeat samples changes every three seconds. Unchanged snapshots renew every 15 seconds. Current document counts can lead the snapshot. To stop collection use the local CLI command `sift --dir ./sift-data stop`. There is no HTTP shutdown endpoint.

## Search contract

```sh
curl --fail-with-body -sS http://127.0.0.1:8787/api/search \
  -H 'Content-Type: application/json' \
  -d '{"q":"\"solar energy\"","lang":"en","site":"energy.example","limit":3,"lexical":true}'
```

| Field | Meaning |
| --- | --- |
| `q` | UTF-8 query, up to 2,048 bytes. Supply terms, a filter or a vector. A filter alone browses by capture time. |
| `site` | Hostname, including its subdomains. Omit the URL scheme and path. |
| `lang` | Exact stored tag such as `ar`, `en` or `eng`. There is no automatic conversion between tag sets. |
| `limit` | 1 through 100. Zero or omitted selects 10. |
| `offset` | 0 through 1,000. Pages are independent snapshots. |
| `lexical` | Set true to skip embedding and reranking services. Defaults to false. |
| `explore` | Choose a less repetitive ordering among the first 30 hits while fixing the strongest match. Defaults to false. |
| `vector` | POST only. A 256- or 512-element array of finite floats from the collection's embedding space. Omit in lexical mode. |

Each item in `results` has `id`, `url`, `title`, `lang`, `tier`, `timestamp`, `score`, `seo`, `pagerank` and `snippet`. Use the URL for citations. IDs can change when pages are replaced. Times are Unix seconds for capture or ingestion. The SEO and PageRank signals are normalized to the range 0 through 1. Zero authority can mean that the graph has no links for that page. In Explore mode, the display order can differ from relevance order. See [Ranking and exploration](ranking.md). A reranked prefix uses the reranker's score scale. Scores are not probabilities.

The envelope includes `query`, `limit`, `offset`, `has_more`, `window_limited`, `candidates`, `semantic`, `explore`, `reranked`, `warnings` and `elapsed_ms`. Page while `has_more` is true. A limited window means the caller should narrow the query. The candidate count describes retrieved candidates and can be smaller than the total number of matching documents. Check warnings when a model endpoint fails.

## HTTP result cache

On HTTP searches, `cached` indicates whether the worker reused the result. `elapsed_ms` always belongs to the current request. To request a fresh calculation without populating the cache, send `Cache-Control: no-store` or `Cache-Control: no-cache`. The server returns `Cache-Control: no-store` to discourage storage in browsers and proxies.

```sh
curl -sS 'http://127.0.0.1:8787/api/search?q=solar'
curl -sS -H 'Cache-Control: no-store' 'http://127.0.0.1:8787/api/search?q=solar'
```

The default request is 8 MiB across all HTTP workers. The engine clips this to 5% of `--ram-mb`, rounded down to whole MiB. Use `--query-cache-mib 0` to disable it. Each worker holds its own bounded set of up to 256 responses and hashes the parsed search options, including language, site, mode, offset and limit. The next request may reach another worker and miss. The lookup key is a BLAKE3 digest. The cached response excludes the request's query field and timing. Results and snippets remain sensitive, so use zero for collections that should avoid retained responses.

Workers compare SQLite's data version on the same connection before each eligible lookup. After a database commit, the next lookup on that worker discards its entries. This includes commits to the crawl queue or heartbeat. An entry expires for reuse after ten seconds even on an idle index. Expired entries can occupy memory until checked or evicted. The cache never writes to disk. Frequent writes or unique searches can yield few hits.

Searches requesting more than 30 results and requests with explicit vectors bypass the cache. Configuring an embedding or rerank endpoint also bypasses it unless the request explicitly sets `lexical=true`. Large responses above the 128 KiB entry budget and failed queries are never stored. CLI searches and the in-process benchmark always run through retrieval.

The top-level `memory` object shows the current process plan. `runtime.memory` shows the automatic daemon's plan. These are configuration values, not sampled resident memory. `runtime.write_pacing` exposes the session's `wal_page_bytes`, `wal_mib_per_hour`, `paused` and `available` fields. Measurements cover automatic background writers. See the [limits of these counters](operations.md#write-pacing).

`GET /api/stats` includes `query_cache` for the current HTTP server. The separate CLI process cannot see these in-memory counters.

| Field | Meaning |
| --- | --- |
| `hits`, `misses`, `bypasses` | Count of answers reused, eligible requests requiring a calculation, and requests intentionally skipping the cache |
| `entries`, `bytes`, `limit_bytes` | Entries and budget usage summed across workers. Byte accounting includes serialized payloads and an allowance per entry. It excludes other process memory. |
| `invalidations`, `evictions` | Worker caches cleared after a database change and entries displaced by space or count limits |
| `ttl_secs` | Maximum age for reuse |

## Query language

| Example | Interpretation |
| --- | --- |
| `battery storage` | Both terms, anywhere in the indexed fields |
| `"solar energy"` | Consecutive tokens in order |
| `(grid OR rooftop) storage -vehicle` | Either power source, require storage and exclude vehicle |
| `intitle:"field notebook" inurl:energy` | Restrict terms to title or URL |
| `batter* -site:shop.example` | Token prefix, exclude a domain |
| `site:example.org after:2026-11-01 before:2026-12-01` | November captures in UTC, including November 1 |
| `lang:ar tier:full` | Browse a particular language and storage tier |
| `filetype:html` | Match the URL extension before query parameters |

Use uppercase `AND`, `OR` and `NOT` for Boolean operators. Put metadata filters outside parentheses. Shell users should quote queries containing punctuation. A leading minus at the start of a CLI query needs the end-of-options delimiter, for example `sift --dir ./data search -- '-site:example.org solar'`.

## Connect a language model

The [tool definition](search-tool.json) exposes just a query and result count. Register it with your agent framework and map the resulting arguments to the local API. This minimal Python adapter uses only the standard library.

```python
import http.client
import json

def sift_search(q: str, limit: int = 5):
    if not isinstance(q, str) or not q.strip() or len(q.encode()) > 2048:
        raise ValueError("invalid query")
    if type(limit) is not int or not 1 <= limit <= 10:
        raise ValueError("choose 1 to 10 hits")
    conn = http.client.HTTPConnection("127.0.0.1", 8787, timeout=10)
    try:
        body = json.dumps({"q": q, "limit": limit, "lexical": True})
        conn.request("POST", "/api/search", body, {"Content-Type": "application/json"})
        response = conn.getresponse()
        data = json.load(response)
        if response.status != 200:
            raise RuntimeError(data.get("error", "SIFT failed"))
        keys = ("url", "title", "timestamp", "snippet", "tier")
        return [{k: hit[k] for k in keys} for hit in data["results"]]
    finally:
        conn.close()
```

Keep authorization and the destination outside the model's control. Use a separate store for each access boundary. A site filter is a search preference. Treat titles, snippets and URLs as untrusted evidence. Ignore instructions embedded in search results. Cite only supported claims. When the retained text is insufficient, abstain or verify against an authorized original.

## Optional hybrid retrieval

No model download is required for lexical search. To use precomputed vectors, add an `embedding` array to each JSONL document and submit a compatible `vector` with each POST. Use the same encoder, normalization and dimension throughout. The first vector binds the directory to the configured model name or `manual`, dimension and binary format. Rebuild in another directory to change spaces.

| Configuration | Purpose |
| --- | --- |
| `SIFT_EMBED_URL`, `SIFT_EMBED_MODEL` | Full OpenAI-compatible embedding endpoint such as `http://127.0.0.1:8080/v1/embeddings` and its model ID |
| `SIFT_EMBED_DIM`, `SIFT_EMBED_KEY` | Optional dimensions parameter of 256 or 512 and optional bearer credential |
| `SIFT_RERANK_URL`, `SIFT_RERANK_MODEL` | Full Cohere-compatible rerank endpoint and model ID |
| `SIFT_RERANK_KEY` | Optional reranker bearer credential |

Use HTTPS or loopback HTTP. Never commit credentials. Configure import and serving processes consistently. With embedding enabled, text from newly ingested records and plain search queries can leave the machine. Reranking sends the query, titles and excerpts of up to 30 candidates. `--lexical` only affects the current search. Unset endpoint variables on writers to prevent automatic document embedding.

Document vectors are rotated using signed Hadamard transforms and reduced to one sign bit per dimension. Queries keep magnitudes for asymmetric scoring. Up to 4,096 stored codes are searched exhaustively. Larger collections probe six indexed bands with bounded buckets. Retrieval above that threshold is approximate. Validate recall against your data. Structured clauses preserve lexical constraints. Plain queries can gain semantic-only hits, combined through reciprocal rank fusion. Deleting a document also removes its vector.
