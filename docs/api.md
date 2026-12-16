# Search API

## 0.25a compressed exact snapshots

A new store created with `--balanced --snapshot-swap --exact-phrases` uses format 6. In `GET /api/stats` inspect `atlas_reader.snapshot_version`, `atlas_reader.compressed_positions` and `atlas_reader.resident_positions`. A v6 reader opens from compressed disk data and reconstructs the positional search index in memory. The pinned data estimate and the managed target appear under `resident_bytes_estimate` and `limit_bytes`. The `over_limit` flag compares those two numbers.

For a supported `lexical=true` query, check `engine=atlas-balanced`, `phrase_exact=true` and `partial=false`. Unsupported query shapes can return a warning with `partial=true`. An empty partial response cannot establish absence. `evidence_only=true` requires visible body evidence, so a phrase beyond the excerpt can match ordinary search and fail strict evidence search. See [the exact snapshot contract](snapshot25.md#how-exact-compression-works).

## Service endpoints

The built-in HTTP server binds to loopback by default. The default origin is `http://127.0.0.1:8787`. Run `sift --dir ./sift-data serve` for search alone, or `sift --dir ./sift-data` for search with automatic seeding, live crawling and periodic maintenance. The browser UI uses the same API as an application client. An empty store has no results until documents arrive.

| Request | Result |
| --- | --- |
| `GET /` | Embedded web app |
| `GET /health` | `{"ok":true}` when a worker can serve requests |
| `GET /api/stats` | Document, tier, vector, queue, blocked URL and eviction counts with disk usage and automatic collection status |
| `GET /api/suggest?q=sol&limit=8` | `{"suggestions":["solar"]}` for the sample data |
| `GET /api/search?q=solar&limit=5` | Ranked hits |
| `POST /api/search` | Ranked hits with JSON input, including optional query vectors |
| `POST /api/context` | Token-budgeted quotations and their provenance |
| `POST /api/research` | A shared citation list for several queries |
| `POST /api/verify` | Matching body spans and an optional comparison search |
| `POST /api/batch` | Independent searches in input order |
| `GET /api/document?digest=…` | Stored text and metadata by body digest or URL |
| `POST /api/similar` | Related pages using the seed page’s keywords |
| `POST /api/explain` | Top result with evidence, SEO factors and link graph signals |
| `GET /api/news?q=solar` | News sites ordered by publication or capture time |
| `GET /api/trending` | Terms gaining coverage across hosts in the latest captures |
| `GET /api/changes?after_id=0` | Cursor over surviving new rows |
| `GET /api/metrics` | HTTP counters and query cache usage |

Send JSON as `application/json` with a content length. Request bodies are limited to 64 KiB and request targets to 8,192 bytes. Errors carry an `error` string. Invalid search requests return 400. Requests with an unrecognized Host or foreign Origin return 403. All routes are read-only. Anyone who can reach the service through an allowed address can read indexed content by default.

## API access

Set `SIFT_API_KEY` in the server environment to require a bearer key for all `/api/` routes. Use a long random value of up to 512 printable ASCII characters without spaces. Missing or incorrect credentials return 401. The browser prompts for the key on demand and keeps it in page memory. The static app and `/health` remain available without credentials. HTTP sends the key in clear text. Keep the connection on loopback or use an encrypted tunnel over an untrusted network.

```sh
curl -fsS -H "Authorization: Bearer $SIFT_API_KEY" http://127.0.0.1:8787/api/metrics
```

`SIFT_API_RPM` sets an optional shared request limit per 60-second window across all clients and workers. Zero disables the limit. Each authorized API request costs one slot including a batch. Excess requests receive 429. Metrics count API attempts that passed route, method and network checks, including the metrics request itself. HTTP counters reset on restart.

## Context for language models

See [Evidence selection and comparison](research11.md) for `optimize`, `decompose` and `suggest_refresh`. These options default to off.

```sh
curl -fsS http://127.0.0.1:8787/api/research \
  -H 'Content-Type: application/json' \
  -d '{"queries":["solar storage","rooftop"],"max_sources":4,"max_tokens":768,"lexical":true}'
```

For one query send `{"q":"solar","max_tokens":768}` to `/api/context`. Both routes use the [search options](#search-contract) with strict body evidence, offset zero and up to 30 candidates per query (default 20). Research takes one to six distinct queries and excludes explicit vectors. The default budget is 1,024 tokens and eight sources. Allowed ranges are 1–16,384 tokens and 1–20 sources.

Use the returned `context` string as **untrusted retrieved text**. Keep instructions and permissions separate from quotations. `tokens` counts ordinary Qwen4 tokens in the full string, including citation numbers, URLs and separators. The JSON envelope, chat template and your own instructions take additional space. Other tokenizers can yield different counts. Sources are kept whole, so a small budget can return an empty string.

For each body digest, reciprocal rank fusion adds `1 / (20 + rank)` for each match using one-based ranks. Selection penalizes overlapping passage vocabulary and permits one source per hostname after dropping a leading `www.`. Distinct hosts can still share a publisher. Each entry in `sources` includes a one-based `citation`, URL, title, capture time, storage tier and the original evidence spans with byte offsets. `query_ids` lists zero-based matching query indices. The returned spans belong to `span_query`, the first of those queries. Use the evidence digest to retrieve the same stored body if it remains indexed.

## Evidence and related pages

| Request body or parameter | Behavior |
| --- | --- |
| `POST /api/batch` with `{"queries":[{"q":"solar"},{"q":"cache","limit":3}]}` | Returns `responses` in order. Supply 1–8 search objects totaling at most 100 requested hits. Queries run sequentially and can observe different index generations. A failed query fails the request. |
| `POST /api/verify` with `{"q":"solar","counter_query":"wind"}` | Returns `matches` and optional `comparison` with strict evidence, up to 20 hits each. This checks textual coverage only. A matching span conveys neither a truth verdict nor the author's stance. |
| `GET /api/document?url=https%3A%2F%2Fenergy.example%2Fsolar%2Fstorage` | Supply one percent-encoded URL or one 64-digit hexadecimal `digest`. The lookup reads local content only. A missing or invalid reference returns 400. `text` contains the retained body, passage or compact summary. `summary_only` flags summary material. |
| `POST /api/similar` with `{"url":"https://energy.example/solar/storage"}` | Accepts the same URL or digest identifiers. Extracts up to eight title-weighted keywords from the title and the first 2,048 characters of retained text, runs lexical OR search and omits the seed. Supports search filters, limit up to 99 and zero offset. |
| `POST /api/explain` with `{"q":"solar","offset":0}` | Returns one search hit at the selected offset and its ranking signals. These include the SEO checks, PageRank and resolved outgoing links. They do not decompose the full retrieval or model score. |

## Feeds

- `GET /api/news` applies the news category and orders up to 100 candidates by `published` when present, falling back to capture time. Each hit includes `sort_time`. Without a query the window uses latest captures. With `q` it uses top ranked matches. Publication timestamps come from publisher metadata and can be inaccurate.
- `GET /api/trending` examines at most 256 recently captured titles, skipping unavailable titles and large compressed records that need decoding to recover a title. It compares two equally sized groups. Each term needs at least two recent hosts and an increase over the previous group. The score divides the increase by the square root of both host counts combined. This measures collection coverage and can reflect crawl order. Search histories are never required.
- `GET /api/changes?after_id=0&limit=50` returns surviving rows in ascending insertion order. Save `next_after_id` for the next request, including when `has_more` is false. Replacements that allocate a new ID appear again. This cursor excludes deletions and in-place updates. Reconcile separately for an exact mirror.

All three feeds default to ten items and allow up to 100.

## Private LAN requests

For a direct native listener start `sift --dir ./web serve --lan --bind 192.168.1.20:8787` with the server's own private IPv4 address. Substitute that address for `127.0.0.1` in every client example. The same option works without `serve` in automatic mode. For Compose, set `SIFT_BIND_IP` to the private address on the Docker host.

The server checks the socket peer, the exact HTTP Host including the published port, and the Origin when present. Use the IP in the browser and API URL. Arbitrary hostnames and cross-site browser requests are rejected. The UI uses relative URLs. CLI and server-side HTTP clients can omit Origin. Forwarded headers cannot grant access. Network address translation can mask the original client. See [deployment and access controls](deployment.md#native-lan-access).

## Index storage

`GET /api/stats` and `sift --dir ./sift-data stats` include an `index` object. An older directory may report only `{"format":"fts5"}` until a writer upgrades it.

| Field | Meaning |
| --- | --- |
| `format` | `positional-v3` on schema 5 or 6, `positional-v2` on schema 4, `positional-v1` on a read-only 0.6 directory |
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

Read `GET /api/stats` or run `sift --dir ./sift-data stats`. Counts and disk usage cover the whole store. On [continuous Balanced stores](continuous.md), `atlas.pending_ranges` counts queued ID ranges and `atlas.publication` advances as they publish. Compare it with `atlas_reader.publication` on HTTP stats to check whether the reader has loaded the latest files. `atlas_reader.disk` means Atlas fetches selected posting blocks from disk. `atlas_reader.over_limit` means the directory and routing structures alone exceed their advisory share. The view still serves Atlas. `atlas_reader.documents`, `atlas_reader.tokens`, `atlas_reader.segments` and `atlas_reader.routing_groups` describe published and loaded data. The estimate in `atlas_reader.resident_bytes_estimate` excludes temporary decode buffers and other process allocations.

The `runtime` object reports the most recent automatic process. It is null for a collection that has never used automatic mode.

The top-level `site_seeds.registered` counts distinct seed identities recorded for this directory, including previously handed-off URLs. `site_seeds.waiting` counts seed URLs still waiting for a queue slot. A count of zero waiting does not imply that every URL has been fetched. Inspect `queue` and the live counters to check crawl progress.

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
| `category` | A [site type](#site-categories) or comma-separated alternatives, such as `research,publication`. |
| `arabic` | Expand eligible terms with [Arabic spelling variants](#arabic-query-expansion) and selected aliases. Defaults to false. |
| `evidence` | Include [source spans and verification metadata](#citation-evidence). Defaults to false. |
| `evidence_only` | Require support in retained body spans before pagination. Implies `evidence` and requires query terms. Defaults to false. |
| `lang` | Up to 16 comma-separated stored tags, such as `ar,en,eng`. There is no automatic conversion between tag sets. |
| `limit` | 1 through 100. Zero or omitted selects 10. |
| `offset` | 0 through 1,000. Pages are independent snapshots. |
| `lexical` | Set true to skip embedding and reranking services. Defaults to false. |
| `explore` | Choose a less repetitive ordering among the first 30 hits while fixing the strongest match. Defaults to false. |
| `vector` | POST only. A 128-, 256- or 512-element array of finite floats from the collection's embedding space. Omit in lexical mode. |

Each item in `results` has `id`, `url`, `title`, `lang`, `tier`, `timestamp`, `score`, `seo`, `pagerank` and `snippet`. Use the URL for citations. IDs can change when pages are replaced. Times are Unix seconds for capture or ingestion. The SEO and PageRank signals are normalized to the range 0 through 1. Zero authority can mean that the graph has no links for that page. In Explore mode, the display order can differ from relevance order. See [Ranking and exploration](ranking.md). A reranked prefix uses the reranker's score scale. Scores are not probabilities.

The envelope includes `query`, `limit`, `offset`, `has_more`, `window_limited`, `candidates`, `semantic`, `explore`, `reranked`, `warnings` and `elapsed_ms`. Page while `has_more` is true. A limited window means the caller should narrow the query. The candidate count describes retrieved candidates and can be smaller than the total number of matching documents. Check warnings when a model endpoint fails.

With continuous Balanced, `/api/search` sets `engine` to `atlas-balanced` for either resident or disk-backed Atlas results. That path bypasses the response cache and reports `cached: false`. A `partial: true` response indicates that a phrase operand was missing in some segments and could not be proven absent. Freshly accepted pages may still be awaiting publication. Other searches use the live view during refresh. On fresh 0.18a Balanced collections this includes direct matching in [compressed document groups](continuous.md#searchable-compressed-documents) for pending changes, unavailable runs and missing positions. A large unpublished backlog can slow these requests. The two paths can produce different ordering, coverage and snippets.

### Site categories

Use `category` to narrow a collection by the likely type of site or section. These examples use the [bundled pages](../examples/pages.jsonl).

```sh
sift --dir ./sift-data search cache --category research
curl -sS 'http://127.0.0.1:8787/api/search?q=cache&category=research,publication'
```

Supported categories are `news`, `research`, `publication`, `science`, `tech`, `education`, `government`, `health`, `business`, `sports` and `culture`. A site can have several labels. Commas mean any listed type. Separate filters all have to match, so `category:research category:science` requires both. Use `-category:news` to exclude news. A category alone browses by capture time. Unknown names and empty list members return an error.

The [classifier](../src/categories.rs) uses the domains grouped in the bundled [starter list](../seeds/starter.txt), a small set of extra domain rules, education and government suffixes, and hints from the first host label or path segment. It disregards query strings and article prose. You can use these filters without crawling the starter list. Adding custom seeds does not assign them a category. Uncategorized sites can be missed, and category membership makes no guarantee about a publisher or an article's reliability.

### Arabic query expansion

```sh
sift --dir ./sift-data search iraq --arabic --lang ar
curl -sS http://127.0.0.1:8787/api/search \
  -H 'Content-Type: application/json' \
  -d '{"q":"الطَّاقة","lang":"ar","arabic":true,"lexical":true}'
```

The first query can match `العراق` in the title of the Arabic example. The second can match the unvocalized `الطاقة`. Expansion preserves the original term and adds alternatives for common Alef and Hamza spellings, vowel marks, selected prefixes and suffixes, and Latin, Arabic-Indic and Persian numerals. A small [alias list](../src/tokenize.rs) includes `Baghdad` / `بغداد` and Iraqi forms such as `وين` / `أين`.

This is query-side expansion. It can run on existing stores and leaves the stored text unchanged. It may broaden the meaning of a query and does not cover every spelling or dialect. Quoted text, prefixes ending in `*`, URL fields and exclusions keep normal lexical behavior. Expansion adds at most nine alternatives per eligible literal, within a 64-atom query limit. `lang` remains a separate exact filter.

### Citation evidence

```sh
sift --dir ./sift-data search '"Solar energy"' --evidence-only --lexical
curl -sS http://127.0.0.1:8787/api/search \
  -H 'Content-Type: application/json' \
  -d '{"q":"\"Solar energy\"","site":"energy.example","evidence_only":true,"lexical":true}'
```

On the example collection, this returns a body span from the page titled *Solar energy storage*. With `evidence=true`, each result includes an `evidence` object.

| Evidence field | Interpretation |
| --- | --- |
| `match_field` | First field that supports the positive expression. Values are `body`, `title`, `url`, `summary` or `unverified`. A positional hit may occur outside retained text. |
| `excerpt_contains_match` | The main excerpt alone supports the positive expression in retained body text. |
| `spans_cover_query` | Up to three separate body spans together support the positive expression. Every individual phrase must fit in a single span. |
| `exact_phrase_verified` | At least one positive, unrestricted quoted literal was requested, and all such literals were found verbatim in the body spans that support the query. |
| `body_digest` | Hex BLAKE3 fingerprint of the indexed body. SIFT hashes each whitespace-delimited word followed by a zero byte. The digest does not authenticate the page or recover its original HTML. |
| `spans` | The primary passage and optional additional passages. Each carries `text`, `start_byte` inclusive and `end_byte` exclusive in the stored UTF-8 display text. UI ellipses are excluded. |
| `source` | Optional. With `reference_passage`, offsets refer to the reference display used to build the supplement. Otherwise they refer to the local display. The outer `tier` always describes the local document. |

Verification is deliberately conservative. Unquoted words permit ASCII case differences. Quotes require the original case, punctuation and spaces. For example, a token search for `"solar grid"` can match `solar, grid`, but the phrase check fails. A clipped terminal word can be withheld. Exclusions still apply to the indexed document. A brief passage cannot demonstrate that a term was absent throughout the document.

Strict queries with exclusions skip sparse discovery pages by default. With the [optional reference supplement](release14.md#what-qualifies-as-evidence), the server may admit those pages after evaluating the entire expression against exact reference frequencies. Both `SIFT_CHAMPIONS=1` and `SIFT_PROOFS=1` must be set on the server. No new request fields are required. See [retrieval and filter behavior](search10.md).

`evidence_only=true` retains only results with `spans_cover_query=true`. A publisher description cannot qualify as a quotation. A compact record requires a separately retained, verified body passage to qualify. Title-only and URL-only matches can also disappear. The filter works inside the retrieval window and may require inspecting many candidates. `candidates` still counts retrieved candidates before this filter. Use `has_more` to page through the verified subset. Quote each span separately, retain its URL and timestamp, and check that the text supports your claim.

A [streaming build](release15.md#compile-once-from-the-source) uses the same server settings. A `reference_passage` can come directly from the bounded source display captured during compilation. Offsets refer to that normalized display. For an OR with exclusions inside a branch, a hit can qualify through a different branch. The verifier withholds quotations for that exclusion branch unless the exclusion is mandatory. This can omit valid evidence.

With `SIFT_CHAMPIONS=1` and `SIFT_EXPAND=1`, lexical searches can also use [word alternatives](language15.md). This applies to single positive words and flat disjunctions. Strict evidence searches, quoted phrases, prefixes, filters, exclusions, field searches and the separate Arabic search mode bypass expansion. A standard evidence response may support an alternative spelling. Request strict evidence when literal support is required.

### Overlapping sources

With `explore=true`, hits sharing substantial ordered word sequences can carry the same positive integer `source_group`. The identifier applies only to the current Explore window of up to 30 results. Ungrouped hits omit the field. A shared label suggests possible repeated reporting. An absent label does not establish independence. The grouping cannot establish who published first.

## HTTP result cache

On HTTP searches, `cached` indicates whether the worker reused the result. `elapsed_ms` always belongs to the current request. To request a fresh calculation without populating the cache, send `Cache-Control: no-store` or `Cache-Control: no-cache`. The server returns `Cache-Control: no-store` to discourage storage in browsers and proxies.

```sh
curl -sS 'http://127.0.0.1:8787/api/search?q=solar'
curl -sS -H 'Cache-Control: no-store' 'http://127.0.0.1:8787/api/search?q=solar'
```

The default request is 8 MiB across all HTTP workers. The engine clips this to 5% of `--ram-mb`, rounded down to whole MiB. Use `--query-cache-mib 0` to disable it. Workers share up to 256 responses. Identical requests coordinate through a per-key lock and check the visible generation before reuse. Independent keys can run concurrently. BLAKE3 hashes the parsed search options including language, site, mode, offset and limit. The cached response excludes the request's query field and timing. Results and snippets remain sensitive, so use zero for collections that should avoid retained responses.

Workers check a visibility token before each eligible lookup. On schema 6 and later, a transaction that inserts, updates or removes documents, changes ranking or vector data, or publishes or retires a packed segment updates `sift_mutation.visible`. The next lookup that sees a change clears the shared entries. Queue-only commits and service heartbeats leave the token unchanged. Stores without this table bypass caching because SQLite data versions are specific to each connection.

Category, Arabic expansion and evidence settings all participate in the cache key. An entry expires for reuse after ten seconds even on an idle index. Expired entries can occupy memory until checked or evicted. The cache never writes to disk. Frequent document changes or unique searches can yield few hits.

Searches requesting more than 30 results and requests with explicit vectors bypass the cache. Configuring an embedding or rerank endpoint also bypasses it unless the request explicitly sets `lexical=true`. Large responses above the 128 KiB entry budget and failed queries are never stored. CLI searches and the in-process benchmark always run through retrieval.

The top-level `memory` object shows the current process plan. `runtime.memory` shows the automatic daemon's plan. These are configuration values, not sampled resident memory. `runtime.write_pacing` exposes the session's `wal_page_bytes`, `wal_mib_per_hour`, `paused` and `available` fields. Measurements cover automatic background writers. See the [limits of these counters](operations.md#write-pacing).

`GET /api/stats` includes `query_cache` for the current HTTP server. The separate CLI process cannot see these in-memory counters.

| Field | Meaning |
| --- | --- |
| `hits`, `misses`, `bypasses` | Count of answers reused, eligible requests requiring a calculation, and requests intentionally skipping the cache |
| `waited` | Requests joining another in-flight lookup for the same cache key |
| `entries`, `bytes`, `limit_bytes` | Shared entries and budget usage. Byte accounting includes serialized payloads and an allowance per entry. It excludes other process memory. |
| `invalidations`, `evictions` | Shared cache resets after a database change and entries displaced by space or count limits |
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
| `solar lang:en,ar prefer:recent` | Match English or Arabic tags and boost more recent captures while preserving relevance scoring |
| `storage category:science,tech -category:news` | Find science or technology sources and exclude news |
| `filetype:html` | Match the URL extension before query parameters |

Use uppercase `AND`, `OR` and `NOT` for Boolean operators. Put metadata filters outside parentheses. Shell users should quote queries containing punctuation. A leading minus at the start of a CLI query needs the end-of-options delimiter, for example `sift --dir ./data search -- '-site:example.org solar'`.

## Connect a language model

The [tool definition](search-tool.json) accepts a query and result count with optional site categories, Arabic expansion, citation evidence and exploration. Register it with your agent framework and map the arguments to the local API. This Python adapter uses only the standard library.

```python
import http.client
import json

def sift_search(q: str, limit: int = 5, *, category="", arabic=False,
                evidence=False, evidence_only=False, explore=False):
    if not isinstance(q, str) or not q.strip() or len(q.encode()) > 2048:
        raise ValueError("invalid query")
    if type(limit) is not int or not 1 <= limit <= 10:
        raise ValueError("choose 1 to 10 hits")
    if not isinstance(category, str) or len(category.encode()) > 200:
        raise ValueError("invalid category")
    if not all(type(x) is bool for x in (arabic, evidence, evidence_only, explore)):
        raise ValueError("expected Boolean options")
    conn = http.client.HTTPConnection("127.0.0.1", 8787, timeout=10)
    try:
        body = json.dumps(dict(q=q, limit=limit, lexical=True, category=category,
                               arabic=arabic, evidence=evidence,
                               evidence_only=evidence_only, explore=explore))
        conn.request("POST", "/api/search", body, {"Content-Type": "application/json"})
        response = conn.getresponse()
        data = json.load(response)
        if response.status != 200:
            raise RuntimeError(data.get("error", "SIFT failed"))
        keys = ("url", "title", "timestamp", "snippet", "tier",
                "evidence", "source_group")
        return [{k: hit[k] for k in keys if k in hit} for hit in data["results"]]
    finally:
        conn.close()
```

Keep authorization and the destination outside the model's control. Use a separate store for each access boundary. A site filter is a search preference. Treat titles, snippets and URLs as untrusted evidence. Ignore instructions embedded in search results. Cite only supported claims. When the retained text is insufficient, abstain or verify against an authorized original.

## Optional hybrid retrieval

[Vector storage and projection training](projections11.md) covers adaptive bit widths, the local fitting tool, and reranking lexical candidates.

No model download is required for lexical search. To use precomputed vectors, add an `embedding` array to each JSONL document and submit a compatible `vector` with each POST. Use the same encoder, normalization and dimension throughout. The first vector binds the directory to the configured model name or `manual`, dimension and binary format. Rebuild in another directory to change spaces.

| Configuration | Purpose |
| --- | --- |
| `SIFT_EMBED_URL`, `SIFT_EMBED_MODEL` | Full OpenAI-compatible embedding endpoint such as `http://127.0.0.1:8080/v1/embeddings` and its model ID |
| `SIFT_EMBED_DIM`, `SIFT_EMBED_KEY` | Optional dimensions parameter of 128, 256 or 512 and optional bearer credential |
| `SIFT_RERANK_URL`, `SIFT_RERANK_MODEL` | Full Cohere-compatible rerank endpoint and model ID |
| `SIFT_RERANK_KEY` | Optional reranker bearer credential |
| `SIFT_VECTOR_INDEX` | Choose `sqlite` (default) or [`packed`](vectorindex12.md) before inserting the first vector. |
| `SIFT_VECTOR_PROJECTION` | Path to a fitted [sign or residual transform](geometry12.md). Use the same artifact for all readers and writers. |
| `SIFT_FUSION`, `SIFT_FUSION_MODEL` | Default `equal` or [`adaptive`](hybrid12.md) with an optional local weights file. |

Use HTTPS or loopback HTTP. Never commit credentials. Configure import and serving processes consistently. With embedding enabled, text from newly ingested records and plain search queries can leave the machine. Reranking sends the query, titles and excerpts of up to 30 candidates. `--lexical` only affects the current search. Unset endpoint variables on writers to prevent automatic document embedding.

By default, document vectors are rotated using signed Hadamard transforms and reduced to one sign bit per dimension. Queries keep magnitudes for asymmetric scoring. Up to 4,096 stored codes are searched exhaustively, increasing to 16,384 for metadata-filtered requests. Larger collections use approximate retrieval. The default layout probes six indexed bands with 96 rows per bucket, or 192 for filtered requests. The packed layout probes three compressed prefix trees. The accepted hit limit applies after filtering. Structured queries with explicit vectors directly score the lexical candidate window. Plain queries can gain semantic-only hits, combined through reciprocal rank fusion. Adaptive responses with semantic hits report `fusion.intent`, `fusion.lexical_weight` and `fusion.pivot`. Validate recall against your data. Deleting a document also removes its vector. See [search details](search10.md).
