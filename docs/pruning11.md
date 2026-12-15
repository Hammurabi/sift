# Exact OR pruning and SIMD scoring

SIFT 0.11 uses the existing impact blocks. Reading an older segment requires
no conversion, no additional index bytes and no background rewrite. Both
optimizations operate after term lookup, with a fixed snapshot and global
document frequencies.

## Proving that a payload can be skipped

Consider an OR with a rare term and a common one. The best common-term
score may come from a short page. If all pages containing the rare term
are long, adding those two independent maxima can grossly overstate the
best possible result.

Let $U_i$ be the block maximum for term $i$, $w_i$ its largest
weighted frequency and $a_i$ its positive inverse document frequency.
The highest frequency survives as the rightmost point of the existing
convex hull. The current heap threshold is $T$.

1. If the sum of the other terms' weighted maxima falls strictly below
   $T$, a competitive document must contain term $r$. Evaluate this
   sum directly, so a large contribution never needs to be subtracted.
2. Read only the sparse list for $r$ if it is still compressed. Use the
   actual length of each candidate to tighten the other terms' upper bounds.
3. Skip the remaining impact payloads if every bound misses the threshold.
   Otherwise run the ordinary exact scorer, reusing the decoded list.

$$
B(d) = a_r S(w_{r,d}, L_d)
     + \sum_{i \ne r} a_i \min\{ U_i, S(w_i,L_d) \}
$$

Here $S$ is BM25 saturation with the current average length. At fixed
length it increases with frequency. Each argument of the minimum is
therefore an upper bound, including when the page lacks the term. The
implementation inflates comparisons by 64 machine epsilons and admits
ties for the document ID comparison. Only candidates accepted by the
query filters affect the threshold.

The cost guard tries lists of at most 32 rows per 512-document restart,
preferring a materialized list. Enough pending postings must remain to
cover one bound evaluation per candidate per query term. These limits
affect CPU work only. Skipping a payload saves decoding work after the
lexicon lookup. It does not guarantee fewer storage reads.

## Runtime dispatch

| Work | Fast path | Portable path |
| --- | --- | --- |
| Split, single occurrence per field, fixed mask and fixed-width gaps | AVX2 unpacks eight gaps, then a parallel prefix sum reconstructs IDs | Integer bit reader, with direct consecutive IDs for width zero |
| Dense Boolean score window | Four independent double-precision document scores per AVX2 vector | Existing scalar scorer |
| Phrases, mixed field masks, Rice or split-width gap codes | General checked reader | Same reader |

Only x86-64 builds with AVX2 detected at runtime enter the vector kernels.
The score path requires 128 available document slots, at least 96 eligible
candidates and at most four terms. Each vector lane retains the scalar
order of divisions, additions and multiplications. Masks clear stale
weights from earlier windows. Heap updates stay in document order.

## Reproduce the checks

~~~sh
cargo test --locked --release --lib required_or -- --nocapture
cargo test --locked --release --lib posting::lanes
cargo test --locked --release --lib fixed_impact_chunks
cargo test --locked --release --lib measure_posting_codec_lanes -- --ignored --nocapture
~~~

The first command includes an eight-block fixture with reverse IDs, a
filter and late ties. Three common-term payloads must be eliminated. The
reference scorer visits every document, with bitwise score comparisons.
The randomized proof test varies arity from two through sixteen.

The last command reports nanoseconds per reconstructed ID for six-bit
gaps and per score for three terms on a dense window. It alternates
scalar and runtime-selected kernels on identical inputs. These figures
exclude lookup, filters, ranking heap maintenance and transport. Use the
end-to-end benchmark suite for search throughput.
