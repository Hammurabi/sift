# More dimensions or different features?

**On these questions both helped.** With 64 bytes per document code, increasing word features from 512 to 1,024 dimensions improved nDCG@10 by 0.0637 in English and 0.0881 in Arabic. At 512 dimensions, adding character trigrams improved nDCG@10 by 0.0383 and 0.0684 respectively and left the total file size unchanged. The effect of dimensionality depends on the encoder, feature distribution, quantization and corpus. These are signed hashed lexical vectors and should be tested separately from a neural embedding model.

![Word features and character trigrams at a fixed code width](dimensions15.svg)

[The benchmark](../benchmarks/dimensions15.py) uses 240 English paragraphs with 1,190 questions and the corresponding Arabic collection with 1,190 questions. Each question has one designated source paragraph. A hit at one-based rank $r\le10$ receives $1/\log_2(1+r)$, otherwise zero. Values in the three middle score columns average this gain. The last two columns measure top-ten paragraph overlap against the corresponding floating-point vectors, out of 11,900 slots per language. The reference itself changes with the input features and dimensionality.

| Language | Word + trigram | Dimensions | Fixed file B | Float | Fixed 64 B | Ranking | Fixed shared | Ranking shared |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| English | No | 128 | 16946 | 0.5654 | 0.5352 | 0.5237 | 75.4% | 73.6% |
| English | No | 512 | 20018 | 0.8269 | 0.7097 | 0.5933 | 56.6% | 55.2% |
| English | No | 1024 | 24114 | 0.8855 | 0.7734 | 0.6131 | 60.1% | 52.6% |
| English | Yes | 512 | 20018 | 0.8722 | 0.7481 | 0.6362 | 51.9% | 54.4% |
| English | Yes | 1024 | 24114 | 0.9210 | 0.7916 | 0.6830 | 55.9% | 50.8% |
| English | Yes | 2048 | 32306 | 0.9416 | 0.8305 | 0.7203 | 57.8% | 52.7% |
| Arabic | No | 128 | 16946 | 0.3614 | 0.3224 | 0.3196 | 71.5% | 70.5% |
| Arabic | No | 512 | 20018 | 0.6396 | 0.5148 | 0.4167 | 49.3% | 51.2% |
| Arabic | No | 1024 | 24114 | 0.7397 | 0.6029 | 0.4980 | 55.1% | 49.5% |
| Arabic | Yes | 512 | 20018 | 0.7230 | 0.5832 | 0.4818 | 46.7% | 48.6% |
| Arabic | Yes | 1024 | 24114 | 0.8160 | 0.6238 | 0.5138 | 48.7% | 45.6% |
| Arabic | Yes | 2048 | 32306 | 0.8680 | 0.6848 | 0.5721 | 50.5% | 47.5% |

