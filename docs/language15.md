# Multilingual vocabulary and query expansion

The streaming compiler reserves space for words that a global document-frequency cutoff can discard. Search expansion is a separate, optional feature. Both use the existing positional tokenizer.

## Build a vocabulary

```sh
sift --dir compact --impact --target-page-bytes 256 compile pages.jsonl --terms 8192
```

[The selector](../src/language15.rs) keeps the first three quarters of its slots in global frequency order. It splits the remainder into pools by the first alphabetic character of each candidate. Numbers and mixed alphanumeric strings can still win on global frequency. In a script pool, words with higher document frequency win first. UTF-8 lexical order breaks ties.

Each pool scores the sum of one plus the integer base-two logarithm of each candidate's document frequency, over at most the number of open slots. The score is multiplied by a slowly growing prior from the number of pages carrying recognized language tags associated with that script. A factor of four favors non-Latin scripts in the reserved fraction. The next slot goes to the pool maximizing the square root of that weighted sum divided by one plus its awarded slots. Comparisons use integer arithmetic. At most one slot per 64 vocabulary entries, rounded down with a minimum of one, can be reserved for singletons. Unused seats return to the global ordering.

This is a corpus prior. Script identifies neither nationality nor language. A shared Latin word can occur across many languages. Unicode61 also removes many Latin accents. No benchmark queries enter the selector.

## Ask for alternatives

```sh
SIFT_EXPAND=1 SIFT_CHAMPIONS=1 sift --dir compact search 'وبالجامعات' --lexical
SIFT_EXPAND=1 SIFT_CHAMPIONS=1 sift --dir compact search 'searhc' --lexical
```

The expansion helper supplies up to six additional tokens. It preserves the original literal. The reader accepts a single positive word or a flat OR, with a total limit of 64 literals including alternatives. It skips strict evidence, quoted phrases, filters, exclusions, field conditions, prefixes and the separate Arabic search mode. Dictionary alternatives come from the active generation of the main vocabulary. Pooled rare words can suppress a spelling correction for an exact ASCII input. They do not enlarge the list scanned for alternatives. Explicit user aliases and Arabic mark removal can also supply alternatives independent of that vocabulary.

- Additional folds cover Arabic vowel marks and elongation, several forms of alef, Persian letter variants, Arabic and Persian decimal digits, Greek final sigma and a few Latin ligatures.
- A conservative Arabic comparison strips selected article and conjunction combinations, possessives and plural endings while preserving at least three stem characters. It can conflate unrelated words.
- Typo candidates are considered only when the compiled dictionary lacks an exact key and no stronger alternatives are available. Boundary-padded character bigram overlap filters candidates before a bounded edit-distance calculation that allows adjacent transpositions. Alphabetic words of four to seven Unicode characters permit one edit. Eight to forty permit two. Up to two corrections survive, ordered by edit cost, bigram similarity and lexical tie break.

An exact dictionary miss can still be a valid rare word elsewhere in the collection. Expansion scans up to 16,384 term keys per helper call and can increase latency. Keep it off for strict citation comparisons and for measuring fidelity to literal queries.

## Supply entity aliases

Set `SIFT_ENTITY_ALIASES` to a local UTF-8 JSON file before starting the process. Its mappings are directional. To support reverse searches, supply a reverse entry. An example file could contain the following.

```json
{
  "baghdad": ["بغداد"],
  "بغداد": ["baghdad"],
  "العراق": ["iraq", "عراق"]
}
```

The loader accepts up to 128 KiB, 4,096 normalized keys and one to six single-word targets per key. A word can occupy up to 128 UTF-8 bytes. Restart the process after editing the file. Alias entries add literal words and cannot insert query operators, filters or quoted phrases. A returned alias only establishes a possible lexical alternative. Verify source evidence separately.
