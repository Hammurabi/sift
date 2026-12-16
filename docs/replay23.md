# Reproduce the 0.23a experiment

The [fixed-storage workflow](../.github/workflows/replay23.yml) builds three Linux release binaries with locked dependencies. The 0.21a control uses commit `833d677bd2400ab67ba7f60d5d7d609f9005a26c`. The independent full positional reference uses `e8a673cd6a8189e37590d804ad401e5e83bb2b98`. The [0.22a query and ordered-answer hashes](reference23/probes-0.22a.json) come from the earlier measured candidate `56b033a5c12f3efd7ac62277bc1539e1074bc546`.

## Corpus checks

1. Recreate the original 20,955-page store and the five separate 20,000-page holdouts. The five holdouts have separate top tens.
2. Exclude all 120,955 earlier URLs and body identities from the global selection. Verify the Common Crawl manifest and the uncompressed SHA-256 of each input object against the [0.21a record](global-million-0.21a.json).
3. Append 50 windows of 20,000 distinct documents in order. Verify every selected URL, normalized body digest, assigned ID and cumulative hash. A 100,000-page checkpoint is the first five windows of the million-page collection. Never add it to the population.
4. Verify the global ordered ID, URL and body digest hash against `fe9ce4d7867f661ad61775c8545c07d47dcee02fa2a121368c94498b20b4760c`. Generate queries after ingestion. The scripts reject changes in the probe pools, reference rankings, query order or number of hits.
5. Compare returned IDs, URLs and whole ranked lists. For strict queries also verify body digest and literal evidence. Agreement with a positional reference measures retrieval fidelity for these probes. It does not establish relevance for arbitrary questions.

## Resource checks

The store monitor includes the database, SQLite WAL and SHM, live generation files, staged replacements and overlap. It combines sampled file lengths with the writer's internal high-water marks. Every batch has its own comparison against the 0.21a window at the same page count. The peak is the largest observed logical store size, with a separate maximum for the ratios at smaller prefixes. This is an observed peak. A sampler can miss a brief change between polls. Allocated blocks are also reported for the stable stores.

Each reader runs separately. On the live RAM run the harness takes an independent benchmark copy of the pre-edit v4 store to measure the old reader after the candidate exits. The paired million-page trial measures the disk reader on the same verified pre-edit store after the RAM process exits. Both reports include the same ingestion peaks. The independent positional control, immutable benchmark fixtures, excluded URL sets, timing driver and benchmark-only control copies are outside the SIFT service directory. None is available to the live ranking algorithm. The cold test fetches the original archives into memory again. It does not read documents from the positional control for recovery. The driver uses the control to verify returned IDs and digests.

The timed search uses one client on loopback, HTTP connection setup and JSON decoding. The result cache is disabled. The historical timing runs two passes over already-issued ordinary queries, forwards then backwards. The workload comparison uses medians of three alternating passes per query group. Each timed request must reproduce its reader's untimed URL order. The first pass through each group includes benchmark identity checks. Its elapsed time is recorded separately from warmed throughput. The scripts measure reader process high-water RSS in KiB, separately from the import process. RSS peaks at different times cannot be added to obtain a simultaneous peak.

Each update trial replaces one published URL, checks new phrases, withdraws the replacement and forces compaction. An unrelated query continues to run through publication. The cold test starts a fresh process on the unedited version 4 store. The kernel file cache can still be warm. HTTP health, partial search, downloaded bytes after gzip expansion, source transfer time, processing time and first complete phrase result are distinct measurements. The replay helper includes URL and digest checks, tokenization and interprocess delivery.

## Run locally

Use a Linux machine with sufficient space for multiple private benchmark stores, a C compiler, Python 3.11 or newer, GNU time and HTTPS access to Common Crawl. Keep all three binaries in separate paths. From the repository root, set the shell variables below to the three release builds. The temporary workspace must be private. Its contents include downloaded web material and the independent reference.

```bash
set -eu
PRIOR="$PWD/prior/sift"
SIFT="$PWD/candidate/sift"
FULL="$PWD/positional/sift"
W=$(mktemp -d)
OUT=$(mktemp -d)
export GITHUB_SHA=$(git rev-parse HEAD)
disk() {
    python3 -I benchmarks/replay23.py "$PRIOR" "$SIFT" "$FULL" \
      --suite "$1" --workspace "$W/$2" --output "$OUT/$3.json"
}
volatile() {
    suite=$1
    label=$2
    shift 2
    python3 -I benchmarks/ram23.py "$SIFT" "$FULL" --baseline "$PRIOR" \
      --suite "$suite" --workspace "$W/ram-$suite" --output "$OUT/$label.json" \
      --cold "$OUT/cold23-$suite.json" "$@"
}
disk frozen original frozen23
disk matched matched matched23
disk global-100k global global23
volatile frozen frozen23ram
volatile global-million million23ram --paired-disk "$OUT/million23.json"
python3 -I benchmarks/verify23.py --input-dir "$OUT" > "$OUT/checks.json"
```

Run `python3 -I benchmarks/verify23.py --strict` to check the committed reports. The checker returns a nonzero exit status when any required result fails or is unavailable. Inspect the per-file results to separate the disk reader from the optional RAM reader. Unsupported long quotes in 0.21a and timing across different runners are diagnostic only.

The following offline commands exercise live updates, compatibility and recovery.

```bash
python3 -I tests/positions23.py "$SIFT"
python3 -I tests/fault21.py "$SIFT" --cycles 10000 --workers 4
python3 -I benchmarks/soak18.py "$SIFT" --rolling --rounds 120 --output "$OUT/soak23.json"
python3 -I benchmarks/compat23.py "$PRIOR" "$SIFT" "$FULL"
```

The original differential checker expects identical results even for queries with previously missing phrases. The [positional comparison](../benchmarks/compat23.py) reuses that fixture, requires every non-phrase response to remain unchanged and compares both versions' phrase matches against full positional search.