The rank-sensitive allocator that improved nearest-neighbor recall on the [synthetic holdout](semantic15.md#independent-synthetic-holdout) scored worse than fixed-width codes on **all twelve** configurations in this table. It estimates decision boundaries using the document vectors themselves. A question may have a very different distribution from a paragraph. This is a plausible explanation to test. These results favor keeping fixed 64-byte codes for this representation. They also show that agreement with the floating ranking and relevance can move in opposite directions.

## How to interpret 64 bytes

Each code contains **512 bits**. A five-byte descriptor leaves 472 bits for residual data, which can consist of selected coordinates and indices, or transformed values at one or more bits per coefficient. A vector can have more dimensions than the number of stored coefficients. At fixed code width, the representation must trade coverage for precision.

The four prototypes store half-precision coordinates and add eight bytes per input dimension to each file. At 512 dimensions the codebook costs 4,096 bytes. At 2,048 dimensions it costs 16,384 bytes. Total fixed-width file sizes also include 15,360 bytes for 240 document codes and the ID frame, header and checksum. The ranking allocator has the same **maximum file budget** for each comparison. It can leave a few unused bytes. The external feature hashing stage and its document-frequency dictionary are excluded from both file sizes. Comparing code sizes alone understates total search storage.

## Procedure

- Case fold and normalize to NFC. Extract Unicode word runs excluding underscores. The trigram variant also uses character triples within a word padded with a start and end marker. The trigram weight multiplier is 0.35.
- Accumulate each feature with weight $(1+\ln f)(1+\ln((N+1)/(\mathrm{df}+1)))$. Only the paragraphs supply document frequencies. Use the low bits of a 64-bit BLAKE2b fingerprint as the coordinate and the high bit for sign. Normalize each projected vector to unit length.
- Fit four prototypes on the paragraphs alone, encode the documents, reopen the index, then score the questions. Exhaustive scoring of each decoded document uses cached residual digits to reduce benchmark time. Every 53rd question is also run through both normal and exhaustive search in the actual reader. All 23 checks per row and policy matched exactly. No timings are inferred from this offline evaluator.
- The 1,024- and 2,048-dimensional trigram runs were added after the initial measurements. The original eight comparisons were reproduced exactly on rerun. These are development results on a small benchmark. No relevance labels were used to fit the codes.

## Fixed-width combinatorial coordinates

[The second experiment](../benchmarks/combinadic15.py) takes an entirely different route to 64 bytes. It constructs a set of hashed lexical axes. One code records the selected axes and their counts, clipped to four. For a universe of $N$ possible axes, there are $\binom{N}{k}4^k$ distinct records with exactly $k$ entries. Choose the largest $K$ with

$$
\sum_{k=0}^K \binom Nk 4^k \le 2^{512}.
$$

If the sorted coordinates are $0\le a_1 < \cdots < a_k<N$, each with a weight $1\le w_i\le4$, the writer stores a single integer in little-endian order.

$$
C = \sum_{j=0}^{k-1}\binom Nj 4^j
  +4^k \sum_{i=1}^k \binom{a_i}{i}
  +\sum_{i=1}^k (w_i-1)4^{i-1}.
$$

The first term partitions code space by record length. The second ranks the coordinates in colexicographic order. The last packs the weights. This leaves room for **36 coordinates from 65,536 possibilities**, each with a two-bit weight, in 64 bytes. It also handles every shorter record without an extra length byte. The decoder recovers the length, then binary-searches the largest admissible coordinate at each step. Boundary, randomized, malformed and all corpus codes are checked.

The coordinate representation is exact after selection. Hash collisions, omitted terms and frequency clipping discard information. The builder projects case-folded Unicode words with BLAKE2b, ranks axes by log-scaled frequency times inverse document frequency and selects at most $K$. At search time, it rebuilds document frequencies, lengths and postings solely from the decoded codes. Distinct query axes contribute BM25 scores. Nonpositive results are discarded. The **unhashed** control uses original terms with the same cap and clipping, so ties and the surviving terms can differ. The uncapped word-frequency controls reached 0.9600 for English and 0.8888 for Arabic.

| Axis bits | Possible axes | Retained axes | English unhashed | English coded | Arabic unhashed | Arabic coded |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 12 | 4096 | 53 | 0.8442 | 0.7948 | 0.7603 | 0.6827 |
| 14 | 16384 | 42 | 0.7745 | 0.7636 | 0.7445 | 0.7271 |
| 16 | 65536 | 36 | 0.7468 | 0.7500 | 0.7332 | 0.7179 |
| 18 | 262144 | 31 | 0.7605 | 0.7617 | 0.7130 | 0.7038 |
| 20 | 1048576 | 27 | 0.7443 | 0.7421 | 0.7044 | 0.6960 |

All five coordinate widths cost 15,360 bytes for 240 document codes. This excludes document metadata, passage text, checksums and in-memory lookup structures. The highest English value occurred with 4,096 axes. Arabic peaked with 16,384. A larger universe reduces collisions but buys fewer selected coordinates. The experiment is a stand-alone lexical codec. Its result has no effect on literal evidence or native web retrieval.

## Reproduce

Run from the root with Python 3.10+ and the standard library. The optional positional argument is a directory containing the pinned XQuAD files. Without it the scripts use the existing download helper.

```sh
python3 -I benchmarks/dimensions15.py --workers 4
python3 -I benchmarks/combinadic15.py
```

Both scripts use [XQuAD](https://github.com/google-deepmind/xquad) by Artetxe, Ruder and Yogatama, CC BY-SA 4.0. [Raw metrics and corpus hashes](measurements-0.15.json) include rank-list digests for reproducibility.
