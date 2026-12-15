# Search during collection in SIFT 0.9

A site can have a stable archive and a small number of recent additions. Version 0.9 scores both groups against the same collection statistics. It caches the information needed to reconcile them until the searchable collection changes. Queue updates alone can reuse the same search results. [How mixed search works](index.md#one-score-across-old-and-new-pages)

![Warm query throughput by number of pending pages](live.svg)

## Ten queries on 20,000 pages

The [paired run](https://github.com/Hammurabi/sift/actions/runs/49443133278) built [0.8](https://github.com/Hammurabi/sift/commit/9dbd638933fd464e47e5b7d3e9eed6d4574952d4) and [0.9](https://github.com/Hammurabi/sift/commit/0c7e7e11da0d89118e938ff11c45b7ebd05d4d1e) in release mode on the same Linux runner. One client ran on one logical CPU. Each of four rounds comprised 80 warm lexical queries with excerpts. The first version alternated. The table shows the median of each round statistic. HTTP, process startup and time spent building the fixture are excluded.

| Pending | Removed | 0.8 searches/s | 0.9 searches/s | 0.8 p95 ms | 0.9 p95 ms |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | 0 | 2,780 | 2,813 | 1.23 | 1.25 |
| 1 | 0 | 1,715 | 2,507 | 1.63 | 1.27 |
| 128 | 0 | 1,623 | 2,506 | 1.67 | 1.27 |
| 4,096 | 0 | 654 | 2,671 | 3.01 | 1.05 |
| 0 | 1 | 1,491 | 2,302 | 1.73 | 1.39 |
| 4,096 | 1 | 610 | 2,483 | 3.36 | 1.19 |

The ten queries span a phrase, broad disjunctions, exclusion, a domain restriction and a title field. In each state SIFT checked the document set, candidate counts, pagination and ordered top ten IDs, URLs, titles and excerpts. A removal leaves 19,999 searchable documents. The collection was fixed during each measurement. A writer committing continuously can force more frequent cache misses.

At 4,096 pending pages the measured throughput ratio was **4.08×**. Fully packed throughput was within 2% and p95 increased slightly. Both experiments used a small repeated query set. They do not predict latency for arbitrary public queries.

## Host writes

The same harness captured Linux process output blocks with `wait4`, in 512-byte units. These figures include exit and final consolidation for the bulk runs. They exclude later maintenance and background device activity.

| Work | Bytes written | Live database bytes |
| --- | ---: | ---: |
| 0.8 import and pack | 138,850,304 | 16,347,136 |
| 0.9 import and pack | 138,919,936 | 16,375,808 |
| 0.9 direct import and pack | 56,934,400 | 16,375,808 |

The default path wrote slightly more than 0.8. With `--direct-pack`, 0.9 wrote **59.0% less** than its own default. The final live size was identical. In a separate update to outgoing links on 500 pages, 0.9 retained all IDs and created zero stale or pending postings. Writes fell from 7,376,896 to 3,465,216 bytes. These are workload observations. Drive firmware, other processes and write amplification affect actual wear.

## Larger collections

The [scale run](https://github.com/Hammurabi/sift/actions/runs/49443133266) measured a second generated dataset and a complete streamed Common Crawl WET object. Each phase ran one warm pass of 100 queries. Ten ordered result lists matched across consolidation for each collection.

| Collection | Waiting before pack | Before pack, searches/s | Packed, searches/s | Packed live bytes/page |
| --- | ---: | ---: | ---: | ---: |
| Generated, 120,000 pages | 5,312 | 452 | 515 | 830 |
| Web, 20,955 pages | 8,552 | 166 | 1,416 | 4,052 |

The web sample is a useful counterexample. Large pending batches of long pages can exceed the [bounded overlay](index.md#one-score-across-old-and-new-pages). Consolidation still matters. The full web sample used 84,914,176 live bytes with default options, up from 84,832,256 in the [earlier 0.8 run](sizing.md#measured-on-sift-08). Budget for the frontier, graph and spare space separately.

## Reproduce

```sh
python3 -I benchmarks/live.py /path/to/sift-0.8 /path/to/sift-0.9
python3 -I benchmarks/scale.py ./target/release/sift
python3 -I benchmarks/scale.py ./target/release/sift --wet
```

The last command downloads public web data. The expanded harness also compares two optional storage configurations on the same input. [Measured values and query sets](measurements-0.9.json) · [Earlier service and cross-engine measurements](performance.md) · [Capacity planning](sizing.md)
