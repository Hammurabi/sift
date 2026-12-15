# Exact block pruning in the compact compiler

[blocks15.rs](../src/blocks15.rs) ranks covered positive operands before the ordinary metadata and display stages. It returns one-based IDs with their first-stage BM25 scores. Search reads the full encoded columns and verifies checksums. Skipping a block saves decoding and scoring work. It does not imply a corresponding decrease in disk reads.

## What gets stored

A column stores sorted document IDs and integer term weights. A body occurrence adds five units, a title occurrence adds 25 and a URL occurrence adds two. Each frequency plane competes with a sparse list of corrections to a default weight of five. Each ordinal plane uses recursive median coding. Dense tiles can replace their ordinal stream with a 128-byte bitmap whenever that fits in the same or fewer bytes.

Columns longer than 1,024 postings also try a partition by global document ordinal into tiles of 1,024 consecutive slots. Each nonempty tile has a six-byte directory entry for the tile number, upper bound and payload length. Generation, universe, term identity and the complete encoded bytes are bound by the outer column checksum. During compilation a decode must reproduce every source row. Large columns above 65,536 postings always use tiles to bound the number of uncompressed rows retained for a query. Other eligible columns accept a size premium of at most 12.5% for pruning.

## Why the first-stage result is exact

For term $t$ in tile $b$, let $s_{td}$ be the unscaled BM25 saturation in document $d$. SIFT stores the upward-rounded maximum

$$
M_{tb} = 2^{-14} \left\lceil 2^{14} \max_{d\in b} s_{td} \right\rceil .
$$

Missing operands contribute zero to the OR upper bound. An AND can discard a tile missing any operand. For a single list or a flat OR or AND, SIFT visits tiles in descending order of the sum of $M_{tb}$ times the global inverse document frequency of each term. Unsplit columns supply exact local maxima after a single decode. Every contribution is nonnegative. Bounds and document scores accumulate in the same query order, preserving floating-point monotonicity. A tile is skipped only if the heap is full and its weakest score **strictly exceeds** the tile bound. Equal scores remain eligible for the smaller-ID tie break.

A dense AND can also intersect the raw membership bitmaps before touching frequency payloads. On x86-64 targets with SSE2, the intersection processes 128 bits at a time. Other targets use the same operation on 64-bit words. If no bit survives, the tile needs no frequency decode.

Metadata boosts, citation checks and any optional reranker remain downstream. The heap limit is the requested first-stage window, which can be larger than the visible result count. This correctness statement applies to the supplied complete operands and that window.

## Reproduce the checks

```sh
cargo test --locked --release --lib blocks15 -- --nocapture
```

The test emits `BLOCKS15` JSON for a synthetic, deliberately clusterable corpus of 32,768 slots. It compares each result and floating-point score to exhaustive evaluation for OR and AND at depths 10 and 1,101. The first six tiles contain the strongest contributions. Another test uses complementary memberships and checks that all frequency decodes can be skipped. Other cases include mixed short and tiled lists, repeated operands, tied scores, gaps, extreme weights, malformed encodings and a partial final tile.

The counters report tiled operands considered, tiled payloads decoded and postings scored. The synthetic result demonstrates the mechanism. Real workload latency must be measured separately.
