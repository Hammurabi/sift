# Token and numeric compression

SIFT can use a token vocabulary to store short titles and excerpts losslessly. It still indexes the original words. Display compression does not turn search terms into subword IDs, alter ranking or require a model server.

The [vocabulary comparison](tokenizers.md) covers ten languages and 4,096 web pages. Enable these write trials with `--token-compression`. Discovery enables them automatically.

## Selection on write

An opted-in writer considers a token frame for standalone display bodies of 16–1,536 UTF-8 bytes, provided the existing representation costs at least a fifth of the input and exceeds eight bytes. Highly repetitive text can therefore go straight to the existing Zstandard path. A match with the title or URL can also make the old prefix codec cheaper. The new frame wins only when it is strictly smaller, including its header. The surrounding [display columns](index.md#short-display-columns) can still choose a derived title or a shared group.

1. **Canonical Huffman.** An immutable length table for the record's language assigns shorter codes to more probable IDs. IDs of equal length use numeric order. A 12-bit lookup handles common codes directly. English/general, Arabic and technical text have separate priors.
2. **Token rANS.** Each language gets a cumulative frequency table with 2²² cells. Every token keeps at least one cell. Integer weights combine the prefix-code probability with a small smoothing term based on token rank. Each independently decodable stream ends in a four-byte state.
3. **Conditional token rANS.** A 128-slot history tries to predict the token following the last two IDs, then the last ID alone. Hits encode a single event. A miss encodes the miss event and the ordinary token. Confidence increases with successful predictions. Full keys disambiguate collisions. Empty histories, rollbacks and unrelated pages cannot influence the decoded words.
4. **Numerical rANS.** At least 30% ASCII digits enables another candidate. A small adaptive alphabet models digit runs, including separate contexts for one through four preceding digits, five or more digits, and common separators. Other bytes use an escape. There is no floating-point conversion, so leading zeroes, signs, dates, currency symbols and precision survive unchanged.

**Title and site reuse.** A derived title can reuse a token-coded body. If a title is independent, SIFT tries placing its UTF-8 byte length, the title and the excerpt in a single checked token frame (outer tag `0xec`). The split is encoded as one Unicode scalar so the decoder can verify both fields. When a group of up to eight adjacent records comes from one host, the writer can store its common title and body prefixes and suffixes once. A complete group competes with ordinary column compression and must pay for its row references. Group members never depend on a mutable external dictionary. Removing a member recompresses the surviving group in the same transaction.

**Query decoding.** An rANS decoder uses the high 14 bits of its slot to narrow the possible symbol interval before searching the CDF. The 16,385 offsets add about 64 KiB per active language. A two-way cache uses up to 1% of the RAM target divided across readers, capped at 4 MiB per reader. It accepts only self-contained token frames, compares the complete bytes and title on a hit and never serves integrity checks. Grouped and URL-relative frames bypass this cache. `--no-display-cache` disables reuse independently of the HTTP response cache.

The history resets for every frame. Tokenization and the extra trials cost CPU, particularly on first use when a language's tables are initialized. Per active language the three main lookup arrays occupy about 12 bytes per vocabulary entry plus a 16 KiB prefix table. These read-only tables are shared across threads. Include vocabulary data and the tokenizer itself separately in RAM planning.

## Wire format

The first byte is `0xeb`. The next three bytes are an unsigned little-endian integer. For a text of `n` bytes and `k` tokens, with `1 ≤ k ≤ n ≤ 1536`, the writer stores

```text
pair = n × (n − 1) / 2 + k − 1
header_value = 10 × pair + method
```

Methods 0–8 are three encodings per language in the order shown above. Method 9 uses the numerical byte stream and sets `k = n`. A four-byte BLAKE3 checksum covers the vocabulary version byte, first four frame bytes, encoded payload and decoded UTF-8. The complete header occupies eight bytes. It detects accidental corruption and cannot authenticate a publisher. Integer square root recovers the two counts without floating-point rounding. Readers verify output size, stream termination, and checksum. They recognize this frame regardless of writer settings.

Freeze the vocabulary ID order, byte mapping, code lengths, integer normalization and model updates for this marker. A new mapping requires a separate decoding path for existing stores. Keep a closed backup before switching writer versions.

## Checks

```sh
cargo test --locked --release --lib entropy::tests
cargo test --locked --release --lib measure_entropy_codec -- --ignored --nocapture
```

The diagnostic uses generated weather, Arabic, numeric and API excerpts. It prints complete frame bytes for each method, selection counts in the order above, and warm rates for encoding and decoding. It measures the token trial separately from SQLite writes and existing frame selection. The best token candidate can still lose to the existing storage format. To evaluate a deployment, compare two fresh stores with identical input and retention policies, count live bytes after packing and compare ordered search results and evidence.
