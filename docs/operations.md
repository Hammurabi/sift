# Running SIFT

## A store belongs to one directory

Every command takes `--dir PATH`. SIFT creates the directory when opening a writer. Choose a private, writable directory on a local disk. The database is `sift.sqlite3`. SQLite creates its journal, shared memory and WAL beside that file. Pages, term positions, binary vector codes, suppression rules, crawl queue and timers are in the database. No background service, database daemon or cloud account is required.

Use separate directories for collections with different owners, trust levels, model spaces or retention rules. Keep private corpora outside the source tree. Avoid network filesystems for a WAL database. Run one crawler per directory. The HTTP service can keep serving while another process imports or removes documents. Requests already executing may finish against the prior snapshot.

```sh
sift --dir ./sift-data init --budget-bytes 1000000000000
sift --dir ./sift-data stats
sift --dir ./sift-data maintain
sift --dir ./sift-data check
```

The default is 1 decimal TB. The supported range is 16 MiB through 2 decimal TB. Explicit changes persist. Stop writers before resizing. A reduction that cannot fit the existing main file fails. To back up a store, stop all processes and copy the entire directory to a private destination with room for another copy. A live copy of the main file alone can miss committed WAL data.

### What the limit covers

The main SQLite file is capped at 70% of the operating budget by page count. This includes every index, the frontier and auxiliary tables. The rest provides space for WAL, filesystem costs and maintenance. Under pressure, SIFT compares incoming quality against the weakest retained record with a cost penalty. A small improvement threshold avoids repeated replacement. The score uses an estimated byte cost. It does not measure the exact size of individual FTS postings.

A write at high pressure can evict a page, return a full signal, or stop the current import. A failed transaction can roll back its entire batch. Existing batches stay committed. Long-lived readers can delay checkpoints. A bounded merge and incremental vacuum run with `maintain`. Inspect actual bytes, the free disk and SSD writes after sustained updates. **For an absolute physical limit use a dedicated volume or filesystem quota.** SQLite's main database limit does not cap every transient WAL write. Do not promise a fixed number of pages.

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

The importer accepts plain or gzip-compressed WET and JSONL. Limits include 512 KiB per imported body, a 4 MiB JSON row, 4 GiB expanded per file and 128 documents or about 2 MiB per batch. Check rejection counts. A malformed stream can fail after earlier batches have committed. Replaying a URL replaces its current record unless an older capture would supersede a newer one. Exact normalized bodies across URLs are deduplicated. URL fragments are dropped. Query parameter order is preserved.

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

Keep the archive separate from public-serving data. WET provides extracted text, URL and capture metadata. A first line can stand in for a missing title. Boilerplate, truncated pages and obsolete claims can occur. The archive lacks complete HTTP and HTML publication directives. Apply exclusions and revalidate relevant pages and source rights before publishing. Follow [Common Crawl's download guidance](https://status.commoncrawl.org/). For bulk jobs, stream individual WET files through the local importer and track completed inputs. This release does not promise an unattended, exactly-once backfill of an entire snapshot.

### Live collection

```sh
sift --dir ./live crawl https://example.org/ --limit 20 --workers 4 --delay-ms 2500
sift --dir ./live crawl --limit 100 --refresh-hours 168
```

Replace the example with permitted public sites. Supply a descriptive identity with contact information using `--user-agent 'SkimBot/0.1 (+https://your-domain.example/crawler)'`. Coordinate a single crawler process per store. Bots on separate stores cannot share politeness timers.

Skim accepts default-port public HTTP and HTTPS pages, plain text, sitemaps, RSS and Atom. It bounds decoded responses and follows redirects through the same destination checks. It checks robots rules, site and IP gates, honors crawl directives, schedules retries, and uses ETag or Last-Modified validators where available. It does not execute scripts, solve challenges or extract PDF contents. HTML extraction uses a bounded DOM. JavaScript-only pages and non-UTF-8 sites may yield poor results.

Use `--max-depth`, `--max-queue` and `--limit`. The latter counts URL jobs. Redirects, failures and validation requests affect throughput. Robots requests are additional. Each run stops at the limit, on storage pressure, or when no work is ready. Run again with no seeds to resume. The queue includes future revisits. Set its size for the number of origins and pages you can actually refresh.

### Recrawl policy

Skim gives clean document and article URLs a head start of up to 30 minutes. It samples at most four low-priority links per parent to limit pagination and calendar traps. The scheduler honors retry deadlines and site gates. The default refresh interval starts at seven days. Each unchanged body or HTTP 304 doubles the next interval. A changed body halves it. Intervals stay between one quarter and eight times the base, or 42 hours to 56 days by default. Repeated runs of `crawl` process work when it becomes due. The web server never initiates a crawl.

### PageRank updates

After a crawl or an import with links, run `sift --dir ./live rank --iterations 20`. Use `sift --dir ./live inspect https://example.org/` to inspect indexed page signals. Only followed links between indexed pages contribute to the graph. The crawler respects its discovery limits independently from link extraction. For scoring details, examples and upgrade behavior see [Ranking and exploration](ranking.md).

## Removal and recovery

```sh
sift --dir ./live remove https://example.org/withdrawn
sift --dir ./live unblock https://example.org/withdrawn
```

Removal drops searchable fields, ranking data and the queued URL, and denies subsequent imports of that canonical URL. Unblock only permits future ingestion. Other URLs, backups and previously served responses may still contain copies. A logical delete is not secure erasure. After a power loss reopen the store, run `check` and inspect its output before resuming ingestion. Stop writers on errors. Preserve the entire directory before attempting recovery.
