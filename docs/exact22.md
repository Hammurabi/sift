# Exact lexical phrases in a rolling snapshot

0.22a adds an optional version 5 snapshot. A quoted phrase requires consecutive normalized tokens in one field of a live document. The display passage can be shorter than the indexed text. Use this experiment when losing a phrase is more costly than the extra disk space and query latency. Check the [measured limits](snapshot22.md) before sizing a store.

## Start a separate collection

Use a fresh directory on the intended volume and keep the original input available for replay. Version 4 discards some words and positions. They cannot be recovered from that index. The version 5 policy persists in SQLite, and an explicit exact request against an existing version 4 store fails. Keep older binaries away from version 5.

The following example assumes a local release build of the branch. Choose a storage limit appropriate for the volume and leave room for operating system files, recovery, logs and other processes.

```bash
cargo build --release --locked --bin sift
SIFT=./target/release/sift
DIR=/data/sift/exact-trial

"$SIFT" --dir "$DIR" --balanced --snapshot-swap --exact-phrases \
  --max-storage 8GiB --ram-mib 4096 --staged \
  import /data/incoming/collection.wet.gz --format wet --tier auto --publish-pages 20000

"$SIFT" --dir "$DIR" check
"$SIFT" --dir "$DIR" search --lexical -- '"climate change"'
"$SIFT" --dir "$DIR" search --lexical -- 'intitle:"climate change"'
```

Check the import counts and stop reason. Append windows accept new URLs and distinct bodies. A conflicting URL needs the standard recrawl path. Earlier completed windows survive an interrupted import. Replay the same retained input after recovery. For a manual update, omit `--publish-pages` and publish with `"$SIFT" --dir "$DIR" atlas refresh`. The normal scheduler can also publish pending edits. A withdrawal masks the prior version before its replacement becomes visible.

To serve just the existing collection on loopback, use the following command.

```bash
"$SIFT" --dir "$DIR" --ram-mib 4096 serve --bind 127.0.0.1:8080
```

For continuous collection use the [split service setup](../deploy/ubuntu/split21.md) with the 0.22a binary and an already initialized version 5 directory. Keep the existing installation and its mount guards separate from this trial. The measurement covered WET imports, simulated edits and recovery. No production service was replaced.

## Interpret the response

- `"cafe creme"` can match `CAFÉ—crème` under the same unicode61 normalization as the positional control. White space, punctuation and case can differ. Word order and adjacency must hold. Title, URL and body have independent position spaces.
- `"solar wind tunnel"` cannot match separate occurrences of “solar wind” and “wind tunnel”. A repeated token consumes one position per occurrence. Overlapping matches count toward ranking.
- A supported lexical response has `phrase_exact=true` and `partial=false`. The API retains the normal pagination and ranking window. The query parser accepts up to 2,048 input bytes and 64 query elements. A quoted phrase is one element.
- Use `evidence_only=true` when the caller must display a verifiable excerpt. Only retained text can establish a literal source span. A valid occurrence far down a long page can satisfy lexical search and still be absent in evidence-only results. A missing quotation does not establish that the source lacks the phrase.
- Search, batch, verification and standard context or research requests use the published snapshot. Prefix expansion, metadata filters, recent sorting, semantic searches and exploration fall outside exact lexical mode. Check warnings and partial flags. Optimized evidence packing is unavailable for version 5. Endpoints that need complete SQL document rows, such as similarity and explanation, do not have equivalent snapshot coverage.

## How a query is verified

The writer tokenizes all three accepted fields before retiring the draft. It assigns each occurrence a field and an ordinal. Sorted per-word lists carry document and position gaps. Front-coded dictionary blocks have restart keys. Larger postings are read separately. The in-memory directory also holds ranking signals, lengths and links to compressed display groups.

The encoder proposes common successors by majority vote. It measures actual pair counts, contracts nonoverlapping pairs and repeats for up to five levels. This can share a repeated template across pages in the same range, including across hosts. A rule spans at most 32 tokens. Each word stores offsets relative to shared starts and a residual list for exceptions. Every transformed list is decoded and compared to the original. The writer compares the two encoded dictionary sizes including shared rules, retaining direct columns if the transformation loses. Rules are optional and word positions remain exact across rule boundaries.

The reader starts with a short encoded list as a proxy for rarity. For an occurrence of query word i at offset p, the only possible start is p minus i. A 64-bit cyclic mask rejects disjoint offsets cheaply. Every survivor must then agree on the document, field and exact start coordinate. A mask collision cannot prove a match. Runs of the same word use sorted endpoint distances to count consecutive positions. The 32-token rule width and the 64-bit mask period impose no phrase length cap.

The reader computes global document frequencies over the live ranges. It verifies phrase membership before lexical top-window selection, breaks ties by document ID and then applies the normal boosts. It can discard candidates below the current lexical window boundary. No fixed 4,096-candidate allowance ends verification. Compaction translates surviving document ordinals and preserves the original positions without parsing the shorter display again.

## Resource and recovery limits

- Watch `atlas_reader` on `/api/stats`. Check `disk`, `exact_phrases`, `segments`, `grammar_segments`, the document count and the publication number. Compare the latter with `atlas.publication`. A stale view can still answer searches.
- Each live range holds an open file descriptor. Large imports normally use about one range per 4,096 pages. Smaller windows, vocabulary and token limits can raise the count substantially. Leave headroom for overlapping readers, sockets and database files. On Linux check the service's open file limit. Combine small windows or compact when appropriate. A million-page test does not establish billion-page viability.
- Activation streams a manifest hash for each newly opened file. Each later dictionary, external posting and display block read checks its own digest. Reader admission accounts for retained range metadata. Concurrent queries, scratch decoding, SQLite and the OS cache need extra room. Writer memory is a separate measurement. The RAM setting is a planning input.
- The [0.21 recovery procedure](recovery21.md) applies to version 5. Preallocation, the WAL pause threshold, explicit free-space allowance, optional reserve and reader separation address different failures. Retired files can still occupy physical blocks while older readers hold open handles. Monitor free space and inodes on the actual volume as well as the logical store budget. Do not rely on a logical limit alone.
- Keep a verified independent backup. Forced termination and simulated write errors exercise software recovery. They cannot guarantee survival of media faults, power loss during a device flush or simultaneous loss of the database and backup.
