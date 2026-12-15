# Conditional posting lists in Atlas

A posting records a document ordinal and its exact integer term weight. A second list can sometimes describe its postings more cheaply by referring to the first. [The encoder](../src/edges16.rs) always measures a direct list, then tries conditional representations. The shortest measured payload wins, counting the mode tag, any stored parent name and all inner framing. Equal sizes keep the earlier choice.

## Relative coordinates

Consider an ordered phrase that occurs in 600 pages among a million. Suppose 2,000 pages contain all its words. Intersect the word lists, sort the result by document ID and store only the 600 ranks within that intersection. Under a uniform-set model the membership cost falls from $\log_2\binom{1000000}{600}$ to $\log_2\binom{2000}{600}$ bits. The real cost depends on gaps, the integer weights, headers, other compression and the work of decoding the parents.

The compiler first checks containment of **every** target posting. A page containing both words is only eligible for a relative coordinate. It acquires a phrase posting only when that coordinate appears in the saved phrase list. The original verified phrase weights survive. A title or URL list can use the same technique with the unrestricted word as its parent.

## Conditional formats

| Tag | Method | Dependency |
| ---: | --- | --- |
| 0 | Direct [integer column](../src/codec16.rs) | None |
| 1 | Global insertions, replacements and deletions | Explicit earlier operand |
| 2 | Ranks within a verified superset | Explicit earlier operand |
| 3 | Global insertions, replacements and deletions | Reconstructed evidence prediction |
| 4 | Ranks within the prediction | Reconstructed evidence prediction |
| 5 | Title or URL ranks | Underlying word inferred from the field key |
| 6 | Phrase ranks | Intersection of the two or three constituent word lists |
| 7 | Local edits and global insertions | Reconstructed evidence prediction |

Tags 1 and 2 carry a two-byte little-endian length and the full UTF-8 parent key. The encoder examines at most four explicit candidates supplied by the caller. It limits work on imbalanced lists, and the snapshot builder controls the ordering and depth of dependencies. Only previously available operands can be referenced. A phrase intersection can depend on several parents. Recovery uses the materialized earlier rows and never recursively chases on-disk links.

### Editing a predictor

At a new document ID an edit contains the actual weight. At an existing ID the old weight would be redundant, since unchanged rows are omitted. Use that redundant value to signal deletion. Before compressing each such edit, exchange the old weight with the codec's cheap default of five. Applying the same exchange during decoding restores the edit. The convention leaves every positive 32-bit weight representable, including a replacement by five.

For example, suppose a retained passage predicts a weight of ten for one page. If the true weight is ten, omit the edit. A deletion emits five. A replacement by five emits ten. Other replacements retain their value.

Tag 7 divides the edits into two disjoint domains. Replacements and deletions use **ranks within the evidence matches**. Insertions outside the prediction use global IDs. The first stream length occupies one byte for lengths 1 through 254, or a marker of 255 plus a little-endian 32-bit length. The reader rejects an insertion that overlaps a prediction. A prediction reconstructed from a retained excerpt is useful even when it misses many postings, provided the corrections still save bytes.

## Correctness and cost

These methods preserve all rows supplied to this layer. Coverage still depends on which columns and passages enter the snapshot. A strict quotation must pass the separate evidence verifier. A byte saving here does not guarantee a smaller complete file after outer compression or faster search. Integrity protection for the key, universe, parent contents and payload belongs to the enclosing snapshot.

Run the Rust checks from the repository root.

```sh
cargo test --locked --release --lib edges16
```

The tests cover exact phrase and field ranks, repeated words, Unicode keys, changing memberships, maximum integer weights, missing parents, invalid links, truncated streams and overlap between the two edit domains.
