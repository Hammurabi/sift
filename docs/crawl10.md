# Crawling with a bounded frontier

Skim stores crawl state next to the index in the directory selected with
`--dir`. Restart against that directory to resume the existing plan.

## When the frontier fills

`--max-queue` includes pending visits and recrawl schedules. A site with
an existing schedule keeps its due time when rediscovered.

Each Common Crawl URL-index worker samples a deterministic shard prefix.
It commits the number of candidates consumed, the number admitted and the
new schedules together. If the queue fills during a batch, at most 64
additional candidate URLs per active worker can wait outside the frontier.
Skim pauses new URL-index transfers until these candidates drain. Mixed
plans can still ingest WET documents. Neither source stores archive files.

The bootstrap status `waiting_for_queue` means that the crawler needs free
slots. A retirement makes room for an explicit redirect first, then site
seeds and waiting Common Crawl URLs ahead of new outgoing links. A full,
inactive frontier may remain paused indefinitely. Resume live crawling or
increase the queue budget to create room.

An unfinished shard can repeat a network transfer after interruption.
Already committed batches are skipped on replay. A shard receives its
completion bit only after its remaining candidates have been processed.
Blocked URLs and duplicates do not increase the admission count.

## Feeds, sitemaps and dates

Use `--news-refresh-minutes 15` to cap successful revisits of feeds,
sitemaps and articles published in the last 48 hours at 15 minutes.
The option accepts 5 through 1440 minutes. Zero, the default, preserves
ordinary adaptive intervals. Existing deadlines remain in effect until
the next completed visit. Origin and IP gates, robots rules, retries and
server backoff always apply.

* RSS `pubDate`, Atom `published` and news sitemap `publication_date`
  provide hints for same-origin articles. Article metadata can override
  a feed hint. Fetch times, update times and sitemap `lastmod` are distinct
  from publication times. Future or malformed dates are ignored.
* XML discovery processes at most 512 distinct links per window and keeps
  only a digest and cursor between visits. Continuations refetch and scan
  the XML under the existing 8 MiB limit. A changed body restarts at the
  first link. A full queue can delay progress. The cursor advances only
  after the window's selected candidates fit.
* A completed feed can send ETag or Last-Modified validators without a
  searchable document. After three unchanged responses Skim requests
  and parses the full representation again. Partial windows cannot use
  conditional requests.

## Politeness and routing

A live page request that reaches a busy origin or resolved IP releases
its worker. Its schedule remains due behind a persisted gate, retaining
the failure count and HTTP validators. DNS validation and socket pinning
run again on dispatch. Foreground crawls can still wait for a short gap.
Same-origin canonicals are discovery hints. They confer no PageRank vote
and cannot replace an indexed URL. Repeated paths and deep pagination
receive lower priority without changing query strings or signed URLs.

## Offline regression checks

```sh
cargo test --locked cci_spill
cargo test --locked crawl::
cargo test --locked site_dictionary
```
