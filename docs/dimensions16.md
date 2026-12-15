# Does a wider vector help under a 64-byte limit?

**8,192 maximum dimensions was the best shared setting on the development questions.** The selected configuration lets each paragraph choose a smaller coordinate space if it can keep more useful features that way. Mean nDCG@10 on held-out article groups was **0.8985 for English and 0.8233 for Arabic**. The highest available dimension was 262,144.

[The standalone experiment](../benchmarks/dimensions16.py) represents words and character trigrams as sparse hashed lexical features. It needs no external embedding model, learned vocabulary or prototype codebook. It evaluates paragraph ranking independently of SIFT's web index, quotation verification and native search timings. A hash collision can count as a match, so the scores cannot certify a quotation.

## Selecting one policy for both languages

Each [XQuAD](https://github.com/google-deepmind/xquad) language contains 240 paragraphs and 1,190 questions. The two versions have corresponding blocks of five paragraphs per article. The evaluator reserves every fourth article's questions for evaluation, with the same split in both languages. Each corpus contributes 894 development questions and 296 questions from the other 12 articles. All paragraphs are indexed. Only paragraph features enter code fitting.

The selector maximizes the unweighted average of the two development nDCG@10 scores over 30 policy and dimension combinations. It breaks ties by smaller dimension and then policy name. For a question whose designated source appears at rank $r\le10$, the gain is $1/\log_2(1+r)$. Missing sources earn zero. The test articles are held out from this selection only. The collection has also been used in [earlier experiments](dimensions15.md), so a different corpus is needed for an independent generalization test.

| Language | Policy | Development nDCG@10 | Held-out nDCG@10 | First / 296 | Top ten / 296 |
| --- | --- | ---: | ---: | ---: | ---: |
| English | Normalized words | 0.9068 | 0.8985 | 240 | 292 |
| Arabic | Normalized words | 0.8314 | 0.8233 | 215 | 271 |

One policy can hide differences between languages. At the same ceiling, adding trigrams to the selected normalized representation raised held-out Arabic to 0.8573 and lowered English to 0.8370. This observation is a reason to test per-language policies on new data. The shared selection above remains fixed.

## Dimension sweep

The table shows nDCG@10 on all 1,190 questions per language. The two fixed policies always use the requested width. The three adaptive policies may choose any of the tested dimensions up to that ceiling. The capacity column is the maximum number of distinct axes in the fixed 512-bit set code. The uncompressed control keeps every distinct hashed word and trigram axis. Removing hashing and selection entirely yielded 0.9535 on English and 0.9416 on Arabic for that feature set.

| Language | Axes | Capacity | Uncompressed | Words | Hybrid | Radix | Normalized | Mixed |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| English | 2,048 | 86 | 0.8853 | 0.8710 | 0.7551 | 0.8693 | 0.8865 | 0.7498 |
| English | 4,096 | 70 | 0.9227 | 0.8794 | 0.8291 | 0.8849 | 0.8987 | 0.8377 |
| English | 8,192 | 60 | 0.9419 | 0.8689 | 0.8535 | 0.8931 | 0.9048 | 0.8562 |
| English | 16,384 | 53 | 0.9482 | 0.8477 | 0.8528 | 0.8976 | 0.9053 | 0.8435 |
| English | 65,536 | 42 | 0.9526 | 0.7935 | 0.8424 | 0.8813 | 0.8940 | 0.8435 |
| English | 262,144 | 36 | 0.9535 | 0.7611 | 0.8377 | 0.8716 | 0.8826 | 0.8435 |
| Arabic | 2,048 | 86 | 0.8058 | 0.7098 | 0.8211 | 0.7094 | 0.7878 | 0.8142 |
| Arabic | 4,096 | 70 | 0.8941 | 0.7354 | 0.8403 | 0.7402 | 0.8227 | 0.8528 |
| Arabic | 8,192 | 60 | 0.9242 | 0.7225 | 0.8334 | 0.7534 | 0.8294 | 0.8475 |
| Arabic | 16,384 | 53 | 0.9375 | 0.7198 | 0.8217 | 0.7592 | 0.8274 | 0.8455 |
| Arabic | 65,536 | 42 | 0.9413 | 0.7488 | 0.8204 | 0.7490 | 0.8139 | 0.8455 |
| Arabic | 262,144 | 36 | 0.9412 | 0.7319 | 0.7946 | 0.7442 | 0.8068 | 0.8455 |

- **Words** uses case-folded NFC word runs without underscores. **Hybrid** adds character triples inside each word, padded once on the left and right.
- **Radix** chooses the word resolution per paragraph. **Normalized** adds NFKC, mark removal, selected Arabic letter folds and prefix stripping, and a final-s rule for longer English words. These heuristics can conflate unrelated terms.
- **Mixed** adds character trigrams to normalized words before choosing a resolution. The feature types occupy the same hashed space and receive equal weight.

The uncompressed English control rose from 0.8853 at 2,048 axes to 0.9535 at 262,144. The fixed word code fell from 0.8710 to 0.7611 over the same range. Higher resolution reduces collisions. Each coordinate also costs more to specify, so fewer terms survive.

## The code

The encoder projects a feature to the low $b$ bits of a 64-bit BLAKE2b fingerprint. At each resolution it counts occurrences after projection. If a coordinate occurs $f$ times in one paragraph and $d$ of the $N$ paragraphs contain it, the selection value is

$$
g = (1+\ln f)\ln\left(\frac{N+1}{d+0.5}\right).
$$

The encoder keeps the coordinates with the highest values. An adaptive record spends three bits on a resolution tag. The remaining $B=509$ bits store a binary set, compared with $B=512$ for fixed widths. For a space of $M=2^b$ coordinates, the capacity $K$ is the largest integer satisfying

$$
\sum_{j=0}^{K} \binom{M}{j} \le 2^B.
$$

For the selected sorted set $a_1<\cdots<a_k$, the stored integer is

$$
\sum_{j=0}^{k-1} \binom{M}{j}+\sum_{j=1}^k \binom{a_j}{j}.
$$

The first sum identifies the cardinality. The second ranks the set within that cardinality. The [earlier code](dimensions15.md#fixed-width-combinatorial-coordinates) stored two bits per weight. The new representation devotes the entire payload to membership. Frequencies influence admission and are then discarded. The adaptive encoder compares the sum of retained values across resolutions for each document. The best sum wins and a tie favors the wider candidate. This is a heuristic for selecting the resolution.

## Storage and query work

Every file contains 240 codes of 64 bytes, a 10-byte header and a 32-byte SHA-256 digest. The total is **15,402 bytes per language** with zero codebook bytes. IDs are input ordinals. Text, URLs, titles and external IDs are excluded. The independent reader rebuilds in-memory posting lists and inverse frequencies from the file. The file size excludes those RAM structures and the original text. A wider coordinate space never requires a dense vector.

| Language | Documents at 2,048 / 4,096 / 8,192 | Resident posting entries | Mean axes probed | Mean posting visits | p95 visits | Mean positive scores |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| English | 32 / 61 / 147 | 15,313 | 30.1 | 208.8 | 358 | 119.5 |
| Arabic | 37 / 83 / 120 | 15,723 | 27.8 | 108.7 | 191 | 78.6 |

These operation counts use all questions with the selected policy. The reader projects each query once at every occupied width. Each document is scored only at its stored width. For that width, the reader rebuilds inverse frequencies by pooling all equal-width and finer codes after projecting to the coarser space. A finer document contributes at most one vote per coarser axis. Scores sum the resulting log weights on distinct shared axes. The evaluator excludes zero scores, orders ties by original paragraph ID and sorts a 240-entry score array. These are work counts. Projection, sorting, opening the index and building postings contribute additional runtime.

## Reproduction

Run from the repository root with Python 3.10+ and the standard library. The optional positional directory contains the pinned `xquad.en.json` and `xquad.ar.json` files. Omit it for checksum-verified downloads.

```sh
python3 -I benchmarks/dimensions16.py --self-test
python3 -I benchmarks/dimensions16.py --workers 6 > dim16.json
```

Both complete runs of the sweep matched byte for byte on the test host. Each record must decode to its exact selected support before evaluation. Boundary, randomized, truncated, oversized and invalid code checks run before the benchmarks. Every 61st question is rescored against every decoded document directly, totaling 20 complete score checks per language, dimension and policy. The report includes input, file and ranking digests. XQuAD is by Artetxe, Ruder and Yogatama, CC BY-SA 4.0.
