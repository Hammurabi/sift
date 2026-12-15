# Discovery storage

Discovery trades some search coverage for a smaller index. Use it when
the goal is to find promising source pages and fetch a complete copy later.
Keep the default writer for collections that require exhaustive body search.

## Try it on a separate store

~~~sh
sift --dir ./trial --discovery --target-page-bytes 640 --premium-percent 3 --token-compression import pages.jsonl
sift --dir ./trial pack
sift --dir ./trial check
sift --dir ./trial stats
sift --dir ./trial search "ocean survey" --lexical --evidence-only
~~~

Pass the writer flags each time you import, seed or crawl. Searches read
mixed stores without flags. The first writer upgrades the schema to version 7.
Back up an existing store before upgrading. Existing postings stay in place.
Changing the policy affects newly written pages and recaptures. Restoring
omitted words requires the source document again.

| Writer policy | Lexical fields | Retained body |
| --- | --- | --- |
| Ordinary writer or explicit JSON tier | Full title, URL and body | Existing tier rules |
| Discovery, automatic tier | Title, host and selected body terms | One contiguous source passage, sometimes the complete text |
| Automatic premium | Full title, URL and body | Complete text |

The stored display tier and the index policy answer different questions.
A short discovery page can have a full display and sparse postings.
The canonical URL, original normalized body digest, link graph and supplied
vector still refer to the input page. The digest lets callers compare captures
even when different amounts of text survive.

## What matches

The writer samples words across the entire source with a fixed 512-slot
table. Numbered identifiers, numbers and longer words earn more weight.
Repeated words receive a logarithmic discount. Slot collisions can displace
a term. Only original text reaches the index. The writer scores contiguous
windows by distinct word weight and measures the compressed title and
passage together. Two smaller trials can shorten the passage at word boundaries.
A document without a complete word inside the window can yield no passage.

An extra private-use position separates disconnected groups of terms. This
keeps phrase queries from joining words that were far apart in the source.
The marker never enters the stored display. Queries can miss words, phrases,
path components or repeated occurrences that fell outside the selection.
Ordinary negative filters apply to indexed words. Strict evidence excludes
sparse pages for lexical exclusions and requires proof from retained body text.
For quotations use the verified spans returned by evidence search.

## What the byte target controls

The target ranges from 256 to 8,192 bytes. The default trial aims for a
640-byte mean. The writer adjusts the space available to **future** pages
after 512 live documents. It scales the working target by the ratio of desired
to measured bytes per document, bounded between one half and one. Thirty
percent of that working target goes toward the compressed display. The
lexical input has a separate byte allowance before posting compression.
Shared frames, long titles, vectors, links, sparse SQLite pages, and the
crawler queue can all move the measured mean above target.

Premium admission requires quality of at least 0.8 and room in the premium
budget. With 10,000 managed documents at 640 bytes and 3%, that allowance
is 192,000 bytes for complete pages. The writer charges the actual encoded
frame and estimates the remaining index and metadata costs. A replacement
receives credit for its old premium allocation. Promotions stop while the
measured mean exceeds target after warmup. Explicit tiers bypass the policy.
There is no background rewrite of prior pages to hit the percentage.

Use `stats.density.database_bytes_per_document` for the live SQLite page
average across all policies. The two estimated totals drive admission and
include modeled posting costs. Active settings describe the current process.
Compare the actual file footprint and journal headroom against the directory
budget before projecting capacity. A configured target alone establishes
neither the achieved bytes per page nor how many pages fit on a drive.

## Reproduce the comparison

~~~sh
cargo build --release --locked
python3 -I tests/discovery.py ./target/release/sift
python3 -I benchmarks/discovery.py ./target/release/sift
python3 -I benchmarks/discovery.py ./target/release/sift --workload wet
python3 -I benchmarks/discovery.py ./target/release/sift --workload wet --full-object --sweep
~~~

The Linux benchmark uses the same binary with default settings, token
compression alone, and token compression with discovery. It pins one logical
CPU and alternates query order between writers across four rounds. It checks
IDs, canonical URLs, normalized digests, strict evidence and index integrity.
The generated test imports 10,000 pages, overriding all fixed tiers with automatic selection. The network test streams 5,000
records from a single November 2026 Common Crawl WET object to each process
through bounded pipes, without saving an archive. Only generated data is
written to a temporary input file. With `--full-object`, the benchmark requires every importer to consume the entire stream. `--sweep` adds two discovery targets at 384 and 1,024 bytes. The same benchmark also disables the display cache in four extra runs to time repeated frame decompression.

Compare top-ten overlap and the number of results returned alongside median
throughput. Omitting searchable words can make queries cheaper and less useful.
Overlap measures change from the baseline. Assess relevance with human
judgments on representative queries. Peak resident memory comes from Linux
process accounting. The reported host output includes the importer and packer
and excludes the benchmark harness. SSD firmware and NAND writes require
separate measurements.
