# How Skim chooses the next page

A fast crawler can spend most of its time revisiting identical pages. Skim
uses three signals when deciding which newly discovered links to queue
first. They are the frequency of useful responses, the amount of data
decoded to get them and an optional hint from searches that returned no
results. The live scheduler also makes room for refreshes and new origins.

## Discovery and refreshes

Among equally scored links from a single response, Skim tries one link per
origin before a second link from any origin. It still samples at most four
low-priority trap candidates per parent. A one-time seed, a retry or an
existing schedule keeps its deadline.

For automatic collection, the scheduler looks up to eight eligible origins
or 32 rows past the open worker slots within a 1,024-row scan. When both
kinds of work are present, three dispatches prefer new pages and the fourth
prefers an established page or feed. This preference carries over even with
one worker. If the preferred class is empty, the other class can use every
slot. This is a local preference, so a frontier dominated by one kind of
work can have a very different ratio.

Only due, eligible requests participate. The scheduler keeps one outstanding
job per origin, respects IP gates and does not advance existing deadlines.
The [feed and sitemap rules](crawl10.md) and [renderer isolation
requirements](rendering.md) still apply. The foreground `crawl` command
continues to dispatch a bounded batch in due order.

## What survives a restart

A URL family groups the origin, first directory and presence of a query
string. A per-store BLAKE3 key maps families to 4,096 slots. Each slot has
separate counters for first visits and revisits. A collision replaces the
previous family. Scores start changing after four observations. At 64
observations, the next update halves the old counters to let a section
recover from a period of low yield.

For a family with $u$ useful outcomes, $n$ observations and $b$ decoded
KiB, the utility estimate relative to the initial prior is

$$
r = \frac{128(u+4)}{b+32n+512}.
$$

The signed adjustment is proportional to $(r-1)/(r+1)$. Its maximum weight
is 12 points for discovery and 4 for revisit history. The separate rank-four
model for URL shape contributes at most another 4 points. Eligible new
links stay within 25 to 60 points, each worth 30 seconds of head start.
Network failures, policy exclusions, storage refusals and unavailable
renderers do not count as unsuccessful content observations.

The `skim_family_v1` table stores 32 groups of 128 slots each, including
a 16-byte checksum per group. Total payload is at most **98,816 bytes**
plus SQLite overhead. It contains aggregate counts and tags. Dirty groups
are saved after 2,048 observations, after five minutes with pending changes,
or when the live loop stops cleanly. Unchanged groups skip the write. A
write pause or low disk headroom can defer a checkpoint, and an abrupt
exit can lose the last batch. Skim ignores bad checksums. The queue,
validators and deadlines are committed independently.

## Repeated stories and browser costs

Skim samples at most the first 384 words. It compares a 12-entry sketch
of four-word sequences with recent pages. If consecutive samples from a
family share their first and last 16 words, Skim excludes those edges and
compares 64-bit SimHashes of the remaining words instead. Nine bit planes
sum 64 projection directions in parallel. At most five differing bits and
a length difference within one eighth count as similar. These are hints
for future link priority. A shared template or similar story cannot on its
own suppress indexing, change PageRank votes or withdraw a document.

The optional browser probes one in four eligible candidates after three
confirmed renders without a gain, one in eight after six and one in sixteen
after nine. A useful render restores the normal rate. Browser failures and
busy workers do not count. The skip rule excludes loading placeholders and
previously indexed pages. Check `crawl.stages.shared_templates`,
`similar_pages`, `predicted_skips`, `no_gain` and `rendered` in live status.
These sketches, render counters, URL factors and change-rate estimates
start fresh on restart.

## Optional feedback from unsuccessful searches

```sh
sift --dir ./web --learn-misses
```

Leave this off on a shared instance unless you want one person's searches
to influence crawl order for everyone using that collection. In automatic
mode, two first-page misses for the same alphabetic word in `/api/search`
can add up to four points to newly encountered URLs whose paths contain
that word. The capped bonus is equivalent to two minutes of head start.
It cannot promote low-priority traps or generate a new address.

Only simple queries of up to 256 bytes are considered. Site, language and
category filters, exclusions, explicit vectors, evidence-only searches and
requests bypassing the query cache are ignored. The feedback table holds
1,024 process-keyed hashes scoped to the data directory. A signal expires
30 minutes after its first observation. No query terms or demand hashes
are written to disk or sent to websites by this feature. The selected
URL and its due time persist in the ordinary crawl queue. A restart clears
the feedback table. An independent `serve` process cannot pass hints to
a crawler running elsewhere.

## Offline checks

```sh
cargo test --locked --lib crawl::
```

The tests cover checkpoint recovery and checksum failure, bitwise versus
scalar SimHash, repeated templates, browser recovery, single-worker
dispatch, origin diversity and expiry of search hints. They use fixtures
and do not estimate public-web yield or network throughput.
