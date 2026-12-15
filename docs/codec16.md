# Exact weighted columns

[The immutable column codec](../src/codec16.rs) stores a sorted set of distinct zero-based document ordinals and one positive integer per ordinal. The caller supplies the ordinal universe of up to one million documents. Weights retain the original integer fifths used by the lexical scorer. A column containing all documents once needs a count and a single weight. It needs no ordinal payload.

The compiler compares the actual number of bits for each available representation. Membership and weights are independent, so selecting the two minima also minimizes their combined bit count. The winner of each trial is identified by two bits. The two payloads share the same last byte. The outer storage format supplies column boundaries and integrity checks. Further compression of a group can favor a different representation than the shortest individual bit string.

## Ordinals

1. **Interpolative coding.** Store the median in the remaining valid interval using truncated binary, then recurse on the two subintervals. A full subinterval costs zero bits.
2. **Combinatorial rank.** For a sorted set $a_1 < \cdots < a_k$ drawn from $m$ positions, encode its colexicographic rank $\sum_{j=1}^k \binom{a_j}{j}$ in $\lceil \log_2 \binom{m}{k}\rceil$ bits. Recover each coordinate from largest to smallest by binary search. The writer limits this trial to sets of at most six ordinals, eight when $m \le 100000$ and ten when $m \le 22000$. These limits keep intermediate products inside unsigned 128-bit arithmetic.
3. **Elias–Fano.** For $k$ stored ordinals use $\lfloor\log_2(m/k)\rfloor$ low bits per value, then unary gaps for the high digits. The count makes a final run of zeroes unnecessary.
4. **Runs.** Encode the gap plus one and the length for each maximal contiguous run with Elias gamma integers.

Trials two through four use the missing ordinals when the column covers more than half the universe. The population count determines when to invert membership. The weight sequence always belongs to the original positive ordinal set.

## Weights

A reversible permutation assigns small codes to common weights. The candidates are a constant, an independent gamma stream, a sequence of gaps and exceptions to weight five, and an adaptive arithmetic stream for lists of at least 32 weights. A constant is stored once. The sparse code omits the default symbol from the exception alphabet.

The arithmetic coder tracks binary counts for the unary lengths of the gamma words. It conditions the first six remaining digits on their binary prefix and pools subsequent decisions by depth. Counts start from one on each side and reset for every column. A 32-bit interval and 64-bit intermediate products suffice under the document cap. Sending the exact low endpoint at termination pays 32 bits to give the decoder fixed lookahead and an endpoint check. This cost participates in selection.

## Validation

The empty list is one zero byte. Other lists start with a set bit, the gamma-coded positive population, the two method tags and their payloads. The decoder checks the universe, population, rank and run bounds, monotone IDs, arithmetic endpoint, padding and absence of trailing bytes. The container must bind each column to its identity and universe. A syntactically valid code can still represent the wrong values if bytes are substituted.

Run the tests from the repository root.

```sh
cargo test --locked --release --lib codec16
```

The tests cover all subsets of universes through twelve ordinals, each applicable membership method independently, high combinatorial ranks at all supported limits, arithmetic round trips with extreme weights, dense and sparse columns, truncation and malformed inputs. Exactness here applies to the supplied rows. Which rows and terms the compiler keeps is a separate retrieval decision.
