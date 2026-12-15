# Searchable document programs

[The standalone experiment](../benchmarks/grammar16.py) represents each paragraph as a bounded program of literal UTF-8 bytes and references to learned shared strings. The reader can recover every source string exactly. It can also search the programs by indexing each shared fragment once and propagating matches to the documents that use it.

Across the English and Arabic XQuAD collections, the two searchable files together used **157,097 bytes**, compared with **161,617** for the same container and compressor with sharing disabled. This saved 4,520 bytes (2.80%). Both readers regenerate their postings in memory on open. The result is for the paragraph payload, with no URLs, timestamps, crawler state or mutable database. The native SIFT index is independent.

## Reproduce

Use Python 3.10+ and the standard library from the repository root. Supply a directory containing the pinned `xquad.en.json` and `xquad.ar.json` files from [XQuAD](https://github.com/google-deepmind/xquad/tree/7d30520c717524000f0d9d2f9c10a069acd9d285) by Artetxe, Ruder and Yogatama, CC BY-SA 4.0. The [dataset helper](../benchmarks/tensor13.py) checks SHA-256 digests. The benchmark requires local files and makes no network requests.

```sh
python3 -I benchmarks/grammar16.py self-test
python3 -I benchmarks/grammar16.py bench ./labdata > grammar16.json
```

For a small collection, supply a JSON array of strings and an unused output path. Document IDs start at zero. The following example returns a phrase hit at document 2, word offset 1.

```sh
printf '%s\n' '["The red fox, river bank.", "الثعلب red fox, walking.", "red fox, red fox, "]' > body16.json
python3 -I benchmarks/grammar16.py build body16.json body16.sg --selector grammar
python3 -I benchmarks/grammar16.py search body16.sg river
python3 -I benchmarks/grammar16.py phrase body16.sg "fox red"
python3 -I benchmarks/grammar16.py read body16.sg 2
```

The default `--selector auto` keeps the smallest measured file, preferring literals on ties. Use `--selector literal` for the control. The grammar setting forces the smallest nonempty shared dictionary if any exist. The reader and writer are intended for trusted small inputs. Limits include 8,192 documents, 100,000 tokens, 2 MiB of expanded body text and 4,096 shared rules. The candidate tables, repeated compression trials and Python objects can use much more memory than the file.

## Learning and lookup

1. Split each paragraph into exact byte slices at word starts. Count repeated strings of 1, 2, 3, 4, 6, 8, 12, 16, 24 and 32 units across distinct documents. Rank candidates by estimated literal bytes saved after charging references and a dictionary entry. Questions stay out of dictionary selection.
2. For each trial dictionary, solve the shortest path over word boundaries by backward dynamic programming. Each step can copy the next unit or reference a matching fragment. The compiler makes up to four passes to discard rules with low reuse and move the most frequently called rules to shorter codes. It compares ten candidate settings and a zero-rule control after compression. Each trial must reconstruct all input bytes.
3. A reference can use a byte absent from all source texts. The ordered list of these byte values is itself stored in the file. Longer references begin with 0xFF, which cannot occur in valid UTF-8, followed by an unsigned variable-length integer. There is only one indirection level. Rules contain original text and cannot call other rules.
4. On open, each literal gap becomes a single-use fragment. For each term, record the offsets where it occurs in each fragment. Store the reverse mapping from a fragment to all its document and starting word offsets in RAM. A fragment containing a term twice and called three times in a document contributes six occurrences. BM25 uses distinct query terms with k1 = 1.2 and b = 0.75. Smaller document IDs break ties.
5. For a phrase, choose its least frequent word as an anchor. A candidate entirely within one rule requires a single comparison for that local offset. The reader projects hits to every call site. For a crossing candidate, it looks up the relevant program location and traverses as many fragments as the phrase needs. It never crosses a document boundary. The reader returns all matching pairs of document ID and starting word offset, including overlapping matches.

Matching uses Python Unicode word runs with case folding. Punctuation and spaces are preserved on reconstruction and ignored between words during phrase lookup. Combining marks can split a word. This token-level search does not certify literal quotations and differs from the native analyzer.

## Complete byte counts

Each on-disk file includes a 16-byte header, one level-9 zlib frame containing the symbol table, dictionary, length fields and document programs, and a 32-byte SHA-256 integrity digest. IDs are implicit in program order. Both languages selected the trial starting from 256 mixed-length candidates with one-byte references. The English dictionary retained 215 rules and 11,567 uses. Arabic retained 215 rules and 7,418 uses.

| Bytes | English literal | English shared | Arabic literal | Arabic shared |
| --- | ---: | ---: | ---: | ---: |
| Input UTF-8 | 188,712 | 188,712 | 295,650 | 295,650 |
| Actual file | 75,378 | 72,710 | 86,239 | 84,387 |
| File + serialized term postings | 169,059 | 150,592 | 201,033 | 189,900 |
| File + term postings + reverse use lists | 169,627 | 189,098 | 201,604 | 216,558 |

The last two rows price independent serialized copies of the in-memory lookup structures. They include the term strings, delta-coded fragment IDs and term positions, a separate zlib frame, length and checksum. The last row also includes delta-coded document IDs and program offsets per use. These are byte-accounting experiments. The CLI writes only the actual file and constructs both maps when opening it.

With the term postings alone, sharing reduced the combined count by 29,600 bytes (8.00%). Persisting both directions increased it by 34,425 bytes (9.27%). Short shared strings create many call sites. Regenerating the reverse mapping during program loading avoids duplicating those positions on disk at the cost of startup work. The measurements do not establish lower RAM use or faster queries.

## Verification

The run used Python 3.12.16 and zlib 1.4. Each language contains 240 paragraphs and 1,190 questions. The verifier compared every term frequency with direct tokenization and every query's entire ordered list of document IDs and BM25 scores against the same scorer using those independent counts. All 2,380 matched. It also checked the exact positions of every distinct two-, three- and five-word sequence from the source.

| Check | English | Arabic |
| --- | ---: | ---: |
| Distinct terms | 6,903 | 10,337 |
| Distinct phrases | 80,801 | 77,320 |
| Occurrences crossing fragment boundaries | 73,232 | 52,186 |
| Occurrences internal to shared fragments | 1,585 | 740 |
| Questions with their source paragraph in the first ten | 1,180 | 1,135 |

Self-tests cover consecutive references, mixed scripts, empty strings, embedded control bytes, repeated and overlapping phrases, missing terms, identifiers requiring multiple bytes, checksum corruption, invalid references, split words and truncated programs.
