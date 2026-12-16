# Exact phrases on a rolling 0.21a store

The default reader uses the published version 4 files. It can start from disk alone. The optional Linux reader uses those files plus a volatile index of every accepted word occurrence. The latter requires the original source during publication or replay. It adds no position files to the store. A saved source archive on your own volume is additional storage. Neither the crawler nor the reader retains such an archive for you.

**Choose the default reader if you cannot reproduce the original inputs.** An exact reader that has lost its positions returns incomplete responses until it has recovered the relevant data. There is no automatic fetch on startup. A new copy of a live web page can differ from the indexed version. A fresh crawl may therefore need to publish a new version before it can restore search coverage.

## What the two readers can prove

- The disk reader checks known phrase weights and the text that survived publication. It can use the least common proven subphrase to limit the work, then scan each surviving passage for the entire query. It handles overlapping words and longer phrases without a 4,096-candidate cutoff. An unrecorded suffix of a clipped page can still contain the phrase. Respect `partial` on these results.
- The RAM reader tokenizes body, title and URL separately using the same unicode61 rules as the positional reference. It checks full word spellings, assigns each occurrence a field and an ordinal, then gap-encodes the positions. It discards the original source after constructing these postings and retaining the display passage.
- For a word at offset *i* in the query, each occurrence at *p* suggests a possible start *p − i*. Search intersects these sets within one field, starting with a short posting list. A rotating mask can rule out a candidate quickly. A surviving mask still needs a match at every exact offset. This prevents a false match when different positions have the same remainder modulo 64.
- Ranking uses live document frequencies, lexical scores, stable IDs and metadata boosts. For a common word, blocks carry conservative upper bounds on the scores of surviving candidates. Bounds are adjusted as mean document length changes. Unchanged shards can reuse decoded frequencies. Cached display entries contain source text and offset maps. The benchmark disables HTTP result caching.
- No semantic similarity score proves adjacency. A pair of texts can contain the same words with identical counts and differ in a phrase beyond the last retained excerpt. Exact coverage after losing all positions requires an independent source of order information.

An exact lexical phrase can match differences in punctuation, case or accents that the tokenizer normalizes. Literal evidence is stricter. Use `evidence_only=true` to require retained, verifiable text. A phrase near the end of a long page can be an exact lexical match with no surviving quote. Search and batch can report partial coverage. The RAM reader rejects incomplete evidence requests to verify, context and research. Prefix expansion, metadata filters, recent sorting, semantic queries and exploration fall outside this exact lexical path.

## Try a separate store

Build on Linux with the release profile. The example uses a new directory. Keep an existing service and its scheduled collector on their own directories while evaluating this branch.

```bash
cargo build --release --locked --bin sift
SIFT=./target/release/sift
DIR=/data/sift/phrase-trial
"$SIFT" --dir "$DIR" --balanced --snapshot-swap --max-storage 8GiB init
```

Choose one reader for the trial. The default can open previously published rolling version 4 files directly.

```bash
"$SIFT" --dir "$DIR" --balanced --snapshot-swap --ram-mib 4096 \
  serve --query-cache-mib 0 --bind 127.0.0.1:8787
```

To collect exact positions instead, start this reader before the first publication. It uses a Linux abstract Unix socket. The writer and reader must run as the same user, in the same network namespace, with access to the same canonical store directory. The kernel must allow abstract Unix sockets. Only one positional receiver can own this store.

```bash
"$SIFT" --dir "$DIR" --balanced --snapshot-swap --ram-mib 4096 \
  --ram-positions-mib 6000 serve --query-cache-mib 0 --bind 127.0.0.1:8787
```

In a second terminal, set the same two shell variables. For a stream of distinct new pages, publish in rolling windows. Each successful window stands on its own.

```bash
SIFT=./target/release/sift
DIR=/data/sift/phrase-trial
"$SIFT" --dir "$DIR" --balanced --snapshot-swap --ram-mib 4096 --staged \
  import /data/incoming/pages.wet.gz --format wet --tier auto --publish-pages 20000
"$SIFT" --dir "$DIR" check
```

