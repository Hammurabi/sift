# Reproducing the search comparison

The [0.12 comparison](../../docs/comparison12.md) measures local lexical retrieval over short passages. The [runner](run.py) gives each engine the same input files, query order and CPU affinity for a given corpus. It measures the client path through ranked IDs and, in a separate pass, access to the first stored document. Crawling, JavaScript rendering, model inference and snippet generation are outside the workload.

## Run the suite

In GitHub Actions, select [Matched engine trials](../../.github/workflows/suite.yml), choose **Run workflow** and select the revision to test. The workflow stages native builds as artifacts and reuses them in the same run. Each corpus gets a separate Ubuntu runner. Compare engines within a corpus. Runner hardware and background load may differ across jobs.

For a local run, use Bash from the repository root on Ubuntu 24.04 with Python 3.12, SQLite FTS5 and Git. The native builds use stable Rust with Cargo, a C++ toolchain, JDK 21 and Maven. The [PISA build](pisa/README.md) uses `sudo apt-get` and targets x86-64-v3. Docker is optional unless testing the four HTTP services. Use an idle Linux host with readable `/proc`, cgroup v2 for container counters and a local Docker daemon.

### Prepare the fixtures

Use one shell throughout. Set `SIFT_BENCH_PARENT` to an existing directory on a roomy volume before starting if `/var/tmp` is small. Keep the generated text local.

```bash
set -euo pipefail
suite=benchmarks/suite
work=$(mktemp -d "${SIFT_BENCH_PARENT:-/var/tmp}/sift-suite.XXXXXXXX")
echo "$work"
mkdir "$work/tmp"
export TMPDIR="$work/tmp"
git rev-parse HEAD
lscpu
df -h "$work"
python3 -I "$suite/smoke.py" sqlite
for dataset in web scifact arabic; do
  python3 -I "$suite/corpus.py" "$dataset" "$work/$dataset"
done
```

Each empty destination receives `docs.tsv`, `queries.json` and `meta.json`. The metadata records sources, usage terms, selection rules, counts and SHA-256 hashes. [Corpus preparation](corpus.py) streams Common Crawl WET over HTTPS without saving raw WET files. Keep the metadata with your reports. Share hashes and measurements instead of source passages.

### Build the adapters once

Skip any engines you will omit from the run loop. SQLite needs no compilation. The 0.12 run covers `sift`, `tokens`, `exact`, `impact`, `discovery` and `balanced`. Build the pinned 0.10 and 0.11 readers separately.

```bash
for name in sift lucene tantivy pisa; do
  bash "$suite/$name.sh"
  python3 -I "$suite/smoke.py" "$name"
done

git init -q "$work/baseline11"
git -C "$work/baseline11" fetch --depth=1 "$(git remote get-url origin)" \
  daf1fe2cf4a5b6e80c8e839dbeec09000d926268
git -C "$work/baseline11" checkout -q --detach FETCH_HEAD
git init -q "$work/baseline10"
git -C "$work/baseline10" fetch --depth=1 "$(git remote get-url origin)" \
  0f16f31b8132fc962c765cfffb4df1162076e29e
git -C "$work/baseline10" checkout -q --detach FETCH_HEAD
GITHUB_WORKSPACE="$work" bash "$suite/sift10.sh"
GITHUB_WORKSPACE="$work" bash "$suite/sift11.sh"
python3 -I "$suite/smoke.py" sift11
python3 -I "$suite/smoke.py" sift10
python3 -I "$suite/parity12.py"
```

The optional service scripts pull images pinned by digest. The adapters start and remove their own disposable containers on loopback. Reserve space for Docker images and volumes on the daemon's filesystem.

```bash
for name in elastic meili typesense vespa; do
  bash "$suite/$name.sh"
  python3 -I "$suite/smoke.py" "$name"
done
```

### Run one engine at a time

```bash
engines=(sqlite sift10 lucene tantivy elastic meili typesense vespa pisa sift11 sift tokens discovery balanced exact impact)
for dataset in web scifact arabic; do
  for name in "${engines[@]}"; do
    python3 -I "$suite/run.py" "$name" "$work/$dataset" "$work/results/$dataset"
  done
  cp "$work/$dataset/meta.json" "$work/results/$dataset/"
done
python3 -I "$suite/steady.py" "$work/web" | tee "$work/results/web/steady.txt"
python3 -I "$suite/report12.py" "$work/results" "$work/report"
```

The report requires all three inputs, sixteen configurations, three warm passes and the standard append test. The optional [longer test](steady.py) keeps eleven native readers open, warms each with 10,080 searches, and rotates them through all eleven slots with 1,200 requests per slot. It uses more memory and disk than the sequential suite. Omit that command for sizes above 100,000. The report accepts either measurement directories or the published JSON bundle.

```bash
python3 -I "$suite/test_suite.py"
python3 -I "$suite/report12.py" docs/measurements-0.12.json "$work/current"
python3 -I "$suite/report11.py" docs/measurements-0.11.json "$work/previous"
python3 -I "$suite/report.py" docs/measurements-suite.json "$work/rebuilt"
```

