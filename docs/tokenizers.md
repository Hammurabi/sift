# Choosing a tokenizer for a web index

The decision metric was total encoded title and excerpt bytes on streamed web pages. **Qwen4 saved 17,684 bytes across 4,096 pages** compared with GPT-OSS. That is about 4.32 bytes per page in this test. It produced more tokens, but its most frequent tokens were cheap enough to reverse the fixed-width result.

| Web field | Original UTF-8 | GPT-OSS + Huffman | Qwen4 + Huffman |
| --- | ---: | ---: | ---: |
| Titles | 277,470 | 167,345 | **165,891** |
| Excerpts | 2,397,288 | 1,081,672 | **1,065,442** |
| Title and excerpt | 2,674,758 | 1,249,017 | **1,231,333** |
| URL, separate experiment | 294,043 | **183,341** | 183,581 |

These are field bytes. The SQLite B-trees, postings, vectors, canonical URLs, shared vocabulary and codebooks are separate. The URL experiment left SIFT's reversible URL keys unchanged. Storing both vocabularies and selecting the cheaper codec per field could save at most a further 19,232 bytes on this sample, before selection metadata. The single vocabulary keeps memory use and upgrades simpler.

On an excerpt of up to 600 UTF-8 bytes, Qwen4 averaged **260.12 bytes**. Only 442 of the 4,096 excerpts fit in 192 bytes. A 384-dimensional vector at four bits per element occupies exactly 192 bytes before any scale factors or indexing overhead. It cannot reconstruct a verbatim quote. Discovery preserves a shorter span when possible and returns a source URL for follow-up.

## How the comparison works

The [benchmark](../benchmarks/tokenizers.py) reads the first 4,096 distinct nontrivial excerpts from [one pinned November 2026 WET object](../benchmarks/web.py). It uses the first line as a title proxy and collapses whitespace in the following lines. Each tokenizer sees byte-identical inputs. No archive file is kept.

We split each field into halves. Fit a canonical Huffman length table on one half with a rank prior for unseen symbols, then price the other half, swap and concatenate. Each field is independently byte-aligned with an eight-byte frame allowance. The byte counts come from summing actual code lengths, rounding once per field and adding the header. The test decodes ordinary token IDs back to input bytes. It omits shared codebook storage. Neither a single file nor these two adjacent folds establish a statistically reliable win across the web.

The two base tokenizers are [Qwen4-35B-A3B](https://huggingface.co/Qwen/Qwen4-35B-A3B/tree/main) and [o200k_base](https://github.com/openai/tiktoken/blob/main/tiktoken_ext/openai_public.py) using the ordinary vocabulary shared with GPT-OSS. No chat formatting, special IDs or model weights enter the comparison.

## Independent language check

Ten Universal Dependencies Parallel UD treebanks supply 1,000 sentences each. Each half supplies 500 training sentences for the opposing 125 groups of four sentences. Results below are bytes per 250 passages. The links credit the respective treebank teams and provide the source text, citation and licensing terms.

| Language | GPT-OSS | Qwen4 |
| --- | ---: | ---: |
| [Arabic](https://github.com/UniversalDependencies/UD_Arabic-PUD) | 45,796 | 46,089 |
| [German](https://github.com/UniversalDependencies/UD_German-PUD) | 47,739 | 48,614 |
| [English](https://github.com/UniversalDependencies/UD_English-PUD) | 36,806 | 36,738 |
| [Spanish](https://github.com/UniversalDependencies/UD_Spanish-PUD) | 43,401 | 44,561 |
| [French](https://github.com/UniversalDependencies/UD_French-PUD) | 46,597 | 47,869 |
| [Hindi](https://github.com/UniversalDependencies/UD_Hindi-PUD) | 48,326 | 54,878 |
| [Japanese](https://github.com/UniversalDependencies/UD_Japanese-PUD) | 51,062 | 45,647 |
| [Russian](https://github.com/UniversalDependencies/UD_Russian-PUD) | 51,196 | 52,015 |
| [Turkish](https://github.com/UniversalDependencies/UD_Turkish-PUD) | 48,840 | 49,678 |
| [Chinese](https://github.com/UniversalDependencies/UD_Chinese-PUD) | 47,257 | 41,607 |
| **Total** | **467,020** | **467,696** |

GPT-OSS won seven languages, including Arabic, and used 0.14% fewer bytes overall. Qwen4 was strongest in Chinese and Japanese. An Arabic-only collection may justify a different choice. The web sample remains the selection workload.

## Frozen storage dictionary

The shipped [Rust encoder](../src/tokens.rs) separates ordinary Qwen4 token counting from the SIFT storage vocabulary. The latter extends 248,044 base IDs with 120 multi-token phrases. It can represent a recurring URL prefix, publication label or Arabic expression with one symbol. The three frozen length tables use aggregate frequencies from the treebanks above and generated URL and date examples. All training sentences contribute to the final tables after model selection. The fold results above measure the **selection protocol**, not production compression with frozen tables. Use [the three-way end-to-end benchmark](density.md#reproduce-the-comparison) to measure storage, outputs, throughput and writes.

The decoded package is 3,952,368 bytes. Its SHA-256 is `124df495bff4ba74b14f7e9e86f435dcd0ff1d8cbdbcdbd13b533c0bb7f4c767`. The runtime loads it on demand and builds lookup tables in RAM. Wire version 1 is immutable. Ship the [vocabulary notice](../licenses/NOTICE.txt) and [Apache 2.0 license](../licenses/Qwen4.txt) with redistributions. No tokenizer downloads are required to build or query an index.

## Reproduce

On Linux the [native ID check](https://github.com/Hammurabi/sift/actions/runs/49456746022) matched 1,077,262 ordinary reference IDs across all 10,000 individual sentences and 12,288 web fields. The comparison can be regenerated from a checkout in a fresh Python environment. The comparison and regeneration check require network access. They validate model file hashes and fail closed on changed training inputs.

```sh
python -m pip install tiktoken==0.12.0 regex==2026.11.24
python -I benchmarks/tokenizers.py
python -I benchmarks/tokenizers.py --languages
python -I tools/generate_tokens.py --check
cargo test --locked --release --lib tokens::tests
cargo build --locked --release --example check_tokens
python -I benchmarks/tokenizers.py --reference | target/release/examples/check_tokens
```

[Per-field counts](tokenizer-results.json) · [Completed run](https://github.com/Hammurabi/sift/actions/runs/49455116246) · [Entropy coding and frame layout](entropy.md)
