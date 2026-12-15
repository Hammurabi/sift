# Running SIFT

The native binary is self-contained. See [LAN access and the optional Linux container](deployment.md) for serving other computers, mapping storage and boot behavior.

## A store belongs to one directory

Every command takes `--dir PATH`. SIFT creates the directory when opening a writer. Choose a private, writable directory on a local disk. The database is `sift.sqlite3`. SQLite creates its journal, shared memory and WAL beside that file. Pages, term positions, binary vector codes, suppression rules, crawl queue and timers are in the database. The foreground process coordinates all background workers. Continuous Balanced reuses compiler processes across changed ranges and keeps its derived files under `atlas-live` next to the database. No external server or account is required.

Use separate directories for collections with different owners, trust levels, model spaces or retention rules. Keep private corpora outside the source tree. Avoid network filesystems for a WAL database. Run one crawler per directory. The HTTP service can keep serving while another process imports or removes documents. Requests already executing may finish against the prior snapshot.

```sh
sift --dir ./sift-data init --budget-bytes 1000000000000
sift --dir ./sift-data stats
sift --dir ./sift-data maintain
sift --dir ./sift-data check
```

The default is 1 decimal TB. The minimum is 16 MiB. The maximum depends on the SQLite page size. A new 3 TB store uses ordinary 4 KiB pages. See [Balanced storage and memory](continuous.md#storage-and-memory) for details. Explicit changes persist. Stop writers before resizing. A reduction that cannot fit the existing main file fails.

### Scheduled Atlas search

Use `--balanced` on a new collection to enable shared source storage, incremental Atlas generation and automatic resident or disk-backed search. The service runs a pass at launch, then uses `--snapshot-interval` (default `1h`) as a scheduling target. A growing queue can trigger an earlier pass. Use `--snapshot-workers` to limit parallel compilation. Set `--snapshot-timeout` for the worker deadline per modified range (default `2m`). A one-shot `atlas refresh` uses the same publication lock. Run `--compact-atlas atlas refresh` to merge fragmented ranges manually. Run `check` on a quiet store to verify published file checksums and corpus counters. [Example and recovery](continuous.md)

### Snapshot and restore

```sh
sift --dir ./web backup /mnt/backups/web-2026-12-15
sift --dir /mnt/backups/web-2026-12-15 stats
sift --dir /mnt/backups/web-2026-12-15 check
```

Use a new destination under an existing private directory, preferably on a separate device. The online backup copies one committed SQLite snapshot, including committed WAL data, queue state, removal rules and the last recorded write history. The copy has no running collector. For a standard Balanced store it includes the compressed sources and clears derived Atlas publication records. Run `atlas refresh` on the copy or start the service to regenerate those files.

For a [snapshot-swap collection](snapshot20.md#storage-policy-and-compatibility), the published Atlas files are primary data. Backup takes a shared publication lock and copies the files named by the manifest. Retry if a publication is in progress. The backup clears reservations for staging files it did not copy. Retain the original crawl if you need to re-index complete bodies. Existing 0.19a directories retain the 50/50 budget split on upgrade. Fresh 0.20a directories use one shared budget. Never open a store containing 0.20a frames with an older writer.

Back up the entire collection before upgrading and use a single writer version. Existing 0.17a stores keep their original fallback postings. New 0.18a Balanced directories use [searchable document groups](continuous.md#searchable-compressed-documents). New Atlas runs require an updated reader. SIFT runs SQLite's `quick_check` and publishes `sift.sqlite3` only after flushing and closing the output. Existing destinations are refused. An interrupted attempt may leave a `snapshot.partial` file. Discard that incomplete directory after inspecting it and retry with a new path.

Allow space for a full copy, including free database pages, outside the source budget. Schedule snapshots during quiet periods. Writers can continue while a snapshot holds an old generation, which can prevent WAL reuse. The copy checks source pressure between batches and aborts above the usual 90% threshold. On a very busy store, stop the collector before retrying. Copying only the main file of a live store can omit committed data.

To restore, keep the original store untouched. Stop writers, copy the complete backup directory to a fresh working directory, run `check` there, and point `--dir` at the verified copy. Preserve any newer removal requests separately and replay them before serving a restored store.

### Upgrade and consolidate

Stop all processes and back up the directory before the first writer open with 0.12. Opening the directory with `serve`, `check` or `pack` can upgrade it to schema 9. Upgrade every reader before resuming writes. Existing segments stay readable in place. To downgrade, restore the backup.

```sh
sift --dir ./sift-data pack
sift --dir ./sift-data check
sift --dir ./sift-data stats
```

Automatic collection seals batches in the background as part of indexing and maintenance. The explicit `pack` command also consolidates small stores and migrates existing terms without fetching the original pages. Allow working space for the old and new versions of each run. See [thresholds and recovery](index.md#packing-an-existing-directory).

Existing 0.6 through 0.11 directories support read-only search before migration. `pack` can resume after interruption. Confirm `index.legacy_segments`, `index.pending_documents` and `index.stale_documents` are all zero on a stopped store. Display copies are converted on new or changed records. The `check` command decodes display copies in addition to validating the positional index.

### What the limit covers

The main SQLite file is capped at 70% of the operating budget by page count. It contains the mutable index, frontier, auxiliary tables and any compressed source journal. With Balanced, the publisher can use up to 20% for Atlas files and compiler workspace, subject to current free budget. Keep space for WAL, filesystem costs and maintenance. Under pressure, SIFT compares the incoming record with a shortlist of low-utility records. A small improvement threshold avoids repeated replacement. The score uses an estimated byte cost. It does not measure the exact size of individual postings.

At high occupancy, an incoming record can displace up to eight less useful pages if the estimated gain justifies the combined cost. A failed admission leaves existing records intact. Automatic collection skips low-utility candidates and continues. The manual importer can stop on a full signal. When the database and sidecars exceed 90% of the budget, automatic collection pauses and tries to checkpoint the WAL. A failed transaction can roll back its entire batch. Existing batches stay committed. Long-lived readers can delay checkpoints. `maintain` does bounded consolidation and a passive checkpoint under normal conditions. It leaves free pages available for reuse. Under pressure it requests a truncating checkpoint. Inspect actual bytes, the free disk and SSD writes after sustained updates. **For an absolute physical limit use a dedicated volume or filesystem quota.** SQLite's main database limit does not cap every transient WAL write. Do not promise a fixed number of pages.

### Capacity and discovery models

The writer samples small windows of newly indexed bodies into a 64 KiB session-local frequency sketch. Once it has enough observations, familiar wording can reduce admission value by up to 20%. The ranking delivered to search clients keeps the original quality score. When space is tight, the writer sorts up to 32 eviction candidates again using their current PageRank and SEO. The base utility is `(adjusted quality + 0.05) / sqrt(estimated bytes)`. The protection multiplier is `1 + 0.35 × PageRank + 0.10 × SEO` for these candidates. It affects replacement only.

Continuous discovery uses up to 4,096 tagged buckets, grouped by origin, first path directory and presence of a query string. It learns the fraction of successful new captures and changed revisits, along with decoded response size. A smoothed estimate favors productive URL families. Only eligible new discoveries receive the adjustment. Existing retry deadlines, sitemap hints, robots decisions and host limits still apply. Skim saves family counters in batches and restores them on restart. Optional `--learn-misses` feedback uses temporary hashes of words from unsuccessful searches in the same process. [Scheduling, privacy and storage](crawler11.md)

### Choosing what to store

Use [Impact](impact12.md) to choose the searchable terms and the saved passage independently. With `SIFT_IMPACT_POSTINGS_BYTES=0`, `--impact` keeps every lexical position. A small `--display-budget-bytes` can still remove a sentence needed by `--evidence-only`. Test with your own citation queries before reimporting a collection. [Measured tradeoffs](release12.md#retained-evidence)

```sh
sift --dir ./papers init --compact-urls
sift --dir ./papers --display-budget-bytes 512 import papers.jsonl --direct-pack
sift --dir ./papers check
```

These three options are independent.

* **URL prefixes.** Set `init --compact-urls` when creating a directory. The document table and its unique index reuse an exact prefix for eligible URLs, usually the scheme, host and first directory. Search, links, queue and removal requests use original canonical URLs. This can cost more space on collections with many unrelated hosts. Check `stats.compact_urls`. An existing plain store cannot be switched in place.
* **Display text.** A new 0.18a Balanced collection keeps a complete searchable source and skips display tier selection. For the other storage policies, `--display-budget-bytes N` accepts 64–2,097,152. Set it on each writer that should use it. For an automatic tier, SIFT prices the encoded title and body against `N × (0.5 + quality) × novelty`. It tries full text and a passage of up to 1,536 bytes. When these exceed the allowance, SIFT estimates a shorter passage from the measured byte cost and ends it at a complete word where possible. It can fall back to a compact summary. The target is soft and excludes postings, URL, metadata, SQLite and later grouping. Explicit tiers win. Reprocessing unchanged pages with a changed policy can change the stored excerpt. The ordinary writer retains positions from the entire indexed text. [Discovery](density.md) can omit positions. Shorter copies can leave fewer hits eligible for `--evidence-only`.
* **Direct packing.** Large files and WET batches can now take this path automatically. Force `--direct-pack` after `import` or `seed`, or on automatic mode for WET ingestion. Set `--staged` to opt out of automatic selection. See [the thresholds and measurements](release11.md#bulk-ingestion). A temporary in-memory FTS table supplies token positions before publication. This can save disk writes at the cost of extra temporary memory and more small segments. Measure the entire import and final consolidation on your data.

## Memory budget

```sh
sift --dir ./web --ram-mb 4096 stats
sift --dir ./web --ram-mb 4096 --query-cache-mib 64 serve
```

Set `--ram-mb N` on each launch. One unit is 1 MiB. The alias `--ram-mib` has the same meaning. The default is 1,024 and the accepted range is 32 through 1,048,576. The budget belongs to one process. Opening two processes with 4,096 each gives each one its own plan.

With `--balanced`, the mutable components below share half of the usual pool. The HTTP cache keeps its separate cap. SIFT targets 40% for Atlas readers and divides a 10% planning share, capped at 512 MiB, among reusable compiler processes with a floor of 32 MiB each. Check `atlas_reader.disk` on `/api/stats` to see if the reader loads postings on demand. [Balanced memory behavior](continuous.md#storage-and-memory)

| Use | Share of target | How the engine divides it |
| --- | ---: | --- |
| SQLite page caches | 30% | Estimated connection slots, 16 KiB to 1 GiB per connection |
| Memory-mapped reads | 12% | Connection slots, up to 1 GiB each |
| Score intervals and segment routes | 12% + 6% | Across readers, allocated as needed |
| ID maps, dictionary pages | 5% + 5% | Across readers |
| Shared passage placements, scoring | 2% + 2% | Across readers |
| Decoded token frames | Up to 1% | Across readers, up to 4 MiB each. Disable with `--no-display-cache`. |
| Packing buffer | 8% | One active packer, up to 32 MiB |
| HTTP responses | Up to 5% | Smaller of the requested cache and this share, in whole MiB |

SIFT avoids preallocating the full allowance. Some components hit their caps before others. The manual import batch and the threshold for in-memory [PageRank](ranking.md) also scale with this setting. `stats` reports the calling process's `memory` plan. Inspect `runtime.memory` for the automatic service. The HTTP stats endpoint also reports the current server's result-cache usage.

**Tokenizer memory.** The first use of token compression, a compressed document or a Qwen4 context calculation loads a shared read-only dictionary. Allow about 7 MiB for its decoded package, offsets and rank lookup slots, plus about 3 MiB per language for entropy tables and temporary memory during initialization. This fixed cost sits outside the variable cache percentages. A process that never uses these paths does not allocate the tables.

**Allow headroom.** SQLite's page cache setting is advisory. Mapped bytes may never become resident. Decoded postings, HTTP buffers, thread stacks, model calls, temporary data, filesystem cache and the separate browser can add memory beyond these budgets. For a strict ceiling, use an OS or container limit above the working target and check peak RSS during an import.

## Write pacing

```sh
sift --dir ./web --ram-mb 4096 --wal-mib-per-hour 512
```

The example budgets about 512 MiB of SQLite write-ahead log payload per hour across automatic collection workers. The default of zero records activity without rate limiting. Automatic mode checks [SQLite page writes](https://sqlite.org/c3ref/c_dbstatus_options.html#sqlitedbstatuscachewrite) after work and drains the measured debt at the configured rate. When more than a minute of allowance is outstanding, SIFT holds new fetches, archive objects and scheduled maintenance. Search and pending responses can finish. Disk-pressure recovery takes priority.

An in-flight archive object can exceed the allowance by a large amount. Lower `--seed-workers` to limit bursts. SIFT saves counters and outstanding debt in the existing service heartbeat and on graceful shutdown. Restart with the same pacing flags. Offline time drains debt at the previous rate without banking unused capacity. An abrupt exit can lose work since the last successful heartbeat. If measurement fails SIFT logs a warning, briefly backs off and retries. The rate applies only to measured writes.

Inspect `runtime.write_pacing` through `stats` or `/api/stats`.

| Field | What it measures |
| --- | --- |
| `wal_page_bytes`, `lifetime_wal_page_bytes` | Measured SQLite page writes during this run and across recorded runs |
| `input_bytes`, `lifetime_input_bytes` | URL, title and text UTF-8 bytes committed for new and updated pages |
| `wal_bytes_per_input_byte` | This run's WAL payload divided by accepted input, including overhead from setup, queue management and maintenance. Empty input yields `null` |
| `debt_bytes`, `wal_bytes_per_second` | Outstanding work and effective drain rate |
| `paused`, `available` | Whether new work is paused and whether WAL sampling is available |
| `device.host_bytes_per_wal_byte` | Optional whole-device host writes divided by this run's measured WAL payload, including unrelated processes |

The counter excludes manual commands, control heartbeats, checkpoints, filesystem metadata and SSD-internal copying. A WAL file can be reused at the same size many times. Its size alone cannot tell you how much has been written.

### Planning for drive endurance

```sh
sift --dir ./web --ssd-tbw 1200 --ssd-written-tb 200 --ssd-target-years 10 --ssd-write-budget-gb-day 100
```

For automatic collection, SIFT takes the lower of the daily target and the remaining rated TB written divided over the requested years. All TB and GB inputs are decimal. In the example, 1,000 TB left over 10 years is about 274 GB/day, so the 100 GB/day target wins. Half is reserved for unmetered work. Rounding down gives a WAL allowance of **1,986 MiB/h**. An explicit positive `--wal-mib-per-hour` can reduce it further. Below 1 MiB/h, the effective rate retains fractional bytes per second. Supply current drive usage again when restarting.

On Linux, add `--ssd-device nvme0n1` using the actual device name without `/dev/`. SIFT samples the kernel's sector-write counter at intervals of at least five seconds. Inspect `runtime.write_pacing.device` for host bytes since startup and counter availability. With a daily target, excess writes on that device can also pause automatic collection. All applications on that device contribute. If the counter becomes unavailable, WAL accounting continues. Device counters measure host writes and cannot predict flash wear. Manual commands, in-flight jobs and restarts can exceed these targets.

### Keeping writes low

- Run `serve` when you only need to search. In automatic mode an idle heartbeat renews about every 15 seconds. The collector samples changes every three seconds.
- Let normal maintenance reuse free pages. Avoid scheduling repeated `pack` commands. Explicit consolidation can rebuild segments and reclaim space even when a few changed documents caused the work.
- The live crawler groups ready completions into transactions. The ranker skips identical scores. A large manual rank rebuild may need disk scratch space. Use the bounded automatic refresh for routine updates.
- Measure host bytes written from the drive's own counters before and after a representative week. Include the busiest import day. Compare average daily writes against the remaining rated host writes divided by your desired days of service. Count other software using the drive too. A write rating cannot predict the date a device will fail.

See the [write test](performance.md#write-volume) for a controlled update workload.

### Low-write mode and integrity sampling

```sh
sift --dir ./web --emergency-free-bytes 150GB --integrity-interval-secs 3600
sift --dir ./web --emergency-read-only
```

The first command pauses new automatic work when the remaining **SIFT storage budget** falls below 150 GB. It measures the database, WAL and SQLite sidecars. Check physical filesystem free space separately. Set the reserve above 10% of the budget to pause before normal pressure recovery. The threshold defaults to zero. The service still writes startup metadata and heartbeats, accepts stop requests and can finish in-flight work. Manual commands remain independent. Inspect `runtime.write_pacing.reserve_hit`. New work can resume after headroom returns.

The second command is a separate launch for emergencies. It opens an existing store for HTTP search only, without creating a collector, applying upgrades, changing the budget or updating the lease. Stop any existing collector first. SQLite may need access to shared-memory sidecars. Use Ctrl+C or the process manager to stop this listener. The runtime record describes the last collector.

Automatic mode probes the live counter table on first use and then every 86,400 seconds by default. Each probe compares empty/nonempty flags for documents, blocks and the queue and reads up to 16 consecutive document IDs, decoding available display text. The next probe continues from the saved cursor. The three-second service polling interval limits the shortest useful cadence. `runtime.integrity` records the last result. A failure pauses new work and retries the same range at the next interval. Inspect the service log, stop writers, preserve the directory and run `check`. Setting the interval to zero disables new probes and preserves a prior failure. These samples cannot validate all postings or guarantee detection of corruption.

## Search several collections

The optional coordinator uses Python 3.9+ and the standard library. It sends the same query to independent SIFT nodes. Use this for separate language collections, a topical archive and a live index, or shards on different machines. Choose endpoints that are authorized to receive the query.

```sh
python3 -I tools/federate.py --node live=http://127.0.0.1:8787 \
  --node archive=https://archive.example --timeout 2 --limit 10 "grid storage"
```

Set `SIFT_NODE_LIVE_KEY` or `SIFT_NODE_ARCHIVE_KEY` in the coordinator's environment when a node expects its own `SIFT_API_KEY`. Each credential goes only to its named origin. Use HTTPS through a trusted reverse proxy for remote credentials. Plain HTTP accepts loopback and private IPv4 destinations and transmits credentials in clear text. The coordinator ignores proxy environment variables and declines redirects.

Up to 16 nodes receive concurrent POST requests to `/api/search`. The shared network deadline defaults to three seconds. The coordinator requests three times the final limit from each node, capped at 100. `--category`, `--lang` and `--lexical` pass through to all nodes. Each response is limited to 2 MiB.

Each URL earns `1 / (60 + rank)` once per node, starting at rank one. The coordinator compares URLs after normalizing the host, default port and empty path and dropping fragments. It keeps paths and queries distinct. Fused hits report `rrf`, per-node `ranks` and the `source` of the best-ranked hit. A local score belongs to its source. Overlapping replicas can overweight repeated content, so select independent collections when possible.

Check `partial`, `responded` and `errors` before relying on a result. One successful response, even an empty one, gives exit code zero. If every node fails the command returns JSON and exits with code one. The coordinator only merges search results. Collection, replication and backup remain local to each node.

## Automatic collection

```sh
sift --dir ./web --max-storage 2TB --seed-workers 8 --crawl-workers 64
```

Keep the process running. The search interface is available while the index fills. Skim starts as soon as the first batch of URLs arrives. The UI and `sift --dir ./web stats` report progress. From a second terminal use `sift --dir ./web stop` to request shutdown. Wait for the first process to exit before resizing the store or restarting. Configure your OS service manager separately if you want startup after a reboot.

### Website seeds and restarts

The [built-in starter list](../seeds/starter.txt) contains 71 public URLs. On the first automatic launch of an empty directory, SIFT registers them alongside the Common Crawl URL index. A previous service, saved websites, indexed pages, existing queue, explicit starting URLs, custom lists, `--no-seed`, `--no-crawl` or WET-only collection suppress the implicit list. Use `--starter-sites` to request it explicitly or `--no-starter-sites` to turn it off. `--no-seed` disables the archive pass and still allows explicit websites.

```text
# websites.txt
arxiv.org
https://www.nasa.gov/science/
https://www.rust-lang.org/
```

```sh
# Register offline, inspect the counts, then start live collection.
sift --dir ./custom seeds websites.txt
sift --dir ./custom seeds
sift --dir ./custom --no-seed
```

Alternatively run `sift --dir ./custom --no-seed --seed-list websites.txt`. Repeat the flag to load several lists. With the same directory you can omit the files on restart. If you pass a file again, it must be readable. New entries are added. Removing a line leaves existing schedules intact. To withdraw a page explicitly, use [remove](#removal-and-recovery).

Use one public HTTP(S) URL per line. Bare hosts use HTTPS. Blank lines and lines beginning with `#` are ignored. Each UTF-8 file may be up to 8 MiB. A registration accepts up to 256 files and 100,000 entries including explicitly supplied starting URLs and any included starter list. A malformed line rolls back the registration. The crawler applies its usual public network checks, robots rules and delays.

`new` counts first-time registrations. `queued` counts actual additions on this call. `registered` includes previously handled entries. `waiting` counts pending websites outside the bounded frontier. See `site_seeds` in stats. Waiting entries get priority over discoveries as space opens. Use the intended queue capacity when registering offline with `seeds --max-queue N`. Starting with a limit below the existing queue size returns an error.

SIFT commits each queue admission and its consumed marker together. Only a 128-bit key remains in the seed registry after admission. Repeating the same list or automatic `--start-url` cannot reset a deadline or resurrect a retired seed. Normal recrawls and rediscovery can still visit a site. A crash can replay an unfinished request. No command promises exactly one network fetch.

### Choose the first pass

Use a different directory for each example. These commands make outbound requests.

```sh
# Default. Start with bundled websites, sample the URL index and keep crawling.
sift --dir ./web

# Sample 12 CCI shards and import 10 WET files. Share 4 transfer slots.
sift --dir ./mixed --seed-source both --cci-files 12 --seed-files 10 --seed-workers 4

# Use just the supplied URLs and any saved schedules, skipping Common Crawl.
sift --dir ./custom --no-seed --start-url https://example.org/

# Import and search two WET files while live fetching is paused.
sift --dir ./archive-only --seed-source wet --seed-files 2 --no-crawl

# Open a collection for search alone, with all automatic work off.
sift --dir ./web serve
```

The initial selection is stored on the first automatic run with seeding enabled. Subsequent invocations use that selection even if you change the requested source or counts. To use another plan, start a separate directory. `init`, `import`, manual `seed`, `crawl` and `serve` do not create an automatic plan. Prior manual imports have no automatic file checkpoints. Use `--no-seed` on an existing collection to keep using its queue without starting or resuming an archive pass.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--seed-source` | `cci` | `cci` for URL discovery, `wet` for extracted text with a small live sample, `both` for the two sources |
| `--cci-files` | 0 | Number of CCI shards to sample. Zero selects all available shards. |
| `--cci-urls` | 128 | Maximum eligible URLs per shard, from 1 to 65,536. The queue may admit fewer. |
| `--seed-files` | 0 | WET files to stream with `wet` or `both`. **Zero selects the whole multi-terabyte WET collection.** |
| `--seed-workers` | 4 | 1–16 concurrent archive jobs across both sources. New transfers are staggered by a second. |
| `--crawl-workers` | 16 | 1–256 simultaneous live origins. Workers start on demand and are reused. Robots checks, shared addresses, response times and the queue can reduce actual concurrency. |
| `--search-workers` | 4 | 1–32 HTTP workers on `--bind 127.0.0.1:8787` by default |
| `--max-queue`, `--max-depth` | 100000, 6 | Maximum retained schedules and depth of link discovery |
| `--query-cache-mib` | 8 | Total in-memory budget for [HTTP search results](api.md#http-result-cache), 0–256 MiB. Also works with `serve`. |
| `--delay-ms`, `--refresh-hours` | 2000, 168 | Minimum spacing at one site and base revisit time |
| `--no-crawl`, `--no-seed` | Off | Independently pause live fetching or archive work during this run |
| `--start-url` | None | Repeat for explicit public starting points. Existing timers survive. |
| `--seed-list FILE` | None | Register a UTF-8 list. Repeatable. Alias `--seed-websites`. |
| `--starter-sites`, `--no-starter-sites` | Automatic | Include or suppress the bundled list. Choose at most one. |
| `--rank-interval-secs` | 21600 | Automatic graph update interval. Zero disables this timer. |
| `--maintenance-interval-secs` | 900 | Interval for bounded consolidation and checkpointing. Zero disables this timer. |

Worker limits, pauses and timers are runtime options. Repeat custom settings at every launch. The disk budget persists. `--max-storage 2TB` and `--budget-bytes 2000000000000` set the same budget. Whole numbers with decimal or binary suffixes are accepted within the supported range.

### What one pass covers

SIFT reads the static CDXJ and WET manifests for [November 2026](https://www.commoncrawl.org/blog/november-2026-crawl-archive-now-available) over HTTPS. It orders paths by BLAKE3 hash and stores a fingerprint and one completion bit per selected object. A changed selection cannot reuse an older completion map. The last committed batches survive interruption. Only unfinished objects replay, and each record is checked again for duplicates, withdrawals and newer captures.

* **CCI** reads a prefix of up to 8 MiB compressed or 48 MiB decoded from each selected shard and offers at most one successful HTML URL per host in that shard. This is a biased sample of a host-sorted index. Completing a shard means completing its sample. It can add zero URLs when the queue is full, all the hosts are blocked or the prefix has no qualifying rows.
* **WET** streams text directly into bounded batches, releases the input buffers and leaves no WET files in the data directory. Up to eight URLs from a file can also enter the live queue while it is below one quarter of capacity. A WET record alone supplies no followed links for PageRank.
* Failed tasks back off and retry. Completed sources skip manifest downloads on restart. A transfer in progress at shutdown may be downloaded again. Search and live fetching can continue during archive outages.
* Skim waits when the queue is empty or all deadlines are in the future. Give an empty custom store a list or at least one `--start-url`. The process never repeats the entire archive to refill an empty queue.

An OS lock on `engine.sift.lock` prevents competing automatic collectors, manual `crawl` jobs and budget changes. Leave the file in place. A crash releases the OS lock. SQLite transactions keep network waits outside the writer lock. An explicit `serve` process can read the same index on a different listening address or port.

## Import

```sh
sift --dir ./sift-data import examples/pages.jsonl
sift --dir ./sift-data import articles.jsonl.gz --limit 10000 --tier passage
sift --dir ./archive import file.warc.wet.gz --format wet --tier compact
```

UTF-8 JSON Lines accepts one object per line. Only `url` and `text` are required. URLs must use HTTP or HTTPS without embedded credentials. Body is also accepted under `body`. Supply `lang` or `language`, a short `title`, optional `description`, `timestamp` in Unix seconds or `time` as RFC 3339, `quality` from 0 to 1, `tier` and optionally an `embedding` array. Use `time` or `timestamp`, never both. Timestamps without a supplied valid time default to ingestion time. Dates describe captures, which may differ from the publication date.

```json
{"url":"https://docs.example/grid","title":"Grid storage","text":"Solar energy storage shifts demand.","lang":"en","tier":"full","quality":0.9,"timestamp":1794240000}
```

The importer accepts plain or gzip-compressed WET and JSONL. Limits include 512 KiB per imported body, a 4 MiB JSON row, 4 GiB expanded per file and about 2 MiB per batch. A manual import batches up to half the numeric `--ram-mb` value in documents, clamped to 32–1,024 (default 512). Automatic WET import uses up to 128 documents per batch. Check rejection counts. A malformed stream can fail after earlier batches have committed. Replaying a URL replaces its current record unless an older capture would supersede a newer one. Exact normalized bodies across URLs are deduplicated. URL fragments are dropped. Query parameter order is preserved.

### Streaming and cleanup

For a remote Common Crawl bootstrap use `seed`. The response flows through a bounded gzip decoder and WET parser into SQLite transactions. The manifest and remote WET files never become local archive files. Stopping a job can leave earlier batches committed. Repeating an unchanged capture retains its document ID and updates the timestamp without replacing its postings, vectors or graph edges.

For a raw or gzipped WET stream on Unix-like systems use

```sh
sift --dir ./archive import - --format wet < segment.warc.wet.gz
```

By default a path supplied to `import` belongs to the caller. To consume and remove a disposable local WET file use

```sh
sift --dir ./archive import segment.warc.wet.gz --discard-wet
```

This opt-in applies only to regular local WET files. SIFT requires verified end of input, committed batches and a nonempty import without rejected, blocked or oversized conversions. Reaching a record limit, running out of space or encountering bad data preserves the local file. Inspect `discarded_wet` in the JSON report. An interrupted remote stream can be replayed. Archive removal does not erase the indexed text, URL, snippets or searchable terms.

### Common Crawl

```sh
sift --dir ./archive seed --files 1 --limit 10000 --input-mib 256 --seed pilot-a
sift --dir ./archive stats
sift --dir ./archive search 'energy lang:eng'
```

For HTTP 429 and 503, SIFT retries up to three times with backoff. Retry-After delays over two minutes stop the request. The seed command explicitly connects to [Common Crawl](https://www.commoncrawl.org/blog/november-2026-crawl-archive-now-available). It samples compressed WET objects in CC-MAIN-2026-47 using a deterministic hash of file paths. Changing the seed changes the sample. The compressed object budget includes the manifest. A row cap can stop the run partway through an object. Sampling files and then retaining prefixes can bias results. Responses require a declared length and a direct TLS connection. The command never follows archived links.

Keep the archive separate from public-serving data. WET provides extracted text, URL and capture metadata. A first line can stand in for a missing title. Boilerplate, truncated pages and obsolete claims can occur. The archive lacks complete HTTP and HTML publication directives. Apply exclusions and revalidate relevant pages and source rights before publishing. Follow [Common Crawl's download guidance](https://status.commoncrawl.org/). The manual `seed` command is a single, bounded sequential sample. `--files 10` selects at most ten objects in total. The automatic worker pool and completion map are separate.

### Live collection

```sh
sift --dir ./live crawl https://example.org/ --limit 20 --workers 4 --delay-ms 2500
sift --dir ./live crawl --limit 100 --refresh-hours 168
```

Replace the example with permitted public sites. Supply a descriptive identity with contact information using `--user-agent 'SkimBot/0.3 (+https://your-domain.example/crawler)'`. Coordinate a single crawler process per store. Bots on separate stores cannot share politeness timers.

Skim accepts default-port public HTTP and HTTPS pages, plain text, sitemaps, RSS and Atom. It bounds decoded responses and follows redirects through the same destination checks. It checks robots rules, site and IP gates, honors crawl directives, schedules retries, and uses ETag or Last-Modified validators where available. Thin HTML pages get a second pass for embedded structured content. You can enable [isolated JavaScript rendering](rendering.md) for remaining app shells. The browser is off by default. Skim skips PDF extraction, never tries to solve challenges and may miss non-UTF-8 content.

Use `--max-depth`, `--max-queue` and `--limit`. The latter counts URL jobs. Redirects, failures and validation requests affect throughput. Robots requests are additional. Each run stops at the limit, on storage pressure, or when no work is ready. Run again with no seeds to resume. The queue includes future revisits. Set its size for the number of origins and pages you can actually refresh.

### Live scheduling and throughput

In automatic mode, a page awaiting JavaScript holds its origin reservation while freeing the network worker. Use `--render-socket /absolute/path/worker.sock` for an isolated worker on Linux. Set `--render-workers 1` or `2` to cap concurrent contexts. These options also work after the `crawl` subcommand for a foreground run.

Automatic collection assigns at most one outstanding job per origin. When a fetch finishes, the coordinator can store the page and schedule another eligible origin while slower requests continue. The coordinator owns SQLite writes. Workers share client connections, robots policies and host and IP deadlines. The foreground `crawl` command retains its bounded batch behavior.

When many queued URLs belong to the same busy site, the scheduler inspects at most 1,024 due rows in a pass and remembers its place. It fetches full job metadata only for selected requests. After a restart the queue and persisted delays survive. The temporary scan position and outstanding work are reconstructed from the queue.

Open **Index statistics** to compare outstanding jobs with the worker limit. Watch **Jobs/s** and **new pages/s** together. A high fetch rate with few new pages can indicate revisits, duplicates or rejected pages. Both figures measure live collection and exclude archive records. The displayed live bytes per page divide the space used by all active database pages, including queue and graph data, by the number of indexed documents. They exclude the WAL and free database pages.

### Recrawl policy

Use `--news-refresh-minutes 30` in automatic mode or after `crawl` to cap the normal successful revisit interval for RSS, Atom, sitemap XML and pages published in the past 48 hours. The default of zero disables this override. Values from 5 to 1,440 minutes preserve retry schedules and site limits. See [discovery and revisits](crawl10.md).

New URLs can receive a head start of up to 30 minutes. Skim samples at most four low-priority links per parent to limit pagination and calendar traps. A small rank-four model combines origin, directory and URL shape to adjust future discovery priority. Sampled word sequences and SimHash give a hint that a story repeats earlier reporting. A similarity hint alone cannot remove a page. After three, six or nine browser renders without a gain in a family, Skim probes one in four, eight or sixteen eligible candidates respectively. A useful render restores the normal rate. Identical feed bodies can skip parsing at most three times in succession when the earlier discoveries fit.

The default revisit interval starts at seven days. Each unchanged body or HTTP 304 doubles the per-page interval. A change halves it. After four observations, automatic mode blends this history with a change-rate estimate for related pages. Intervals stay between one quarter and eight times the base, or 42 hours to 56 days by default. Change-rate estimates reset on restart. Queue deadlines, conditional request metadata and feed stamps persist. The scheduler honors retries and site gates. When the queue fills, Skim can retire an unproductive schedule. Manual `crawl` handles a bounded set of jobs. Use `serve` for search alone.

### PageRank updates

Automatic mode refreshes a bounded link graph every six hours by default. To rebuild the whole stored graph, pause automatic collection and run `sift --dir ./live rank --iterations 20`. Use `sift --dir ./live inspect https://example.org/` to inspect indexed page signals. Only followed links between indexed pages contribute to the graph. The crawler respects its discovery limits independently from link extraction. For scoring details, examples and upgrade behavior see [Ranking and exploration](ranking.md).

## Removal and recovery

```sh
sift --dir ./live remove https://example.org/withdrawn
sift --dir ./live unblock https://example.org/withdrawn
```

When a live response requires removal, SIFT records a compact URL fingerprint even if the page has yet to be indexed. Imports check it before writing so an old archive cannot immediately restore that page. A permitted successful live fetch can clear its fingerprint. A saturated fingerprint bucket conservatively requires live verification for all matching imports.

The explicit `remove` command drops searchable fields, ranking data and the queued URL, and denies subsequent imports of that canonical URL. Unblock only permits future ingestion. Other URLs, backups and previously served responses may still contain copies. A logical delete is not secure erasure. After a power loss reopen the store, run `check` and inspect its output before resuming ingestion. Stop writers on errors. Preserve the entire directory before attempting recovery.