Each invocation creates a fresh temporary store, prints its measurements and writes `<dataset>-<engine>.json`. The store is removed on exit. Use a fresh output directory for independent repetitions. Record the commit, hardware, tool versions, image digests and the generated `target/suite/tantivy/Cargo.lock`. Compare only matching document and query hashes. Read each report's `notes` and check the job exit status. A failed append can leave a report with `mixed_error`.

## Inputs and judgments

Each UTF-8 TSV row has a contiguous one-based ID, a synthetic URL, the title `record` and a body. Normalization takes up to 8,192 source characters, applies NFC and lowercase, then joins Unicode alphanumeric tokens with spaces. The body ends at a whole word within 1,536 UTF-8 bytes. The synthetic fields compress easily. These figures cannot predict the footprint of arbitrary URLs, long texts or crawl state.

- **Web** defaults to 100,000 English passages from CC-MAIN-2026-47. The generator starts with a fixed WET object, follows manifest order and deduplicates fragment-free URLs and normalized prefixes. It selects up to 240 known-hit queries of one to five words from the passages. These test throughput and carry no relevance labels.
- **SciFact** combines titles and abstracts, merges equal prefixes and maps BEIR test judgments to retained IDs. Clipping and query filtering make this an adapted evaluation.
- **Arabic** uses XQuAD paragraphs. A deterministic question is eligible when a normalized answer survives clipping. Only the annotated parent counts as relevant. Other valid answers may go uncredited.

Questions retain up to eight distinct filtered terms. For labeled sets the runner requests 100 hits per query and averages linear-gain nDCG@10, reciprocal rank@10 and recall@100 over queries. Unjudged hits receive zero gain. Short lists and misses remain in the sample.

## What is timed

1. **Build.** Hash checks and engine initialization precede the timed build. It includes ingestion and adapter-specific commit, packing or flush work. Initialization and reopening have separate timings. The runner checks document counts before and after reopening. Startup and durability policies vary by engine.
2. **Search.** One serial client requests the top ten OR matches. It checks unique, in-range IDs. Python overhead, process pipes or loopback HTTP are included. The first pass follows reopening with OS caches intact. Three shuffled passes follow by default, using seeds starting at 423. Warm QPS is the median of pass rates. Nearest-rank latency percentiles pool individual warm requests. Use `--repeats` to change the warm pass count.
3. **Display.** One additional top-ten pass fetches the first hit's stored fields when available. Separate checks compare the first, last and up to 64 seeded sample IDs against the fixture. Full-display engines must reproduce all sampled fields. Discovery, Balanced, Impact and Exact may return a substring of the body. Only Exact retains all body positions by construction among these four.
4. **Mixed.** After storage measurements, eligible web runs append 2,048 uniquely prefixed records derived from the first rows while a reader cycles through queries. The final count must increase by 2,048. Commit visibility and the number of overlapping searches vary. This tests a short burst. PISA is static. Use `--no-updates` to skip this phase.

## Reading the numbers

**Scoring.** SIFT uses packed BM25 retrieval and also indexes title and URL information. Pending writes can switch it to full lexical search. `tokens` changes display compression. `discovery` and `balanced` are lossy with 640 and 896-byte targets. Both use automatic quality estimates, a 3% premium byte ceiling and the token codec. `exact` and `impact` share an 800-byte soft target and a separate excerpt selector. Only `exact` sets `SIFT_IMPACT_POSTINGS_BYTES=0`. In the earlier 0.11 study, `direct` uses 4,096 documents per batch, compared with 512 for other variants. `uncached` disables only the sealed segment cache. `mapped` builds an extra immutable scoring snapshot and includes its size in total disk space. SQLite uses FTS5 with external content. Lucene, Tantivy, PISA, Elasticsearch and Vespa use BM25 with their respective analyzers and parameters. Meilisearch and Typesense combine per-term searches using their own ranking. Token boundaries, tie handling and result counts can differ.

**Storage.** Compare `total_bytes` first. It sums logical data-file lengths before the append, including stored fields and applicable transaction files. It excludes builds, images, fixtures and temporary build space. PISA includes an unindexed SQLite copy of fields compressed with zlib level 3. Its lexical index has no positions. SQLite and SIFT use `dbstat` for index B-trees when available. Vespa counts its ready index. Lucene and Tantivy may expose a separate proxy after subtracting identifiable field files. Typesense rebuilds an in-memory index on restart. Missing subtotals are unknown. Bits per token and per distinct term-document pair use normalized body counts.

**CPU and memory.** The client and its children share the first allowed logical CPU. Containers use the same CPU and a 6 GiB limit. Native engines have separate settings, including a 1,024 MiB SIFT budget and a 2 GiB Lucene JVM heap cap. Build RSS is sampled about every 150 ms across the client, direct children and visible container processes. Shared pages can be counted twice and short peaks missed. Idle RSS is sampled after queries.