Use regular staged imports and a refresh for recrawls and edits. The collector can continue publishing while the reader serves requests. For automatic collection, use the separate collector process in the [Ubuntu service guide](../deploy/ubuntu/split21.md). The optional RAM flag belongs to the explicit `serve` command. The existing emergency read-only service still uses the disk reader.

```bash
"$SIFT" --dir "$DIR" --balanced --snapshot-swap --staged \
  import /data/incoming/changes.jsonl --format jsonl --tier auto
"$SIFT" --dir "$DIR" atlas refresh
curl -fsS http://127.0.0.1:8787/api/stats
curl -fsSG http://127.0.0.1:8787/api/search \
  --data-urlencode 'q="solar wind tunnel"' --data-urlencode lexical=true
```

## Recover after a restart

1. Confirm the volume, store identity and available space. Run `check` and preserve all SQLite journals and live snapshots. The [0.21a recovery procedure](recovery21.md) still applies to the durable files.
2. Restart the optional reader. A healthy HTTP listener can still have zero pages with positions. During recovery the RAM reader searches only verified pages and returns `partial=true`, `phrase_exact=false` and a count of `unverified_pages`. Run the disk reader on a separate port if degraded service is needed during this interval.
3. Resupply the original WET or JSONL bytes, including any subsequent edits. Files can be streamed through standard input. Each import has a 4 GiB expanded input limit and a default one-million-document submission limit. Split larger sources. Replay leaves the publication and the durable URL/body ledger intact.

```bash
"$SIFT" --dir "$DIR" --balanced --snapshot-swap --replay-positions \
  import /data/incoming/pages.wet.gz --format wet --tier auto
"$SIFT" --dir "$DIR" --balanced --snapshot-swap --replay-positions \
  import /data/incoming/changes.jsonl --format jsonl --tier auto
curl -fsS http://127.0.0.1:8787/api/stats
```

4. Verify `atlas.pending_ranges == 0`, matching publication numbers, the expected live document count, `atlas_reader.ram_positions == true`, `atlas_reader.unverified_pages == 0` and `atlas_reader.exact_phrases == true`. For each exact query also require `phrase_exact=true` and `partial=false`. A successful replay command counts records offered to the receiver. Duplicates can be ignored there, so inspect the coverage counters.

The receiver checks URL, live ID, normalized body digest and token count. The ledger normalizes whitespace. Replaying a reformatted copy could move a display cutoff or change a byte offset even when it passes a digest check. Replay original bytes for reproducible literal excerpts. A withdrawal or recrawl invalidates the old ID. Old source cannot resurrect it. The writer commits before delivery. A disconnected reader, a crash between those steps or an exhausted RAM allowance can leave a gap. Replaying the original input repairs that gap without writing a second snapshot.

## Resource limits

The disk budget covers the database, side files, staged publications, active snapshots and overlap during compaction. An optional recovery reserve, swap workspace, logs, backups and any locally archived input also consume volume space. Measure those separately when sizing the host. Leave free space for the filesystem.

`--ram-positions-mib` is an additional admission budget for resident positional shards and pending metadata. It is separate from `--ram-mib`. A lower nonzero `--reader-limit` can reduce it further. Scratch memory for decoding, pending source batches, caches, allocator overhead, the writer and queries in progress all need headroom. The reader estimate is not a process RSS limit. The decoded posting pool is capped at 64 MiB and the display pool at 32 MiB. On a constrained host, cap the service separately and account for swap and crash dumps. Masked records can keep a shard allocated until its last live page disappears. Monitor memory over repeated edits. A fresh replay of current pages can reclaim that space.

Without reproducible source there is no guarantee of exact cold recovery. The optional index scales with the number of tokens and the vocabulary in each shard. Measure it on a representative collection before choosing the corpus size for a given RAM allowance.
