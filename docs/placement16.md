# Joint geometric placement

[The native layout pass](../src/placement16.rs) chooses a candidate physical order for an immutable snapshot. It places documents together when they share features such as domain names, words, phrases or text fragments. A feature key stands for a shared selector, so a group of documents can contribute to one geometric cost without materializing a dense tensor. The same document can belong to many such groups.

The algorithm extends the [planar half-perimeter objective](release13.md#arithmetic-tensor-geometry) to a discrete geometry tied to storage blocks. The score is a heuristic for correlated data. It has no conversion factor to bytes or runtime. Compare the output of the actual codec, including the ordinal map, to judge storage performance. Physical rank must never replace a source ID in a relevance tie.

## Geometry

Each independent 4,096-document window maps physical slots to a 64 by 64 grid by alternating their bits between the two axes. This Morton order maps each aligned 16-row block to a 4 by 4 region. Each 256-row block occupies a 16 by 16 region. An incomplete final region uses only the slots it needs.

For a feature's support $S$, write $r(f)=\max_{p\in S} f(p)-\min_{p\in S} f(p)$. The geometry uses

$$
W(S)=4\big(r(x)+r(y)\big)+3\big(r(x+y)+r(x-y)\big).
$$

This equals the half-perimeter of the convex hull in the norm $4(|x|+|y|)+3(|x+y|+|x-y|)$. Following the boundary of a convex polygon gives a total variation of twice the range of each projection. Summing those variations proves the formula. Coincident points cost zero. Two points cost their distance in that norm. The implementation therefore needs only eight extrema. Evaluating $W$ again after dividing both coordinates by four with integer truncation gives the coarse geometry $W_{16}$.

## Block cost and entropy

For a feature shared by $m$ documents, let $c_{b,j}$ be the number of those documents occupying block $j$ at scale $b$, and let $B_b$ count the occupied blocks. The histogram term uses

$$
Q(k)=k\lfloor\log_2(k^8)\rfloor,\quad Q(0)=0,
\qquad E_b=Q(m)-\sum_j Q(c_{b,j}).
$$

$E_b/8$ approximates $m$ times the empirical Shannon entropy of the block labels in bits. It rewards a concentrated distribution even when the number of occupied blocks is unchanged. For example, four occurrences split 3 and 1 cost less than four split 2 and 2. Integer powers and integer logarithms keep decisions reproducible.

Let $D$ be the distance between the first and last occupied physical slots, $n$ the window size and $a$ the maximum sampled multiplicity within one document. The weighted cost per selector is

$$
w\left[W+2W_{16}+\lfloor D/8\rfloor+
128(B_{16}+2B_{256})+4(E_{16}+E_{256})\right]
$$

with $w=\lfloor\log_2(a+1)\rfloor(1+\lfloor\log_2(n/m)\rfloor)$. The first factor measures the sampled range of a selector and the second favors rarer supports. The coefficients are engineering choices. The planar result alone implies no improvement for this weighted cost.

## How the order is chosen

1. Keep the first 16 keys and systematically sample the rest for a maximum of 64 keys per document. Retain selectors shared by 2 through 64 documents and omit universal selectors. Duplicate keys within a row affect the multiplicity weight, with only one incidence per document. Hash collisions affect only placement.
2. Grow a candidate using recency and shared labels within 16- and 256-slot blocks. Start with the earliest available document when scores tie. A selected feature awards its unplaced members four times its weight for recency, three times its weight when first opening a small block and once its weight when first opening a large block. Recency decays by half at each selection.
3. Compare the complete heuristic score to source order and start from the cheaper one. Source order wins ties.
4. Try up to $\lceil n/2\rceil$ seeded exchanges, targeting a slot in the block of a document sharing a feature with the current one. Recompute just the features incident to exactly one exchanged document. A shared feature keeps its original support coordinates. Accept strict decreases only.

The output maps physical slots to source row indices. Scratch is local to one window with at most 262,144 sampled occurrences. The greedy selection scans at most 4,096 candidates per row. A singleton or empty window and windows without retained factors preserve source order.

## Verification

Run the native checks from the repository root.

```sh
cargo test --locked --release --lib placement16
```

The tests cover all Morton positions, exact hull values, entropy inequalities, empty and skewed input, independent windows, permutation validity, repeatability and nonincreasing cost. In a synthetic fixture with 512 interleaved rows, 32 domain groups and 64 smaller evidence groups, the predicted cost drops from 3,872,256 to 465,344 in the objective's own units. Each domain group then occupies one 16-row block. This controlled case measures the layout mechanism only.