**Writes.** The runner takes Linux process I/O deltas, including reaped writers, plus available container cgroup write counters after a host sync. Delayed writes, live children and device layering can skew totals. The write ratio uses TSV input bytes as its denominator. These counters cannot establish SSD wear.

### How the published data was collected

The [0.12 run](https://github.com/Hammurabi/sift/actions/runs/49474170039) used one runner per corpus for 16 sequential configurations and another for the 11-reader rotation. That rotation excludes the four HTTP servers and in-process SQLite. The harness at `604daca` restored the original 0.10, Lucene, PISA and Tantivy builds described below, plus [0.11](https://github.com/Hammurabi/sift/actions/runs/49474040515) and [0.12](https://github.com/Hammurabi/sift/actions/runs/49475084636). The measured 0.12 engine and Rust adapter at `aa6e7e7` match release `85a15fb`. The [release notes](../../docs/release12.md) distinguish follow-up fixes and whole-page results. The reproduction workflow builds the controls from pinned source and the candidate from the selected checkout.

### Archived 0.11 measurements

The [0.11 run](https://github.com/Hammurabi/sift/actions/runs/49466407595) compared 17 configurations on each of three corpora. Each corpus had its own machine. A fourth machine ran the rotated replay. The matched harness was `02d628c`. It used previously built [0.9, 0.10, Lucene and Tantivy readers](https://github.com/Hammurabi/sift/actions/runs/49459305940), the [PISA adapter](https://github.com/Hammurabi/sift/actions/runs/49459893552) and the [tested 0.11 binary](https://github.com/Hammurabi/sift/actions/runs/49467264431) at `6457c17`. The 0.10 reader came from the earlier benchmark build, before the README and measurements commit. The Cargo files, reader source, engine sources and tokenizer data match the 0.10 release tree. Current reproduction scripts pin the release checkout. Server images use the repository digest pins.

The sequential test ran the older readers and external engines first, then the 0.11 variants. The order can affect short timings. The rotated run addresses that limitation for local readers. JVM warm-up, background compaction and OS caching can still affect results. [The 0.11 storage tests](../../docs/release11.md) use complete WET pages in a separate workload.

### Archived 0.10 measurements

The [three corpus jobs](https://github.com/Hammurabi/sift/actions/runs/49459893552) ran on December 15, 2026. They used [SIFT, Tantivy and Lucene builds](https://github.com/Hammurabi/sift/actions/runs/49459305940) from revision `804d6de` and the PISA build and harness from `e8e16a3`. The [long warm-up and historical replay](https://github.com/Hammurabi/sift/actions/runs/49461095150) ran separately. The archived JSON records revisions, host CPU models and input hashes. The current workflow rebuilds the native readers from its own revision and runs the same acceptance checks.

In the archived 0.10 comparison, the first web job completed eleven configurations. Typesense failed the post-restart count. In a [separate web run](https://github.com/Hammurabi/sift/actions/runs/49462535809/job/152262892815), the service reported healthy at 28,000 of 100,000 documents. The driver waited for the count to reach 100,000, then repeated SIFT and Elasticsearch as controls. Both web machines reported Intel Xeon 6975P-C CPUs and the two pairs of input hashes matched. The original Typesense attempt contributes no timings. The [local rotation](https://github.com/Hammurabi/sift/actions/runs/49461095150/job/152258063845) used an AMD EPYC 7763. Its measurements stand alone.

One build per configuration per corpus ran in fixed order. Indexing rates are single observations. The three search passes reuse the same index. The longer rotation checks order sensitivity for local readers. These runs do not estimate machine-to-machine variability. The short pass particularly favors low startup costs and may precede full JVM optimization.

At 100,000 documents the web generator considers the first 240 records and every 66th record for queries, chooses terms near the beginning, then selects by body hash. The stride and query length both depend on the document number. Some lengths are overrepresented. These probes test frequent and rare matches in this sample, with no claim that they reflect user traffic.

The historical [50,000-document comparison](../engines.py) uses a separate synthetic corpus with 20 fixed queries. Its SQLite index is contentless and its Java timer uses internal IDs. The [original measurements](../../docs/measurements-0.8.json) and [replay](../../docs/measurements-replay.json) should be interpreted within their respective runs.

## Scale the web run locally

Start with one engine and one size. Set `n` to `1000000`, `10000000` or `100000000`. Use fresh paths for each size.

```bash
n=1000000
python3 -I "$suite/corpus.py" web "$work/web-$n" --limit "$n"
python3 -I "$suite/run.py" sift "$work/web-$n" "$work/results-$n"
```

The TSV alone can approach 1.6, 16 or 160 GB respectively. Above one million documents the generator stages a disposable SQLite deduplication table on disk. Budget additional space for the largest engine's working files, compaction, logs and Docker data. Measure peak disk and RAM on a smaller run first. Generation restarts from the initial object for each new fixture. Download time, service limits and build memory can dominate. The generator accepts up to 100 million rows. Verify each engine's capacity by completing the run.
