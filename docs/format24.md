# Phrase evidence in rolling snapshots

This is an experimental reader and writer for `--balanced --snapshot-swap`. On this branch a new snapshot incorporates the evidence it can afford. There is no auxiliary position service, source directory, replay command or download on startup. A new process reconstructs the lookup tables from the committed snapshot. Background collection and refresh use the existing rolling path.

A quoted query asks for consecutive normalized tokens in a single field. Tokenization can fold punctuation, case and accents. The response field `partial` matters. When some text has been discarded, a match can be genuine even though other documents or additional occurrences are missing. Frequencies affect both document frequency and the order of the results. For an exclusion, an unproved absence in a partial range cannot safely authorize inclusion.

## Writing a page

1. Measure consecutive tokens before vocabulary projection. Missing tokens interrupt the sequence. Reset at body, title and URL boundaries. Sum all occurrences of a measured ordered pair with the same weights used for ranking.
2. Build the ordinary 0.21a document and score frames as the price reference. Preserve the original projected columns, metadata and source digests. Omit a digest only for a complete stored display that reproduces that exact digest. The decoder recalculates it from those bytes.
3. For each page, sort its indexed eligible words by spelling. The alphabet already exists in the word postings. For an alphabet of size *m*, a directed unit offset from word *a* to word *b* has coordinate *a × m + b*. This describes one distinct adjacency and its weight. It carries no absolute occurrence positions.
4. Sort coordinates and encode the midpoint recursively inside the remaining feasible interval. An interval with a single legal value consumes zero bits. Encode counts and weights separately and use entropy coding when it saves bytes. Move a sparse complete column only when every posting is representable and the aggregate encoding wins. Reconstruct the complete columns on read and check their fingerprint.
5. Spend part of the savings on short omitted intervals between excerpts. The existing byte offsets give both location and length, so only a per-page cutoff and actual missing bytes are needed. A second stream holds additional positive pairs, prioritized by frequency, support and document length. Missing entries in that stream never certify absence.
6. Verify that every original column, document, additional pair and missing interval decodes unchanged before publishing. Initial writes enforce the computed old-frame ceiling. A merge can carry facts that a fresh projection would drop. Its bound is the larger of the equivalent legacy frame and the input files being replaced, subject to the normal snapshot slot and volume checks. This distinction is why the benchmark separately measures the whole directory and publication and update peaks.

A page with no recoverable savings may get no extra positions. New facts require observing a page once during normal ingestion. Opening an older snapshot cannot recover discarded information. The branch can read existing 0.21a data. A 0.21a binary cannot read all new frames. Keep a backup for rollback and avoid concurrent writers of different versions.

## Deciding whether a phrase occurred

The reader first consults a fully measured column if one exists. It can also use exact positive observations from a local row. A 512-bit per-page filter can rule out a scan of visible text. A set bit always needs independent confirmation. The filter is rebuilt in RAM and cannot reject hidden evidence.

Suppose two fragments overlap in one word or two words. Let *L* and *R* be proved lower bounds on their weighted frequencies and *S* an upper bound on the weighted frequency of the overlap. For each field, align the two sets of matching occurrences by the shared span. The intersection has weight at least **max(0, L + R − S)**. The whole phrase is also bounded above by each containing subphrase's complete frequency. The reader tracks both bounds and keeps the strongest proof across joins.

For example, if “red fox” and “fox jumps” each occur once in the body and there is only one “fox”, the three words have to be contiguous. With two occurrences of “fox”, they could be separate. The reader never sums potentially overlapping proofs. A direct scan of retained text can raise the lower bound. Unknown intervals stay separate. When the evidence does not settle the answer, the caller gets an explicit coverage flag.

An upper bound on storage for arbitrary exact phrases cannot follow from a finite probe set. Even with the vocabulary supplied, 1,000 different words can occur in 1,000! orders. The set of directed neighboring pairs identifies the entire permutation when all words are distinct. Distinguishing every such order takes about 8,529 bits in the worst case, before URLs, rankings and updates. This example concerns arbitrary data. The [measured costs](snapshot24.md) for natural text are empirical.

## Reproducing the tests

Use the [paired workflow](../.github/workflows/order24.yml) with the million option enabled. It builds 0.21a, this candidate and the pinned positional reference. The archived [0.22a probe hashes](reference23/probes-0.22a.json) must match each full reference group. The Linux driver compiles [clock24.c](../benchmarks/clock24.c) in its temporary directory for HTTP reader processes alone. The repeatable timestamp fixes the freshness feature across builds. The test explicitly checks that elapsed time keeps advancing. The normal executable uses the system clock. Each global run starts at the same five 20,000-page batches. The 100k subset is part of the million.

The [cost workflow](../.github/workflows/cost24.yml) measures independent reversible encodings. Each document's normalized word sequence must decode exactly. The decoder of the adaptive experiment learns its own prediction model in the same order within each batch. It only uses decoded history and the supplied word multiset. The benchmark charges the multiset separately. No context or document order information travels between batches.

To audit the checked-in aggregate reports without downloading the corpus, run the following from the repository root.

```sh
python3 -I benchmarks/verify24.py --input-dir docs --strict
```

Exit 0 means the gates passed. Exit 1 means the evidence is consistent and at least one target was missed. Exit 2 indicates invalid or missing evidence. The audit checks internal consistency against pinned controls. Recomputing rankings from raw pages requires the paired workflow.

Additional Linux tests use a release binary and disposable stores.

```sh
python3 -I tests/positions24.py target/release/sift
python3 -I tests/fault21.py target/release/sift --cycles 10000 --workers 4
python3 -I benchmarks/soak18.py target/release/sift --rolling --rounds 120 --output soak.json
python3 -I benchmarks/compat24.py ./sift-021 target/release/sift ./sift-022
```

The [0.21a operating limits](recovery21.md) still apply. The actual reader footprint includes memory outside the managed cache target. Allow headroom for refresh and concurrent writers. Fault injection cannot guarantee survival of every device or operating-system failure.
