# Read paths for sealed segments

SIFT 0.11 caches decoded document maps and exact-term scoring lists before the SQL lookup for each segment. The fastest way to see whether this helps your workload is to run the same query mix twice against the same packed collection.

```sh
sift --dir ./index --no-segment-cache bench --retrieval-only --iterations 20000
sift --dir ./index bench --retrieval-only --iterations 20000
```

The benchmark uses frequent terms by default. Repeat `--query` to provide your own terms. Compare the result IDs, throughput and p95 latency. Repeat without `--retrieval-only` to include ranking and result construction. The JSON field `store.index.segment_cache` counts process-wide hits and misses, including warmup. A separate invocation of `stats` starts a new process with fresh counters.

## What stays valid

| Change | Reader behavior |
| --- | --- |
| Same sealed data, different query | Reuse verified maps and exact-term scoring bytes across queries. |
| New pending pages or deleted slots | Read pending documents and mask retired IDs in the current snapshot. |
| Publication, merge, or direct SQL edits to a sealed map or block | Change the layout token inside the writer transaction. A new snapshot cannot reuse the old layout. |
| Rollback | Restore the previous token. A retried publication draws another token. |
| Another store | The lookup key includes the 128-bit store identity. |
| Writable connection, unpinned reader, or older store | Use the primary SQL path and content-verified page cache. |

The fast path requires a pinned query-only transaction. A cold lookup verifies the dictionary page checksum and fence or the decoded map checksum, bounds and token total. A successful exact-term lookup retains the frequency stream alone where the encoding permits it. Prefix enumeration and phrase verification continue through the primary index. An integrity check reads the authoritative bytes.

Each reader uses half the configured dictionary allocation for scoring lists and half for decoded pages. Scoring lists use second-chance eviction with a 32,768-entry limit, a maximum 512 KiB per list and a quarter-budget admission limit. Maps use half the document-map allocation, leaving room for live overlays. These are charges against managed memory. The OS page cache, transient decoding and allocator behavior also affect RSS.

## Optional mapped scoring file

For a relatively static collection, stop the automatic writer and try an offline export.

```sh
sift --dir ./index map-segments
sift --dir ./index --mmap-segments --no-segment-cache bench --retrieval-only --iterations 20000
sift --dir ./index --mmap-segments bench --retrieval-only --iterations 20000
```

The export streams verified split postings with a per-segment document frequency of at least 64. It copies the scoring prefix into `sift-impacts.sqlite3` beside the main database. Legacy lists and positions stay in the primary store. A collection may have zero eligible lists. The output reports the count and the file size.

The reader requests a read-only SQLite mapping and divides the configured mapping allowance between the two databases. SQLite chooses which pages can be mapped on the platform. Every file hit verifies a BLAKE3-128 digest over the store identity, layout, segment, term, document frequency and bytes. This detects corruption. It assumes a trusted local directory. Missing rows fall through to the primary index. A bad checksum, stale layout or unsupported mapping disables the file for that reader and layout. Inspect `file_hits` and `file_rejects` to distinguish usage from fallback.

The build caps the file at 5% of the storage budget and leaves 10% total headroom. Both the existing file and its staged replacement count during the build. Publishing uses a synced staging file and a rename. If an interrupted build leaves `sift-impacts.build.sqlite3`, remove that staging file only after stopping the builder. To retire the optional copy, stop readers and remove `sift-impacts.sqlite3`. A backup of the primary database is sufficient to rebuild it.

Rebuild explicitly after sealing or merging. The crawler never rewrites the optional file. An extra lookup can cost more than it saves on rare terms, and warm RAM hits already avoid SQL. Include the extra file in disk comparisons and measure the mapped mode separately.

## Automatic merge allowance

With write pacing enabled, maintenance accumulates one eighth of the configured WAL rate, up to 256 MiB of credit. One operation requires an estimated 32 KiB plus twice the selected compressed input bytes. The estimate includes routing data, shared data, and referenced forward frames. A tight budget can defer a merge across multiple intervals. The service saves unused credit in its existing lease. Time offline earns no extra credit.

The ordinary WAL meter still accounts for measured writes. The estimate cannot predict exact checkpoint traffic, flash write amplification, or SSD lifetime. Explicit `pack` and `map-segments` are operator-initiated maintenance and can write more than the automatic allowance.
