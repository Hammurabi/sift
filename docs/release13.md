# SIFT 0.13 development results

**For compact URL discovery, use Impact with original statistics and exact exclusion masks.** It retained 93 of 100 reference results at 810.60 live bytes per page. The leaner reference option retained 84 at 751.57 bytes per page. Both require a matching complete lexical store at build time. For answers that must include supporting quotes, keep more text. The strict result stayed at 26 of 81 for both options.

[Raw measurements](measurements-0.13.json) · [Tested revision](https://github.com/Hammurabi/sift/tree/1476e34adc69915646156a08b0fd886bed54c5c4) · [Linux and Windows](https://github.com/Hammurabi/sift/actions/runs/49497168779) · [Experiments](https://github.com/Hammurabi/sift/actions/runs/49497168852) · [Previous release](release12.md)

## Whole web pages

The benchmark streamed one Common Crawl WET object into fresh stores. Of 21,261 submissions, 306 were duplicates and 20,955 pages were indexed. Each store has the same ordered digest of document IDs, URLs and body fingerprints. The reference keeps all positions and automatic display excerpts. A separate control retains the entire body. For each of ten fixed queries, URL overlap counts the intersection with the reference top ten, ignoring order. Full lists in the same order are counted separately. These pages have no human relevance labels.

![Storage, URL overlap and strict evidence](coverage13.svg)

| Writer and supplement | Live B/page | Top 10 shared / 100 | Present by 50 | Present by 1,000 | Identical lists / 10 | Strict shared / 81 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Full postings, automatic excerpts | 4028.56 | 100 | 100 | 100 | 10 | 81 |
| Full postings and complete bodies | 6602.66 | 100 | 100 | 100 | 10 | 79 |
| Impact 512 | 715.60 | 41 | 71 | 86 | 0 | 26 |
| Impact + score lists | 794.18 | 57 | 90 | 96 | 0 | 26 |
| Impact + original statistics | 751.57 | 84 | 90 | 96 | 7 | 26 |
| Impact + statistics and masks | 810.60 | 93 | 96 | 98 | 8 | 26 |
| Experimental selector and packing | 709.15 | 35 | 69 | 90 | 0 | 21 |
| Experimental + score lists | 787.73 | 56 | 89 | 98 | 0 | 21 |
| Experimental + original statistics | 745.12 | 84 | 90 | 98 | 7 | 21 |
| Experimental + statistics and masks | 804.15 | 93 | 96 | 100 | 8 | 21 |

The 512-byte setting is a soft writer target. Live bytes count allocated SQLite pages less the freelist, including new tables and indexes. The raw report also lists database and directory bytes. Disk space does not necessarily shrink after replacing an earlier list. The measurements exclude the separate teacher, build workspace, RAM and models. The experimental selector combines exact term keys, the broader display grouping trial and geometric packing. Its result cannot be attributed to any one switch.

### What moved the original score

| Query | Impact | Score lists | Original statistics | With exact masks |
| --- | ---: | ---: | ---: | ---: |
| `news` | 3 | 6 | 10 | 10 |
| `information` | 3 | 8 | 10 | 10 |
| `travel` | 6 | 9 | 10 | 10 |
| `computer` | 5 | 9 | 10 | 10 |
| `contact` | 5 | 6 | 10 | 10 |
| `design` | 4 | 6 | 10 | 10 |
| `"new york"` | 6 | 6 | 8 | 8 |
| `science OR research` | 4 | 2 | 5 | 5 |
| `intitle:home` | 4 | 4 | 10 | 10 |
| `data -policy` | 1 | 1 | 1 | 10 |

All supplement rows select 4,096 terms by full-corpus document frequency and retain up to 32 leading contributions per term. The score-only supplement stores 1,279,536 payload bytes. Sharing original norms and storing weighted counts reduces this to 537,264 bytes. The exact negative masks cover 846 terms with 1,199,750 additional bytes including references. The earlier build stored masks individually and used 940.78 live bytes per page. Sharing storage for the masks brought that to 810.60 B per page. Both settings used a 1.2 MB budget. The shared version also charges references, so the exact number of masks differs. A compound query can still lose a page that ranked modestly for each individual term. A position missing from the compact index can still break phrase eligibility.

### Additional query families

We selected 68 additional queries before running the expanded comparison. Their results are descriptive. They reuse the same web archive, with no tuning file passed to the compiler. The multilingual probes have fewer than ten full results for some terms, so the denominator counts actual reference hits.

| Family | Queries | Reference hits | Impact shared | Original statistics shared | With masks shared |
| --- | ---: | ---: | ---: | ---: | ---: |
| Single terms | 40 | 400 | 175 | 395 | 395 |
| OR | 8 | 80 | 21 | 26 | 26 |
| Structured | 8 | 80 | 37 | 53 | 53 |
| Multilingual | 12 | 105 | 45 | 70 | 70 |
| **Total** | **68** | **665** | **278** | **544** | **544** |

The smaller statistics-only build tied the mask build on these 68 queries. Prefer it if exclusions are rare. The mask build recovered nine extra top-ten URLs on the historical regression set, all from one exclusion query. OR queries remain the clearest weakness. A useful next test would retain additional contributions for documents matching several query terms, under the same payload cap. No increase in embedding width can affect these lexical-only runs.

### Complete bodies in the tensor format

The automatic-excerpt source correctly failed the completeness check. The complete input contained 20,820,075 body tokens, which exceeds the single-snapshot cap. The complete-body control supplied all 20,955 original retained texts for 6 independently verified partitions of at most 4,096 documents. The combined files used **2839.12 B per page** including repeated vocabularies and ID maps. Opening all partitions would materialize 139,791,930 bytes of score lists alone. The layout trial won in 1 of the 6 partitions and saved 2,602 bytes in total. These files omit crawler state and the live database. Each partition has its own term statistics. This measures storage and reconstruction only. The 2,839.12 B/page file result cannot be combined with the compact store’s 93/100 score or treated as a full-server replacement.

## Build a compact store with reference scores

The regular CLI, server, crawler and schema 9 remain available. Use separate directories for the teacher and compact store. The example uses explicit tiers to make the tiny sample reproducible. For larger imports, keep both document streams in the same order. Any pre-existing schema migration follows [the 0.12 upgrade instructions](release12.md#upgrade).

```sh
cargo build --release --locked --bin sift
S=./target/release/sift
"$S" --dir teacher import examples/pages.jsonl --tier full
"$S" --dir teacher pack
"$S" --dir compact --impact --target-page-bytes 512 import examples/pages.jsonl --tier auto
"$S" --dir compact pack
"$S" --dir compact champions teacher --terms 4096 --keep 32 --reference-scores --membership-bytes 1200000
SIFT_CHAMPIONS=1 "$S" --dir compact search solar --lexical
SIFT_CHAMPIONS=1 "$S" --dir compact search solar --lexical --evidence-only
```

Set `$env:SIFT_CHAMPIONS = "1"` in PowerShell before starting the process. Rebuild the supplement without `--membership-bytes` to price the smaller option, or omit both long options for score-only champion lists. Omit the environment setting to run the ordinary compact reader. It leaves the supplement on disk.

**What the compiler saves.** It checks both sealed stores for the same document IDs, canonical URLs, titles and whitespace-normalized body digests. The teacher must have complete postings. It chooses the most widely distributed alphanumeric terms with DF above one, breaking ties lexicographically. No evaluation queries are supplied. Without additional flags the compiler stores the strongest weighted BM25 contributions for each term using partial-permutation ranks and lossless XOR scores.

With `--reference-scores`, one compressed column stores original document lengths and quality values. A term record contains its original document frequency and the weighted term counts of its leading documents. The compiler inverts BM25 saturation in units of one fifth of a body occurrence, then recomputes the original score and requires bit-for-bit equality. This reduces repeated floating-point data. When available, complete membership masks for the most frequent terms allow the reader to reject exclusions even if the corresponding positions were pruned. The byte limit covers the compressed mask and its reference before SQLite page overhead. The compiler groups masks into shared extents, binds each reference to its term with a checksum and reads the mask only for exclusions.

**Eligibility.** New positive candidates require an eligible single term or flat OR list with all needed records. A subtraction from a single term or disjunction also requires complete membership for every excluded term. The ordinary matcher still controls phrases, fields and conjunctions. The reference reader can apply original length and quality to already eligible matches. Site and metadata filters, recent preference, hybrid search and strict evidence requests bypass the supplement. No posting fabricates a snippet. The top list is approximate because other term counts, positions and candidates can be lost. There is no top-ten proof for this mutable-store path.

**Lifecycle and cost.** A write can invalidate the saved generation. Inserts and deletes clear all lists. The compiled store runs with the teacher offline. Use the same binary for the compiler and reader. Compilation temporarily needs both stores. Recompilation replaces the prior lists transactionally, and SQLite can retain free pages. The reference reader decompresses the shared columns and gathers matching rows on each query. Its latency and RAM cost need measurement before deployment. The compiler caps the scanned vocabulary at two million terms, the selected vocabulary at 16,384, the retained count per term at 256, and the optional reference columns at one million as the highest document ID.

## Build a reversible snapshot

```sh
"$S" --dir frozen tensor build examples/pages.jsonl --bits 255 --steps 1800 --keep 32
"$S" --dir frozen tensor check
"$S" --dir frozen tensor search "solar energy" --phrase --text
"$S" --dir frozen tensor search "solar energy" --hot-only --score-bits 4
"$S" --dir frozen tensor read 0
printf 'solar energy\nالطاقة\n' > questions.txt
"$S" --dir frozen tensor audit questions.txt --include-ids
```

A fresh directory receives a single checksummed `tensor.sft` file. Input can be JSONL with unique canonical URLs, titles and text, or a store with complete retained text. The builder checks source digests, decodes every body, verifies the ordinal mapping and publishes through a new hard link. The destination filesystem must support hard links. For a large, frozen source store, use `--source-offset 0 --source-count 4096` and repeat in separate destinations with consecutive offsets. Offsets count rows in document ID order. Keep the source unchanged across partitions. IDs and scoring statistics are local to each snapshot. The original source and snapshot have independent lifecycles. Remove or rebuild a snapshot after a withdrawal before returning results from it. It has no crawler, metadata filters, mutable updates or HTTP service.

The body analyzer lowercases Unicode alphanumeric and underscore runs. Unquoted searches add one BM25 contribution per distinct query term present. `--phrase` verifies token adjacency including repeated terms. It has its own tokenization and score definition. `--lucene-idf` switches only the IDF formula. Titles and URLs round-trip as metadata. JSONL preserves the submitted body, including case, whitespace, punctuation and Unicode exceptions. A store source can only reproduce its retained representation.

- **Storage.** A prefix-coded vocabulary, exact term counts, an order stream and a sparse surface patch replace the second copy of the body. Zstandard compresses groups of 16 documents. `--bits 0` through `6` split each window into $2^k$ interleaved stripes of at most 32 tokens. Within a stripe the rank lies in $[0,n!/\prod_i c_i!)$. The implementation uses bounded integer arithmetic. `--bits 255` compares all seven layouts and a gap stream per row before group compression.
- **Phrase checks.** Position residues can rule out impossible alignments. The rarest query term selects windows plus enough neighboring windows to catch boundary matches. A streaming KMP matcher verifies absolute adjacency. Ranked rows still scan the stripe directory. Gap rows merge the requested position streams. `--pair-bytes 2048` optionally stores 256-bit document masks for selected ordered pairs. A positive mask always needs verification. These probabilistic masks are separate from exact membership in the mutable store.
- **Scores.** Opening the file transposes counts into lists in RAM, computes complete lengths and global DF, and orders the strongest contributions. `--keep` limits hot entries per term. `--hot-entries` sets a global entry cap. It is a count budget. `--hot-only` skips refinement, and `--score-bits` simulates 2, 4, 6, 8, 12 or 16 bits there without changing file size.
- **Proof.** Each document has a lower score from its known contributions. For every omitted contribution, a 64-posting block supplies a conservative maximum only if the document occurs there. A strict gap between the kth lower score and every outside upper score proves membership. Ties require refinement. Exact ranking still decodes any needed scores for the winners. Quantization that changes scores disables the certificate. The reported count of decoded cold scores measures arithmetic work, with no claim about bytes read.
- **Serving.** Reuse `sift::tensor::Snapshot::open(&path)` in Rust and call `search`, `row`, `stats` or `check`. Opening reads the full file. CLI invocations reopen it. `resident_score_bytes` counts encoded score data, excluding other allocations, the document rows and the vocabulary. The builder is in memory. Limits include 250,000 documents, 256 MiB of input fields, 2 MiB per body, 20 million tokens, two million terms and a 768 MiB serialized file. Peak RAM can exceed the file size several times.

## Arithmetic tensor geometry

[The planar functional in the preprint](https://github.com/openai/math/blob/main/preprints/Arithmetic-tensor-geometry-December-11-2026/build/main.tex#L2475-L2526) motivated [the Rust optimizer](../src/geometry.rs). For each sampled term $t$, assign its documents to points $p_d$ and give its local factor dimension $m_t=1+\max_d \mathrm{tf}_{td}$ using sampled counts. The layout objective is

$$
W(p)=\sum_t \tfrac12\operatorname{perimeter}\!\left(\operatorname{conv}\{p_d:t\in d\}\right)\log_2 m_t .
$$

One location costs zero. For two locations the geometric factor is their distance. SIFT evaluates this both at document slots and at the coarser coordinates obtained by collapsing each storage block to one point. It also tracks how many blocks each term touches. A swap must improve at least one of the three measures without worsening the others, within numerical tolerance. Only factors touching exactly one swapped document need new hulls.

The sampler uses at most 1,024 documents and 65,536 term occurrences per window, terms with 2–12 supporting documents and at most 32,768 seeded proposals per call. Endpoints stay fixed. For ordinary packing, `SIFT_GEOMETRY=1` compares this proposal with source order and the existing adjacency sketch when staging memory permits. It charges the document map and compressed posting pages with a minimum savings margin. For snapshots, `--steps` enables the comparison against the actual compressed groups plus the ordinal map. Zero leaves source order alone.

This implements a geometric cost function and a search-specific optimizer. Correlated word occurrences do not satisfy a general independence assumption. The mathematical result supplies no guaranteed reduction in index bytes. In particular, both XQuAD corpora kept source order.

## Training, ranking and storage tools

All changes in this section are opt-in. The commands below assume matching local training data and a new filename for each fitted model. Use independent query families, sites and capture periods for evaluation. The scripts can check normalized query duplication, while the operator controls source and time separation.

| Component | Invocation or switch | What changes |
| --- | --- | --- |
| Display blocks | `SIFT_GROUP_TRIAL=1` during import | Try groups of 4–8 short records including same-host affixes and two compression levels. Charge references and overhead, require 5% savings and retry halves when eligible. |
| Collision handling | `SIFT_IMPACT_EXACT=1` with `--impact` | Compare complete spellings and account for prefix occurrences. Occurrences can still be pruned. |
| Complete lexical index | `SIFT_IMPACT_POSTINGS_BYTES=0` | Retain all searchable positions with the selected excerpt policy. |
| Passage pooling | `SIFT_EMBED_PASSAGES=1..8` and `SIFT_QUERY_PASSAGES=1..4` | Sample across the text, normalize and pool to one stored vector. The title and lead get weight 1.25. Longer inputs can require additional encoder calls. |
| Adaptive retrieval | `SIFT_FUSION=confidence` | Adjust fusion by score margins and cross-channel agreement. Expand one saturated ambiguous query from 1,101 to 2,202 or 5,000 candidates per channel. Refine the first 100 and gate a configured remote reranker on ambiguity. |
| Local correction | `SIFT_CONFIDENCE_MODEL=FILE` with confidence fusion | Load 14 bounded coefficients. Features include rank agreement, title, URL, excerpt proximity, duplication, quality, PageRank and display tier. Clip the residual to ±25%. `SIFT_CONFIDENCE_FEATURES=1` is for offline fitting and exposes candidate features. |

```sh
python3 -I tools/impact13.py --documents train.jsonl --train-queries train.txt \
  --holdout test.txt --mean-bytes 192 --out utility.json
SIFT_IMPACT_UTILITY=utility.json "$S" --dir learned --impact --target-page-bytes 512 import train.jsonl
"$S" --dir learned pack
"$S" --dir training-teacher import train.jsonl --tier full
"$S" --dir training-teacher pack
python3 -I tools/confidence13.py "$S" --dir learned --teacher training-teacher \
  --training train_vectors.jsonl --holdout test_vectors.jsonl --output confidence.json
python3 -I tools/allocate13.py --training train_costs.jsonl --holdout test_costs.jsonl \
  --budget 500000 --overhead 1200 --output plan.json
python3 -I tools/vector13.py train.npy corpus.npy queries.npy --labels positives.json --k 10
```

For confidence fitting, the example directories must contain the same actual corpus with embeddings available in the learner. Use rows with `q`, `vector` and optional `grades` mapping URLs to 0–3. The fitting tool reports teacher agreement and, with labels, graded nDCG separately. It disables remote model calls. Supplying a learned Impact model enables exact keys and a 96-bin posting utility estimate. It estimates top-ten loss on dropping a posting and calibrates a common marginal price for automatic budgets. An explicit posting quota overrides redistribution. The byte model is an estimate.

The allocation tool accepts complete alternative encodings, with one measured byte count and four loss components per unit, choice and query. It checks normalized query and optional family separation, prices shared overhead once, and reports a lower bound when exact dynamic programming exceeds its transition budget. Its output is an offline plan. No background process applies the plan. The NumPy vector tool compares separate training, document and query matrices, including rotated sign controls, 1,024 × 1, 512 × 2, 256 × 4, product quantization and global or local residuals. Pass `--encoder-bytes` and `--router-bytes` for external costs. These experiments do not change the live 128, 256 or 512 input dimensions or establish a preferred encoder.

## Reversible storage and retrieval

[XQuAD](https://github.com/google-deepmind/xquad/tree/7d30520c717524000f0d9d2f9c10a069acd9d285) supplies 240 paragraphs and 1,190 questions per language. The two versions are translations of the same examples. Each question has one designated source paragraph. We use its discounted rank through ten as binary nDCG@10. These are small, source-labeled tasks with synthetic URLs and a fixed title. The historical adapted SIFT and Lucene passage tasks have different preprocessing and scoring.

| Snapshot mode | English file bytes | Arabic file bytes | English nDCG@10 | Arabic nDCG@10 |
| --- | ---: | ---: | ---: | ---: |
| 0 residue bits | 84,111 | 93,537 | 0.961236 | 0.888165 |
| 4 residue bits | 84,640 | 93,878 | 0.961236 | 0.888165 |
| Per-row selection | **83,390** | **92,785** | 0.961236 | 0.888165 |
| 4 bits and pair filters | 86,686 | 95,924 | 0.961236 | 0.888165 |
| 0 bits with Lucene-style IDF | 84,111 | 93,537 | 0.960001 | 0.884799 |
| 0 bits with an 8,000-entry cap | 84,112 | 93,538 | 0.961236 | 0.888165 |

The five settings with identical IDF produced identical ordered top tens after refinement across both languages. Changing IDF slightly decreased both means here. All 480 bodies round-tripped. Automatic row selection used **347.46 and 386.60 disk bytes per paragraph**. The opened snapshots also held 370,993 and 492,264 bytes of encoded score lists respectively, before other RAM overhead.

| Default 32 retained contributions per term | English | Arabic |
| --- | ---: | ---: |
| Hot-only URLs shared with exact top tens | 11,274 / 11,900 | 10,874 / 11,762 |
| Hot-only lists in exact order | 493 / 1,190 | 389 / 1,190 |
| Membership proven before any score refinement | 622 / 1,190 | 533 / 1,190 |
| Cold scores decoded during exact retrieval | 445,797 | 211,319 |
| Hot-only nDCG@10 | 0.961524 | 0.888040 |
| Hot-only nDCG@10 with an 8,000-entry cap | 0.908214 | 0.778958 |

In automatic mode the English grouped stream would have grown from 64,603 to 65,006 bytes under the geometric permutation. Arabic would have grown from 61,356 to 61,731. The file writer rejected both proposals. Per-row codec selection produced the savings here.

## Lucene and codec diagnostics

The Java harness uses Lucene 9.12.3, a one-segment diagnostic with compound files disabled for both flush and merge, and a separate standard control. It verifies all stored fields and checks stored external IDs against a 4,096-byte in-memory map. Across the four mixed-fixture settings the 18 body-query result orders matched the control. This table counts on-disk files.

| 1,024 generated documents | Stored fields | Terms | Document blocks | Positions | Other including norms | Total bytes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Body, speed | 211,641 | 142,141 | 47,183 | 49,487 | 1,197 | 451,649 |
| Body, best compression | 94,439 | 142,141 | 47,183 | 49,487 | 1,203 | 334,453 |
| Body, title and URL, best compression | 94,439 | 153,888 | 47,287 | 51,551 | 1,419 | 348,584 |

The change from speed to best compression cut stored fields by 55.4% on the body fixture. Term, document and position sizes were unchanged. The rest of the small byte difference is in segment metadata. Stronger stored-field compression is a separate choice from scoring. The singleton, paired, uniform and tail controls are in the raw measurements.

SIFT reused the same 1,024 generated documents and the same 18 probes. It verified returned external IDs, titles and URLs. The ordinary store used 868,352 live bytes. Enabling the grouping and geometry trials reduced it to 745,472, with identical packed posting payloads of 55,961 bytes. Both stores retain more operational metadata than the Lucene harness. The body-only snapshot took 17,999 disk bytes on these highly regular synthetic tokens, plus 1,088,704 bytes for its in-memory score lists alone. Both SIFT stores and the snapshot returned identical ordered ID lists to one another. The hash of the shared input is in the report. The generated body terms have the same analysis, while URL analysis, stored metadata and query execution differ between engines.

The offline posting experiment used its own body-only representation, with checksums, prefix restart pages, skip records and positions. On English XQuAD, inline singletons and adaptive tail coding reduced 101,035 bytes to 95,989. On Arabic they reduced 133,068 to 127,774. All 12 variants decoded exactly. Uniform full blocks provided zero extra savings in this sample. These codecs have no effect on a normal store.

The 32-way display experiment included length and offset directories, checksums and a deletion rewrite simulation. The smallest English setting used a 48 KiB group, a shared prefix and eight-document subblocks. It used 348.09 B per body and inflated 12.94 times the requested text on a cold lookup. The smallest Arabic setting used a 64 KiB group, a shared prefix and eight-document subblocks, with 402.10 B per body and 11.06 times inflation. These measurements omit the searchable index, WAL and global maintenance. They explain why the defaults still favor bounded groups.

## Reproduce the results

The release-profile test pass ran 301 Rust library tests on Linux and 299 on Windows, plus 12 integration tests on each. The initial Rust run skipped 12 and 11 ignored tests respectively. Separate workflow steps exercise the CLI, model fitting, deletion, grouping, API, cache and restart paths. Windows x64 and Linux x64 binaries are attached to the linked test run for seven days.

```sh
cargo test --locked --release --all-targets
python3 -I tests/tensor13.py target/release/sift
python3 -I benchmarks/tensor13.py target/release/sift
python3 -I benchmarks/web13.py target/release/sift
bash benchmarks/suite/lucene.sh
python3 -I benchmarks/suite/diagnostic13.py
python3 -I tools/postings13.py --documents contexts.jsonl
python3 -I tools/dictionary13.py --documents contexts.jsonl
python3 -I tools/allocate13.py --self-test
python3 -I tools/vector13.py --self-test
```

The tensor benchmark verifies pinned XQuAD file hashes and accepts a local data directory after the binary path. For the last two storage diagnostics, use JSONL with each paragraph's `context` in `text`, in source order, one language at a time. The web replay runs on Linux pinned to one logical CPU. It streams one WET object, checks submission counts, document identity and pack integrity, verifies pagination and compares strict results before and after the supplement. Repeated CLI startups make this a fidelity and storage experiment. There is no 0.13 production throughput claim. The vector self-test uses synthetic vectors.

**Remaining validation.** The branch has no newly collected human judgments split across hosts and time, no new real-encoder comparison, no neural-reranker quality result and no billion-page capacity test. The immutable search mode and offline experiments are separate from regular server capabilities. The measured byte targets apply only to the reported data and policies.

## Implementation coverage

The [eleven changes from 0.12](release12.md#eleven-changes) remain in the base. This inventory maps the subsequent proposals to their code and distinguishes experiments from serving features.

| Proposal | Implementation and boundary |
| --- | --- |
| P1–P3, P9, P10, N19 | [Reference statistics](../src/reference.rs) and [list compiler](../src/champions.rs) preserve weighted frequency for protected postings, selected global DFs and full lengths. [Snapshots](../src/tensor.rs) preserve every body count and position. The compact database remains lossy. |
| P4, P11, P12 | [Impact writer](../src/impact.rs) and [utility trainer](../tools/impact13.py) use full keys, remove-one-posting loss estimates and a corpus price. The snapshot can also allocate a fixed count of hot entries. |
| P5, P15, P20 | [Rust passage pooling](../src/vector.rs) uses one live vector. [Vector experiments](../tools/vector13.py) compare fixed payloads, local corrections and adaptive precision offline. |
| P6, P17, N10 | [Pair masks](../src/tensor_pairs.rs), [residues](../src/tensor_order.rs) and exact exclusion masks separate phrase rejection from proof of absence. |
| P7, P13, P14, P19, N17 | [Confidence ranking](../src/confidence.rs) and [supervised fitting](../tools/confidence13.py) use local score and importance features, one adaptive expansion and an optional existing reranking service. No new external service is supplied. |
| P8, N1, N2, N7 | [Web replay](../benchmarks/web13.py), [XQuAD and matched fixture](../benchmarks/tensor13.py) and [Lucene accounting](../benchmarks/suite/diagnostic13.py) separate storage, source labels, URL agreement and strict evidence. There is still no new human-judged crawl. |
| P16, N3, N4 | [Display writer](../src/columns.rs) broadens eligibility and checks group byte costs. [Subblock experiment](../tools/dictionary13.py) measures cold inflation and local delete rewrites offline. |
| N5, N6 | [Posting experiment](../tools/postings13.py) implements and round-trips the alternative dictionary, singleton, uniform-block and tail formats outside the production codec. |
| N8, N9, N15 | [Order and surface reconstruction](../src/tensor_order.rs) support reversible text and selective stripe verification. The format has no constant-time rank offset index. |
| N11, N12 | [Layout proposals](../src/geometry.rs) compete on exact serialized group bytes or a packed page estimate with a savings margin. |
| P18, N13, N14, N18 | [Scoring](../src/tensor_score.rs) verifies conservative top-set bounds, intersects term membership with block caps per document and decodes blocks touching possible winners. It does not schedule physical reads or quantize the durable file. |
| N16 | [Budget optimizer](../tools/allocate13.py) chooses measured variants offline, with independent training and evaluation inputs. |
