# Packed vector routing

The size of a binary vector is only part of its on-disk cost. A 64-byte code in the standard layout also pays for a row in `vector_codes` and entries in six SQLite expression indexes. The optional packed layout keeps one ordinary primary-key row per code and replaces those six per-document indexes with three directories of compressed posting lists.

## Try a new collection

Set `SIFT_VECTOR_INDEX=packed` on the first writer open, or on an existing store with no vector rows. On Linux, try the following commands with a JSONL file containing explicit embeddings.

```sh
SIFT_VECTOR_INDEX=packed sift --dir ./vectors init
sift --dir ./vectors import vectors.jsonl
sift --dir ./vectors pack
sift --dir ./vectors check
sift --dir ./vectors stats
```

An existing populated vector store uses its current layout. To compare layouts, import the same data into two empty directories, one with the default `sqlite` layout and one with `packed`. SIFT records the layout on disk. Future invocations can omit `SIFT_VECTOR_INDEX`. A conflicting choice fails at writer open. The [embedding model and projection settings](projections11.md) still need to match the collection.

`stats.vector_index` reports the layout. For a packed collection it also reports band count, maximum leaf size, flush threshold and pending edits. To measure storage, include `vector_codes`, `vector_meta`, `vector_radix` and `vector_delta`. The directory can also include unused SQLite pages and transaction files. For a fair comparison include `vector_band_*` on the standard store.

## Layout and retrieval

1. Three disjoint 24-bit prefixes start at byte offsets 0, 6 and 12 of the sign code. A 16-byte code has all three. Product-quantized residual bytes are used for scoring and never enter the routing key.
2. Each prefix tree starts as one leaf. If more than 128 IDs occupy a leaf, the writer splits on the next sign bit and recurses locally. Equal 24-bit keys split by document ID so a duplicate-heavy bucket stays bounded.
3. A leaf stores sorted document IDs as gaps. For gap `g = id − previous − 1`, Rice coding emits the quotient `g >> k` in unary followed by the low `k` bits. The writer uses the integer log of the mean stride, with a minimum stride of one. This keeps the sum of unary quotients below twice the posting count. An eight-byte BLAKE3 tag binds the payload to the leaf address.
4. A query looks up the leaf for each band, then probes one-bit changes and pairs of less certain signs. Local prefix depth controls the probe width. Filtered queries try additional pairs. Exact duplicate prefixes alternate between the earliest and latest ID range across bands. The reader deduplicates candidates by ID and fetches the full code for scoring.
5. The ranker periodically recomputes a conservative top-k cutoff. Progressive scoring can drop a code only when its remaining coordinates cannot reach the cutoff. Equal scores retain the ascending document-ID tie break.

Unfiltered vector queries through 4,096 vectors use an exact scan of the stored codes. The corresponding threshold for filtered queries is 16,384. Above those thresholds probing is approximate. A candidate can be missed, especially in a heavily populated duplicate bucket. The three-band search and the standard six-band search need separate recall measurements. Structured queries that rerank known lexical candidates use the primary codes directly.

## Writes and integrity

Triggers journal the first pre-edit key and maintain it across repeated updates to a document. Search scores pending codes directly and omits their old postings. Deleting the document cascades to its code. A pending deletion cannot return an old result.

Normal document batches publish edits in groups of 4,096. Running `pack` also seals a shorter tail. Publication groups edits by leaf, changes only affected leaves and uses SQLite transactions. A rollback restores the prior directory and journal. A sequence of scattered edits can still touch many database pages. The directory does not merge underfilled prefix leaves after mass deletion.

`check` verifies checksums, directory continuity, ID ordering, pre-edit membership and the document count in every band. It reads the routing keys in the same snapshot. A full check costs additional reads.

## Reproduce

```sh
cargo test --locked --release --lib vector::radix::tests
cargo test --locked --release --lib measure_radix -- --ignored --nocapture
```

The diagnostic creates 100,000 deterministic sign codes at each width, starts from an empty initialized vector schema, seals pending edits and counts the growth in live SQLite pages. It includes vector routing and the code table. It excludes existing document rows, empty schema pages, the WAL, model artifacts and crawler state. Its one known-vector lookup is an integration check only. Evaluate semantic quality separately using held-out queries.
