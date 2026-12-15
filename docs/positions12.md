# Exact offsets in SIFT 0.12

A term can appear at nearly the same offsets throughout a template, or alternate between short headlines and long articles. A single gap distribution for the whole list can waste space on both. SIFT 0.12 tests alternative encodings on the actual offsets when building a segment. Every retained occurrence keeps its field and its exact position.

## Read path

The split prefix still carries document membership, field frequencies and optional block maxima. A scoring request can stop at that prefix. A phrase request reads the offset lane and resets the gap accumulator for each document and field. Existing ordinary streams and common-column streams still decode. New adaptive lanes use flag 64 in the split header. The enclosing lexicon keeps its own integrity checks.

## Write path

The legacy encoder validates ordering and constructs the baseline. For lists with at least four documents and 240 encoded bytes, the split writer can try the following choices.

* Keep the common-column representation when a single offset dominates and its exceptions are cheap.
* Partition the gaps into groups of 128. Each group can use fixed widths, a minimum plus a truncated binary range, Rice codes, or recursive interpolation of cumulative sums. Interpolation is tried for skewed groups with a 30-bit sum. A zero subtotal reconstructs its entire interval for free.
* For a skewed distribution across the list, encode the exponent of each gap plus one using a 4,096-slot integer rANS table. The lower bits enter the same state as uniform events. A small alphabet keeps table overhead bounded. No precision is lost.
* Retain ordinary offsets if the alternatives fail the byte test.

The adaptive lanes compete on serialized size, including the count, header, table, state and padding. A cost estimate can skip an unpromising rANS trial. The winning adaptive lane must save more than the greater of two bytes or one sixty-fourth of the ordinary lane. For lists under 64 documents, splitting must also save more than four bytes on the entire list. Large lists still allow the existing space premium for block skips and independent frequency scans.

## Limits and checks

Adaptive encoding runs on lanes with at least 64 ordinary bytes and 64 to 262,144 offsets. A phrase decoder uses at most 1 MiB of extra gap storage per active lane. Larger lists keep the existing formats. The decoder checks count, numeric ranges, remaining occurrences, frame padding and rANS frequencies and terminal state. The ordinary scoring path never builds an offset table or a gap buffer.

Run `cargo test offset_modes -- --nocapture` for the round-trip and corruption tests. The mixed-field fixture prints a direct byte comparison against the ordinary interleaved list. It is deliberately synthetic and only measures the posting list. To evaluate total storage, build both versions on the same corpus and compare complete indexes including the lexicon, stored text and metadata.
