# Continuous Atlas Balanced in SIFT 0.18a

Use one executable and one directory. The crawler, HTTP listener and refresh scheduler run under the same command. SIFT starts compiler processes on demand and reuses them across ranges. The service keeps them available across passes. A manual refresh releases them on exit. No Python job, operating system timer or separate search endpoint is required.

~~~sh
cargo build --release --locked --bin sift
S=./target/release/sift
"$S" --dir ./web --balanced --ram-mib 4096 --max-storage 3TB --snapshot-interval 1h --snapshot-timeout 2m
~~~

This command makes outbound requests. With the default settings the service listens on [127.0.0.1:8787](http://127.0.0.1:8787/), starts with the public seed list, and continues following and revisiting pages. A separate supervisor can restart the foreground process after an outage. Restart with the same directory and repeat your run-time options.

| Setting | Default | Meaning |
| --- | --- | --- |
| `--balanced` | Off for new stores | Enables searchable compressed documents on fresh stores and starts the incremental Atlas publisher. The on-disk format persists. Use the same flag on subsequent starts. |
| `--snapshot-interval` | `1h` | Start on launch, then target this time between pass starts. Backlog can trigger an earlier pass. Passes do not overlap. |
| `--snapshot-workers` | Up to 4 | Set a ceiling of 1–16 compiler processes. The default considers available CPUs. The memory plan allows one worker per 256 MiB with a minimum of one. Disk headroom can reduce parallelism further. |
| `--snapshot-timeout` | `2m` | Deadline for one range job. On timeout SIFT terminates its worker and defers that range. A later job can start a replacement worker. |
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

The HTTP response field `engine: "atlas-balanced"` covers both resident and disk-backed Atlas search. Compare `atlas_reader.publication` and `atlas.publication` in `/api/stats`. Equal numbers mean the reader has loaded the latest committed view. A nonzero `atlas.pending_ranges` means the writer has newer changes. The CLI reports `compiled_documents` separately from total `documents`, along with `rebuilt_buckets`, `compacted_buckets`, `parallel_workers`, `worker_starts`, `worker_reuses`, `tokens`, `files` and `bytes`.

## Searchable compressed documents

In a fresh Balanced store the accepted title and body are also the positional index. The writer groups up to 64 neighboring records from the current batch, targeting 64 KiB of input per group. A larger document occupies its own group. SQL stores a nine-byte reference in each document row and a 13-byte identity record in the journal. Each group in `atlas_books` contains a reversible dictionary and two ordered streams per document. The first occurrence of a spelling introduces it, and later occurrences use short integer references. Empty pieces preserve spaces. An outer Zstandard frame compresses shared templates, and a BLAKE3 checksum protects the frame.

A search opens the frame and normalizes dictionary entries as needed. For example, the phrase `"blue blue"` occurs twice in the stream for `blue blue blue`. The matcher can count both matches on references to words, without first joining the source text or maintaining a second list of positions. A title ends its own stream, so a phrase cannot straddle the title and body. Search still expands a canonical URL from the URL column and loads source text for display or evidence. The compiler also reconstructs each changed document to validate its identity.

The publisher builds **additional** immutable Atlas files to accelerate ranking. They contain field frequencies, lengths, selected phrase counts and routing data. The live search path can reuse those counts. It inspects the compressed document for unpublished or changed rows, missing files and phrase positions that a run does not contain. New stores keep the legacy FTS and packed posting tables empty. This saves space at the cost of more work for a large unpublished backlog, especially after restoring a backup. Run `atlas refresh` before directing traffic to a restored store. Replacing or removing a page can recompress the other members of its small group. Their individual Atlas postings remain valid.

Fresh Balanced stores keep the full accepted text even with a compact display tier or `--display-budget-bytes`. These options still affect the other storage policies. Keeping the full source lets SIFT regenerate the acceleration files. A selective display can still be returned in search results.

## Visibility, failure and recovery

1. **Capture.** The writer commits a document, its source record and a changed-range token in one SQLite transaction. One range covers 4,096 consecutive document ID positions. Every committed change enters the durable queue, but a page does not trigger a compiler process by itself.
2. **Compile.** A worker reads an ID watermark and a set of changed or withdrawn IDs. It captures just the needed rows under a consistent read, spilling large inputs to its private directory. It releases that read before tokenization and compression. A run is an immutable file of postings and lengths. Appends add runs. Replacements mask old ordinals with one bit each and add fresh postings. A pure removal normally compiles zero documents.
3. **Publish.** The worker reads back every column and compares it with its input. The supervisor syncs new files and commits the manifest, live document and length totals, and range version together. An append during compilation leaves another job queued. An intervening replacement or withdrawal rejects stale output. Several workers can compile independent ranges while the parent serializes publication. A second publisher fails fast on the directory lock.
4. **Read.** A background thread polls the publication counter about every 40 ms, opens changed ranges and swaps a shared reader. It reuses unchanged runs and can share a run after only its deletion mask changed. Requests can finish on the previous view. Fresh additions may wait until publication. During withdrawals, SIFT checks first-page hits against live IDs, timestamps and languages. It uses the live search path if the check fails, for later pages that could have shifted, or if a block cannot be read. Counts and order may lag. When ranking signals change, the reader gets current values for contenders from SQLite.
5. **Compact.** SIFT flags a range after ten nonempty publication layers or when it has at least 32 retired ordinals and at least one retired ordinal per three live documents. For ranges of at least 64 KiB, it also flags an estimated 25% of retired bytes or five or more layers with at least half the bytes in newer runs. The next change to a flagged range rebuilds that range. The service also schedules a bounded number of quiet ranges, including one on busy passes. To combine remaining layers manually, use `sift --dir ./web --compact-atlas atlas refresh`. Compaction and repair can recompile unchanged pages.

The scheduler estimates work from a moving average of seconds per range and checks backlog about every two seconds. It starts early when the forecast plus 25% margin reaches the remaining interval, or at 32 queued ranges per configured worker. A stalled compiler is terminated at its deadline. Its previous publication remains readable. Failed passes retry with an audit after at most 30 seconds. A timeout applies to an individual job, so processing a long queue can span multiple intervals.

Start-up and manual refresh audit file metadata and clean up unreferenced stages. Ordinary scheduled passes use the queue. `check` reads and verifies the posting blocks and checks them against the live totals. If damage preserved both length and modification time, stop the service, move the affected file aside and run `atlas refresh`. The next reader will use the repaired run. An [online backup](operations.md#snapshot-and-restore) includes the source journal and clears derivative publication pointers in the copy.

**Upgrading from 0.17a** requires a backup and stopping old writers. The 0.18a reader accepts older Atlas files and the existing journal format. A 0.17a collection retains its existing document layout and fallback postings. Very early journals may queue a one-time publication rebuild. New Atlas files use a revised codec. To get searchable document groups and remove the duplicate postings, import the original pages or recrawl into a fresh `--balanced` directory. Keep the original until the new collection passes `check` and your search tests. Restore the backup to downgrade. Standalone files still use `atlas search`.

## Storage and memory

A new collection accepts a decimal 3 TB budget with the ordinary 4 KiB SQLite page size. No 3 TB file is preallocated. The previous arbitrary 2 TB cutoff is removed. New stores select larger SQLite pages only if the requested live pool would exhaust the available page numbers. Existing databases retain their page size. The maximum possible budget at 64 KiB pages is approximately 402 TB under the 70% live database allocation. SQLite builds and filesystems can impose lower limits.

The configuration test opened and reopened stores at 3, 40 and 400 TB and observed 4, 8 and 64 KiB SQLite pages, respectively. These checks cover initialization and persistence only. The scale tests below measure growing collections. No multi-terabyte store was filled in these experiments.

The live database can use 70% of the budget. This includes the URL frontier, live search structures and compressed source journal. Atlas admission reserves at most 20% for published files and compiler workspace with the normal 90% pressure threshold. Existing and replacement files can coexist until publication. Transient WAL, temporary files and filesystem allocation can exceed estimates. Use a filesystem quota if a hard limit is required. The smallest general SIFT budget of 16 MiB may be too small to compile even a single Atlas file.

For capacity planning divide each pool by its own bytes per page and take the smaller result. At 3 decimal TB, one billion pages would leave about 2,100 bytes per page for SQLite and 600 for Atlas, before allowing for additional runs and compaction workspace. Real capacity depends on page lengths, vocabulary, the crawl queue and free space for maintenance.

Long posting lists split the monotone sequence $z_i = d_i - i$ into packed low bits and a bit vector for the high bits. SIFT compares alternative encodings of the weights at write time. It can keep literals, encode a constant with sparse exceptions, use an empirical prefix code or pack small dictionary indices into bits. A further option reshapes the weight sequence into rows of 4, 8, 16 or 32 columns and fits an integer outer product $a_r b_c$. Dividing the first row by its greatest common divisor gives the primitive row direction. At each mismatch the writer stores the exact weight and a gap to its position. The decoder uses integer arithmetic. This preserves every frequency, even if the fitted matrix is poor. An alternative must win on encoded byte count including headers before outer compression. The reader accepts both generations of the file format.

For example, consider the weights of one term in three groups of four documents. The row multipliers $(5, 10, 15)$ and primitive column $(1, 2, 1, 3)$ predict rows $(5, 10, 5, 15)$, $(10, 20, 10, 30)$ and $(15, 30, 15, 45)$. If the last weight is 47, a single correction at offset 11 restores it. A short list like this may still be cheaper to store literally. The [codec test](../src/atlas_file.rs) forces a longer structured example with one maximum unsigned weight, checks that the factor code wins, and verifies every decoded entry.

With `--balanced`, mutable caches use half their usual pool, and Atlas targets 40% of `--ram-mib`. Compiler processes share a 10% planning allocation capped at 512 MiB with a 32 MiB minimum per worker. If a resident view is unlikely to fit, Atlas opens the same files in disk mode and reads selected blocks. `atlas_reader.disk` identifies this mode. Directories, document lengths and routing filters stay in RAM. `atlas_reader.over_limit` warns when the estimate exceeds the reader share. Temporary decode buffers, concurrent readers and reader swaps can raise peak usage. An operating system limit is necessary for a hard memory ceiling.

## Ranking across changing ranges

The live document count and sum of lengths change transactionally at publication. The scorer computes document frequencies from unmasked postings at query time and breaks ties by global document ID. A two-level Bloom filter covers groups of 16 neighboring ranges and individual runs. The group filter folds power-of-two hash positions into a common smaller plane and takes their union. An absent bit rules out a group without touching its postings. False positives can cost extra reads. Common terms may visit every run.

The reader uses the existing lexical candidate window before quality and freshness boosts. Disk queries retain selected columns during the document-frequency pass using a 256 KiB to 16 MiB allowance from the scoring budget. They reread excess columns for scoring. Per-thread caches also retain recently used blocks, document groups and ranking signals. Signal entries are keyed by source, document ID and the score epoch. A rank update invalidates them. Resident readers narrow dictionary lookups by first byte and reuse borrowed columns during scoring. Boolean pairs can skip gaps in the longer list. More complex expressions use the shared Boolean evaluator.

For a positive single operand with integer weight $w$, document length $L$ and current global mean $x$, the variable part of the reciprocal BM25 score is proportional to

$$
g_{L,w}(x)=\frac{x+3L}{w}.
$$

Each posting defines a line. The pointwise minimum over the unseen suffix of a posting list is concave. The resident reader samples this minimum at four mean lengths and interpolates a lower bound with chords. Beyond the last sample, it extends using the smallest remaining slope. Inverting the bound gives a conservative score ceiling even when another range changes the global mean. The scorer can stop when this ceiling, including the largest possible boost, is below a proven top-k floor. For a pair of operands the sum of their independent ceilings bounds any joint match. After the candidate count saturates, a run below the threshold can be skipped. If one side of an OR cannot win by itself, the other list drives the search while intersections still receive both contributions. A strict comparison protects tied scores. Strict evidence searches keep the full candidate window. Differential tests compare the result with exhaustive ranking across extreme changes in document lengths and ties.

### When a word is missing

The compiler keeps single-word frequencies, including separate title and URL postings. It gives two- and three-word phrases a limited dictionary. When a phrase has no column, the reader intersects its single-word postings starting with the rarest word. It verifies adjacency and field weights on the source symbols for up to 48 candidates across the query. If the budget runs out, positive results may carry `partial: true`. Uncertain exclusions, unsupported operators, filters and vector requests use the live search path. A per-thread cache holds normalized text for at most 256 candidate documents and at most 4 MiB of estimated storage, subject to the display-cache allowance. It is keyed by immutable source and ordinal, so different queries can reuse the same text. Rankings and responses are recomputed. Use `--no-display-cache` to disable reuse. Standard previews keep a leading window of up to 300 characters and 384 bytes. Evidence searches use the reconstructed source. Strict evidence requests require a supporting span. The research endpoints and ID-only microbenchmark retain their existing query paths.

## Reproducing the benchmark

### SIFT 0.18a

See [the matched web, multilingual and scale tests](release18.md) for reproduction commands, timings and limits. The following measurements describe the earlier 0.17a release.

### Million-page run

[The scale test](../benchmarks/million17.py) generates 1,000,000 distinct URLs with seeded random text, a shared 2,048-word vocabulary, several languages and reserved terms for correctness checks. [The measured run](https://github.com/Hammurabi/sift/actions/runs/49552520915) used an Intel Xeon 6975P-C, three workers and a 4,096 MiB target for import and updates. Generation took 8.14 s and is excluded from the 184.08 s import and publication time.

The [raw results](million-0.17a.json) include the input and binary hashes, measured file sizes and publication counters. The [tables](../README.md#one-million-generated-pages) report logical file lengths, excluding the input JSONL. The 3 TB configuration sets a budget. Only the files actually written enter the measurements.

The script verifies the SQLite row count, publication counters, known rare and Boolean hits, ordered agreement across RAM and disk, and the absence of superseded hits. It times nine uncached loopback HTTP probes over four passes following one warm pass, including connection setup and JSON decoding. A 32 MiB configuration exercises the advisory limit. Its directory estimate was 14.4 MiB against a 12.8 MiB reader share. See `over_limit` in the raw results.

Updates start with the published million. Each step adds to the prior one. A serial client checks a known URL during each manual refresh. The reader swap timer polls HTTP stats every 5 ms after the publisher exits. The 1,000 randomized replacements affected 245 ranges and compiled 1,000 new records. Each affected range still incurs scheduling, file and transaction overhead. The test makes no claim about a billion-page store. A separate local integrity check crossed document ID 1,000,000,000 using 4,097 rows, which only tests ID arithmetic.

~~~sh
python3 -I benchmarks/million17.py ./target/release/sift --pages 1000000 --output million17.json
~~~

### Common Crawl

[The web replay](https://github.com/Hammurabi/sift/actions/runs/49552520798) used one logical CPU on an AMD EPYC 9V74 80-Core Processor, a 4,096 MiB target and one Common Crawl WET object. [The report](measurements-0.17a.json) records the archive path, ordered document digest, exact revisions, query list, binary hashes and four rounds. SIFT served all 1,060 timed requests per extended round through Atlas. All 106 ordered top tens agreed with the full positional index. These development queries have no relevance judgments.

[The comparison](../benchmarks/live17.py) validates the same ordered URLs, IDs and body digests against the unmodified 0.16 build. It alternates reader order across rounds. Both return snippets with the HTTP result cache off. The timer excludes cold opening and HTTP transport. The initial build used a single compiler. The one-edit test replaces the last URL, checks that the original files were preserved and searches for its new unique term. Full single-word postings increased storage on long pages. The [earlier report](https://github.com/Hammurabi/sift/blob/f4a929bab61ac78efe1dc1d66114a5845b6d16a6/docs/measurements-0.17a.json) used a smaller vocabulary and a different host.

~~~sh
python3 -I benchmarks/live17.py ./target/release/sift /path/to/0.16/sift --output live17.json
~~~

### Paired update test

[This local replay](../benchmarks/updates17.py) uses 43,520 generated pages and a fresh copy of the same starting collection for each change. Each binary imports its own collection from identical input. [The previous publisher](https://github.com/Hammurabi/sift/actions/runs/49538892108) compiled all surviving documents in a dirty range. Its work count below comes from SQLite. The new publisher reports its actual count. The times include command startup and the metadata audit, excluding import. Each case ran once on Linux with an Intel Xeon Platinum 8573C, a 4,096 MiB target, no CPU pinning and the default worker counts. [Raw results](updates-0.17a.json)

| Operation | Earlier pages compiled | Current pages compiled | Earlier publish | Current publish |
| --- | ---: | ---: | ---: | ---: |
| Initial build | 43,520 | 43,520 | 36.003 s | 0.629 s |
| Append 1 | 2,561 | 1 | 2.249 s | 0.048 s |
| Append 1,000 | 3,560 | 1,000 | 2.989 s | 0.071 s |
| Append 10,000 | 12,560 | 10,000 | 10.286 s | 0.199 s |
| Replace 1,000 scattered URLs | 43,520 | 1,000 | 36.583 s | 0.101 s |

~~~sh
python3 -I benchmarks/updates17.py /path/to/earlier-0.17a/sift ./target/release/sift --output updates17.json
~~~

## Search during updates

[The concurrent test](../benchmarks/refresh_http.py) appends 1,024 pages to 4,096 generated pages, repeatedly requests ten uncached results during manual publication and verifies a term unique to the last new page after the reader swaps. Each request opens a TCP connection and decodes JSON. Three local runs on Linux with [the scale binary](https://github.com/Hammurabi/sift/actions/runs/49552520915) served 863 requests with no failed checks.

| Run | Requests | Publish | HTTP p50 | HTTP p95 | HTTP p99 | Maximum |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 428 | 190.7 ms | 0.401 ms | 0.690 ms | 1.010 ms | 2.093 ms |
| 2 | 198 | 110.6 ms | 0.483 ms | 0.952 ms | 1.817 ms | 1.971 ms |
| 3 | 237 | 143.0 ms | 0.537 ms | 0.954 ms | 1.258 ms | 2.185 ms |

~~~sh
python3 -I benchmarks/refresh_http.py ./target/release/sift
~~~

[The failure test](../tests/live17.py) suspends an actual Linux compiler. Ten uncached searches and a health check must succeed while it is suspended. The supervisor must time out, retain the previous publication and leave the range queued. The test also covers repair, backup and restart. [The delta tests](../tests/deltas17.py) cover tie ordering, masks, manual compaction and sustained updates. These tests exercise specific failures. Operating system and storage stalls can still delay a request.
