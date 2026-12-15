# Incremental local shards and federated search

Use [shards15.py](../tools/shards15.py) with Python 3.10+, the adjacent [federation transport](../tools/federate.py) and a SIFT executable. This companion keeps a local collection split into immutable stores. An update rebuilds only the partitions touched by the input URLs. Queries can also include independent SIFT HTTP servers.

## Create and update

```sh
cargo build --locked --release --bin sift
S=target/release/sift
python3 -I tools/shards15.py --binary "$S" --dir cluster update examples/pages.jsonl --shards 9
python3 -I tools/shards15.py --binary "$S" --dir cluster search solar
python3 -I tools/shards15.py --binary "$S" --dir cluster search 'solar energy' --route
```

The first update fixes the number of hash partitions (1–256, default 9) and the storage profile. Nine partitions on disk do not require nine computers. For a compact collection use a fresh path with `update pages.jsonl --shards 9 --compact`. It runs the native `compile` command with Impact 256 and 8,192 terms, then searches with `SIFT_CHAMPIONS=1`. The default profile imports complete text and packs it. Local child processes start with inherited SIFT environment variables removed to avoid accidentally invoking configured services.

A subsequent update can contain new documents, full replacements or deletions. The final row for each URL wins within the update.

```sh
printf '%s\n' '{"url":"https://research.example/cache","title":"Revised","text":"Local cache behavior"}' \
              '{"url":"https://energy.example/field-notes","_delete":true}' |
  python3 -I tools/shards15.py --binary "$S" --dir cluster update - --format jsonl
```

- Send stable, normalized HTTP(S) URLs. The partitioner uses BLAKE2b on the URL after removing the fragment, normalizing the host and omitting default ports. Path case, percent escapes and query order matter. Submit the same normalized spelling on edits. Normalize dot segments before submission.
- Input may be JSONL, WET conversion records or WARC response records. Gzip detection works with concatenated members. Use `--format warc` for WET on a pipe when auto-detection is ambiguous. Conversion records require UTF-8. Response extraction supports UTF-8 plain text and basic HTML with a 2xx status and identity body. It skips chunked or compressed HTTP bodies and unsupported media. The outer archive may be gzip-compressed. It never requests target URLs.
- Check `skipped` for ineligible archive records, including archive metadata. Malformed framing stops publication. JSON rows are limited to 4 MiB and page text to 512 KiB. Each leaf holds at most 50,000 replay rows or 256 MiB of decoded JSONL. Repartition using a fresh directory if a limit is reached.
- The writer uses on-disk SQLite staging, one gzip replay stream per touched leaf and a fixed-size routing summary per leaf and per eight-leaf group. Each summary occupies 64 KiB. Budget separately for the source streams, auxiliary files and older generations. The engine can collapse duplicate bodies within a leaf. Submitted rows and indexed documents are reported separately.
- A writer takes an exclusive `writer.lock`, checks each affected replay digest, builds and checks new stores, then replaces `catalog.json` atomically. A reader pins the catalog it opened. Existing readers can continue to observe the old generation. This does not coordinate remote replicas or guarantee persistence after power loss. A crashed writer can leave a stale lock and unpublished files. Confirm the writer has stopped before clearing a stale lock.
- Deletion removes the URL from subsequent local searches. Older generations and raw replay files may still contain the text. Keep this directory private. Before physically purging superseded files, quiesce all readers and writers and retain every generation referenced by the current catalog. Untouched partitions can still depend on older directories. No automatic cleanup runs.

## Query planning and network scope

By default search fans out across all nonempty local leaves. `--route` tests four Bloom bits per query token against parent summaries, then tests surviving leaves. Plain ASCII conjunctions qualify. Explicit searches with operators, field filters, quotes, prefixes or other scripts fan out. The dictionary uses Python Unicode normalization and regular expressions. SIFT can normalize, tokenize and index text differently, so this optimization can miss hits. Use the default mode for comparison. High-frequency terms or dense summaries can make the filter ineffective. A checked summary with a mismatched digest fails the search.

```sh
python3 -I tools/shards15.py --binary "$S" --dir cluster search 'solar OR wind' \
  --workers 4 --limit 10 --timeout 5 --node west=https://search.example.org
```

Remote queries run only when an origin is supplied. The query goes to every specified remote origin. Each must serve SIFT `POST /api/search`. Set `SIFT_NODE_WEST_KEY` for the `west` example if the server requires a token. The transport accepts up to 16 distinct origins, permits HTTP only on local or trusted private addresses and does not follow redirects. Local names starting with `local_` are reserved. The timeout covers each local subprocess individually and all remote requests together. A partial response includes the responding nodes and errors and returns exit code 1.

Each shard returns up to three times the requested depth, capped at 100. Reciprocal rank fusion sums one vote per distinct shard per URL at `1/(60+rank)`. It ignores incomparable local BM25 scales. Its order may differ from a single store scored with global statistics. Overlapping mirrors can increase a URL's score. Individual remote services do not share the local catalog's snapshot.

## Optional integer ranking

Supply query groups with candidate results in original rank order and explicit integer relevance grades from 0 to 10. Training requires at least one unequal pair. A minimal input row follows.

```json
{"q":"solar energy","results":[{"url":"https://a.example/","title":"Directory","grade":0},{"url":"https://b.example/","title":"Solar energy","snippet":"Solar energy storage","grade":3}]}
```

```sh
python3 -I tools/shards15.py fit train.jsonl > rank.json
python3 -I tools/shards15.py --binary "$S" --dir cluster search 'solar energy' --model rank.json
python3 -I tools/shards15.py --self-test --binary "$S"
```

The trainer uses one pass of pairwise logistic updates. It learns eight signed 8-bit weights for best reciprocal rank, shard agreement, token coverage and substring matches across title, snippet and URL. Search computes integer dots on the fused candidate prefix. Without a model, fusion alone determines order. Use independent held-out judgments before serving a fitted model. The fixture checks mechanics only.

The self-test without a binary covers mixed WET/WARC gzip, incremental updates, retained reader views, routing, failed publication, deletion, filter corruption and ranking. Passing `--binary` additionally exercises native full-text imports, compact compilation, CLI searches, a temporary loopback HTTP node, deduplication and a partial network response.
