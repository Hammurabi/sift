# Exact integer factorization of term frequencies

**Keep the sparse control for these inputs.** Extracting shared rank-one rectangles preserved every frequency and query score. Across both languages, the unconstrained trial saved 824 bytes before compression and **cost 720 additional bytes after compression**. A second trial limited to cells that disappeared when subtracted still cost 329 additional compressed bytes. This standalone experiment has no effect on the production reader.

## Model and test

For the term-by-document matrix of body term frequencies, use a small sum of integer outer products and a nonnegative sparse residual.

$$
A = R + \sum_{j=1}^{k} u_j v_j^{\mathsf T}
\qquad
q^{\mathsf T}A = q^{\mathsf T}R + \sum_{j=1}^{k} (q^{\mathsf T}u_j)v_j^{\mathsf T}
$$

Each vector pair records a set of terms and a set of documents. Every intersection in a rectangle contributes one occurrence. To answer a query, accumulate the residual and add the sum of participating query weights once to each document in the rectangle. This needs a term-to-component directory in memory. The query algorithm never expands the rectangle into individual cells. It computes a linear weighted frequency score. BM25 saturation, phrase positions, fields, ranking quality and document reconstruction are outside this test.

[The experiment](../benchmarks/factor15.py) considers each term's document support and pairwise intersections of the 128 most widely supported terms. Each proposal includes all terms containing that support. Larger rectangles go first, with deterministic tie breaks. Keep up to 128 components where the measured reduction in raw residual bytes beats the component's encoded cost. The first variant permits overlapping rectangles whenever all remaining frequencies are positive. The unit-only variant requires each selected cell to equal one before subtraction. This is a greedy heuristic. The component count is an upper bound on the rank of the extracted sum. It says nothing about the rank of the residual or optimality of the decomposition.

Both encodings contain the same header structure, shape and component count. Each factor stores delta-coded term and document IDs with length prefixes. Each residual row stores its length, delta-coded document IDs and term frequencies with a flag for counts above one. The direct control uses zero components. Each complete stream is compressed with zlib level 9. Both omit the common term strings, input documents and any resident lookup structures. These sizes apply only to the frequency matrix.

## Measurements

| Language and variant | Components | Nonzero residual cells | Raw bytes | Compressed bytes | Query accumulations |
| --- | ---: | ---: | ---: | ---: | ---: |
| English direct | 0 | 19,534 | 37,003 | 25,209 | 674,088 |
| English overlapping | 84 | 17,485 | 36,543 | 25,608 | 1,355,200 |
| English unit-only | 44 | 18,553 | 36,771 | 25,387 | 677,322 |
| Arabic direct | 0 | 21,757 | 44,075 | 29,628 | 363,930 |
| Arabic overlapping | 83 | 20,203 | 43,711 | 29,949 | 605,752 |
| Arabic unit-only | 35 | 21,053 | 43,916 | 29,779 | 366,487 |

Removing a single occurrence from a frequent term can leave a residual posting in every affected document. For example, 4,643 English occurrences moved into components, yet only 2,049 residual cells disappeared. Queries then visit both the remaining postings and the factors. Unit-only subtraction curbed that duplication. It still added term-to-component lookups, and neither variant saved compressed bytes. The accumulation counts include residual score updates, component weight additions and component broadcasts for the actual questions. They are operation counts, with no inference about elapsed time.

## Reproduction

Run from the repository root with Python 3.10 or later. The optional directory holds the pinned English and Arabic XQuAD JSON files. Omitting it uses the checksum-verified download helper.

```sh
python3 -I benchmarks/factor15.py > factor15.json
```

The measured run used zlib 1.4 and seed 15015. Each [XQuAD](https://github.com/google-deepmind/xquad) corpus contains 240 paragraphs and 1,190 questions. XQuAD is by Artetxe, Ruder and Yogatama, CC BY-SA 4.0. Python Unicode word extraction follows case folding. Only paragraphs enter factor discovery. The resulting matrices have 6,903 English or 10,337 Arabic term rows. In each variant both streams are decompressed and decoded, the original matrix is checked in full, malformed streams are rejected and every document score is compared for all 2,380 questions plus 512 seeded signed-weight vectors. The output includes input hashes, matrix hashes and the exact byte counts.
