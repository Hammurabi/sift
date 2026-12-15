# Continuous Atlas Balanced in SIFT 0.17a

Use one executable and one directory. The crawler, HTTP listener and refresh scheduler run under the same command. The only other process is a temporary compiler launched by SIFT. No Python job, operating system timer or separate search endpoint is required.

~~~sh
cargo build --release --locked --bin sift
S=./target/release/sift
"$S" --dir ./web --balanced --ram-mib 4096 --max-storage 3TB --snapshot-interval 1h --snapshot-timeout 2m
~~~

This command makes outbound requests. With the default settings the service listens on [127.0.0.1:8787](http://127.0.0.1:8787/), starts with the public seed list, and continues following and revisiting pages. A separate supervisor can restart the foreground process after an outage. Restart with the same directory and repeat your run-time options.

| Setting | Default | Meaning |
| --- | --- | --- |
| `--balanced` | Off for new stores | Enables the Atlas source journal, scheduled compiler and Balanced retention policy. The journal persists. Use the same flag on subsequent starts. |
| `--snapshot-interval` | `1h` | Start a pass at launch, then target this time between pass starts. A pass never overlaps its predecessor. |
| `--snapshot-timeout` | `2m` | Maximum run time for each compiler subprocess. After a timeout, SIFT requests termination and defers the failed range. |
| `--max-storage` | `1TB` | Persistent operating budget. Also accepts the original `--budget-bytes` spelling. |
| `--ram-mib` | `1024` | Process memory planning target in MiB. Includes the resident segment allowance. |

Use positive whole seconds or a suffix such as `30s`, `5m` or `1h` for the two timers. Page revisit timing is separate. A 30-second pass interval does not force the crawler to re-fetch each site every 30 seconds. A full pass through a large backlog may span several intervals.

## Try it offline

Choose a fresh path. Run these commands after building the release binary.

~~~sh
S=./target/release/sift
"$S" --dir ./demo --balanced import examples/pages.jsonl
"$S" --dir ./demo atlas refresh
"$S" --dir ./demo search solar
"$S" --dir ./demo stats
"$S" --dir ./demo --balanced --no-seed --no-crawl --snapshot-interval 10s
~~~

In another terminal, try a query or import updated JSONL. The service can stay online throughout.

~~~sh
curl -fsS 'http://127.0.0.1:8787/api/search?q=solar&limit=10'
curl -fsS http://127.0.0.1:8787/api/stats
./target/release/sift --dir ./demo atlas refresh
./target/release/sift --dir ./demo stop
~~~

The `engine` value `atlas-balanced` identifies resident snapshot results. `stats.atlas.pending_ranges` counts ranges awaiting publication. Compare `atlas.publication` with `atlas_reader.publication` on the HTTP stats endpoint to see whether the background reader has caught up. `atlas_reader.over_limit` reports a memory fallback. The compiler logs failed ranges to standard error. Each manual refresh reports the number of ranges rebuilt, documents, files and total published bytes. A second publisher fails fast when the publisher lock is held.

## Visibility, failure and recovery

1. A writer commits a document, its compressed normalized source fields and a changed-range token in one SQLite transaction. A rollback undoes all three. Other SIFT 0.17a writer processes discover the journal on opening that directory.
2. Each range covers up to 4,096 live ID positions. The compiler captures one consistent version of that range, releases its read transaction, then compiles in bounded chunks. A range can produce several Atlas files. A persistent map connects each local ordinal to the ID in the live collection.
3. The worker verifies counts, document identity and posting integrity after closing the temporary source database. The supervisor syncs the files and publishes the pointer and ID map through one short SQLite write per range. Other ranges remain reusable. A writer appending during compilation leaves a newer token in the queue. An intervening replacement or withdrawal prevents publication of that stale range.
4. HTTP workers share immutable, reference-counted readers. Opening and verification happen in the background. Readers can finish in-flight searches against the previous generation. A newly crawled page can wait until the next publication. When edits or removals are pending, the first page of results is checked against live IDs, timestamps and languages. If a result was withdrawn or changed, SIFT retries the query on the mutable index. Unaffected first pages can still use Atlas. Later pages use the mutable index until the new snapshot is ready, since removals can shift page boundaries. Counts, ordering and other metadata can lag publication.
5. The mutable index also serves unsupported queries, filters, vector requests and missing operands that prevent reliable evaluation. A positive term present in only some segments can produce `partial: true`. SIFT uses the mutable index for an exclusion if it cannot prove that a missing operand is absent. `--evidence-only` requires retained text and can omit pages without a retained supporting span. The research endpoints and ID-only microbenchmark retain their existing query paths.

The scheduler does a full file metadata check at startup. Later passes visit only ranges in the durable queue. Manual `atlas refresh` also checks for missing or changed files. Opening a segment verifies its internal hashes. When an externally damaged file has retained both length and modification time, move the damaged file aside with the process stopped, then run `atlas refresh`. The online backup includes journaled data, clears derivative publication pointers in the copy and supports a fresh build after restore. Keep independent backups for recovery. Each publication replaces the prior search files for its range.

**Migration** requires original documents for an older nonempty store without an Atlas journal. Neither a clipped display nor a sparse posting list can recover the discarded text. Preserve the old directory and import the originals into a fresh `--balanced` directory or start a fresh crawl. Existing standalone `atlas.sft` files remain searchable with the original `atlas search` command. Use only 0.17a writers with a journaled directory.

## Storage and memory

A new collection accepts a decimal 3 TB budget with the ordinary 4 KiB SQLite page size. No 3 TB file is preallocated. The previous arbitrary 2 TB cutoff is removed. New stores select larger SQLite pages only if the requested live pool would exhaust the available page numbers. Existing databases retain their page size. The maximum possible budget at 64 KiB pages is approximately 402 TB under the 70% live database allocation. SQLite builds and filesystems can impose lower limits.

The configuration test opened and reopened stores at 3, 40 and 400 TB and observed 4, 8 and 64 KiB SQLite pages, respectively. These checks cover initialization and persistence only. The largest measured continuous collection in the comparison below contains 20,955 pages.

The live database can use 70% of the budget. This includes the URL frontier, live search structures and compressed source journal. Atlas admission reserves at most 20% for published files and compiler workspace with the normal 90% pressure threshold. Existing and replacement files can coexist until publication. Transient WAL, temporary files and filesystem allocation can exceed estimates. Use a filesystem quota if a hard limit is required. The smallest general SIFT budget of 16 MiB may be too small to compile even a single Atlas file.

With `--balanced`, mutable cache shares use half the managed memory target, resident segments have a 40% allowance and one compiler uses a separate 10% planning share clamped to 32–512 MiB. Actual transient peaks can exceed these targets, especially during decode or a reader swap. Use an operating system memory limit for an absolute ceiling. If the full published view exceeds the resident allowance, queries use the mutable index. This alpha has no disk-backed Atlas query path beyond that limit.

## Ranking across changing ranges

The resident dictionary packs sorted keys, posting pairs and end offsets into contiguous arrays. The scorer calculates a corpus-wide document frequency and mean length per query and breaks ties by live ID. It applies the existing lexical candidate window before quality and freshness boosts. Boolean pairs merge sorted posting lists directly. More complex expressions use SIFT’s shared Boolean evaluator.

For a positive single operand with integer weight $w$, document length $L$ and current global mean $x$, the variable part of the reciprocal BM25 score is proportional to

$$
g_{L,w}(x)=\frac{x+3L}{w}.
$$

Each posting defines a line. The pointwise minimum over the unseen suffix of a posting list is concave. The reader samples this minimum at four mean lengths and interpolates a lower bound with chords. Beyond the last sample, it extends using the smallest remaining slope. Inverting the bound gives a conservative score ceiling even when another range changes the global mean. The scorer can stop when this ceiling, including the largest possible boost, is below a proven top-k floor. Strict evidence searches keep the full candidate window. Differential tests compare the result with exhaustive ranking across extreme changes in document lengths and ties.

### When a word is missing

The compiler keeps a 4,096-cell table of minimum UTF-8 byte lengths for alphabetic words omitted from each segment. It selects a cell using a hash of the word. A missing alphabetic word up to 128 bytes long that is shorter than its cell minimum is provably absent. A collision can only decrease the minimum, making the test more conservative. If a posting budget prevents writing all selected terms, the compiler disables this proof. The table is compressed and checksummed. Phrase and field operands are outside the proof.

## Reproducing the benchmark

[The measured run](https://github.com/Hammurabi/sift/actions/runs/49538891897) used one logical CPU on an Intel Xeon Platinum 8573C, a 4,096 MiB managed target and a single Common Crawl WET object. The [raw report](measurements-0.17a.json) includes the object name, document digest, binary hashes, exact revisions, query list and all four rounds. The [comparison table](../README.md#continuous-balanced-on-20955-web-pages) shows medians of the per-round metrics, including p95 and peak resident memory. Each round timed 1,060 requests across 106 queries and 500 requests in a separate ten-query run.

Atlas served all 1,060 timed requests in each extended round. All 106 ordered lists were identical to the full reference and stable across the four warm passes. The matched test measured a 93.61 s initial refresh from an already ingested store. One update took 3.33 s to publish after ingestion. The changed URL was the final document in a small range, so this is not a bound for a full range. An unchanged manual refresh, including startup and a metadata audit, took 8.36 ms.

Atlas files alone took 26,290,700 bytes. The entire running collection took 121,727,500 bytes when measured on disk after publication, including SQLite files, compressed sources and fallback postings. The latter is the relevant figure for capacity planning on a similar corpus. The former omits the data required to keep refreshing.

[The comparison workflow](../.github/workflows/live17.yml) builds the unmodified previous release and the candidate. [The benchmark](../benchmarks/live17.py) verifies the same ordered IDs, URLs and body digests, pins one CPU, then alternates the order of the two warm readers for four rounds. Both requests return top-ten results with snippets. Neither uses the HTTP result cache. The query timer excludes process startup, cold file opening and final JSON transmission. Run the benchmark with the two release executables on Linux.

~~~sh
python3 -I benchmarks/live17.py ./target/release/sift /path/to/previous/sift --output live17.json
~~~

The timings are specific to this corpus and host. URL agreement compares the returned top tens against the full positional index. The queries have been used in prior development and have no relevance judgments. Measure on your own collection before estimating multi-terabyte capacity or service latency.

## Search during updates

[The loopback test](../benchmarks/refresh_http.py) starts an HTTP reader on 4,096 generated pages, appends 1,024 pages and executes a manual refresh while a client repeatedly requests ten hits. Each request opens a TCP connection and decodes the JSON response. The test checks the engine, result count and cache flag on each response. After the reader swaps, the test searches for a word unique to the last added document.

~~~sh
python3 -I benchmarks/refresh_http.py ./target/release/sift
~~~

Three local Linux runs of the [tested release binary](https://github.com/Hammurabi/sift/actions/runs/49538892108) served **8,407 uncached Atlas requests** with no failed requests. The client and compiler shared the host with no CPU pinning. This synthetic test measures service continuity during publication. It uses different hardware, input and timing boundaries from the single-CPU comparison.

| Run | Requests | Publish time | HTTP p50 | HTTP p95 | HTTP p99 | Maximum |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 2,597 | 1.84 s | 0.456 ms | 2.206 ms | 3.353 ms | 10.242 ms |
| 2 | 2,708 | 1.87 s | 0.453 ms | 1.817 ms | 2.833 ms | 5.896 ms |
| 3 | 3,102 | 2.03 s | 0.400 ms | 1.856 ms | 4.323 ms | 15.440 ms |

[The failure test](../tests/live17.py) also suspends a real Linux compiler after launch. Ten uncached HTTP searches and a health check must succeed while it is suspended. The supervisor must time out, retain the previous publication and leave the range queued. A retry must clear the queue. This tests a stalled compiler. Operating system and storage failures can still block requests.
