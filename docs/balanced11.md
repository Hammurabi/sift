# Balanced indexing and automatic capture quality

Use `--balanced` for mixed collections where a path component, an exact title
or a repeated term can change which result wins. Try it in a separate store.

~~~sh
sift --dir ./trial --balanced --target-page-bytes 896 --premium-percent 3 import pages.jsonl
sift --dir ./trial pack
sift --dir ./trial check
sift --dir ./trial stats
sift --dir ./trial search '"coastal changes"' --lexical --evidence-only
~~~

Choose one policy per writer invocation. Searches can read mixed stores.
Changing policy affects new and recaptured pages. A recapture with the same
policy and content can use the existing signature shortcut. No background job
rewrites the old pages. Recovering discarded evidence requires the source.

| Automatic policy | Title and URL index | Body index | Stored body |
| --- | --- | --- | --- |
| Ordinary | Full | Full | Depends on display tier |
| [Discovery](density.md) | Title and host | Selected words and a short run | Source passage |
| Balanced | Full | Whole body when it fits, otherwise passage and selected occurrences | Source passage |
| Premium under either policy | Full | Full | Full |

## How selection works

The writer shares Discovery's feedback controller and premium accounting.
It measures compressed display candidates and can spend up to twice the
adjusted page target on UTF-8 body input to the inverted index, bounded to
384–8,192 bytes. At the default 896-byte target, before feedback, a body up
to 1,792 bytes enters the tokenizer unchanged. Original frequencies,
positions and document length survive, even if the stored display is shorter.

For a 10 KiB body, at most 1,792 of its 10,240 source bytes enter the
ordinary balanced body index. At least 82.5% of those bytes are omitted.
At the controller's minimum scale, the allowance is 896 bytes and at least
91.25% are omitted. Separators consume some of this budget. The displayed
passage starts at up to 804 source bytes before feedback and can shrink to
fit a compressed display budget of 268 bytes. The same retained passage
also contributes to the lexical input. These bounds describe source bytes.
Term coverage and the final disk footprint require separate measurements.

Longer bodies keep all the words in one contiguous display passage. A
512-slot sample across the source offers additional groups of occurrences.
For a spelling with frequency *f* among *N* sampled occurrences, the writer
multiplies its identifier and length weight by
`(1 + floor(log2(N / f))) × f / (f + 1.2)`.
It orders offers by this utility per estimated byte, charging for all the
occurrences and their separators. The logarithm uses integer bit lengths.
The writer checks actual spellings on a second pass and emits matching
occurrences in source order. Hash collisions can change the shortlist.
Matching here folds ASCII case and retains punctuation. SQLite's final
tokenizer can treat different spellings as a single term.

On these long pages, omitted words lose their positions and BM25 uses the
length of the retained index stream. A reserved token separates disconnected
runs so a phrase cannot cross an omitted word. A positive match can still
come from outside the display. Use `--evidence-only` for text that can be
verified against the retained passage. Strict lexical exclusions skip all
nonpremium balanced and Discovery rows, including short captures, because
both policies use the same conservative coverage flag.

## Automatic capture quality

With either policy, live crawls and WET ingestion estimate quality before
premium selection. The estimator samples up to 256 words in the first
16 KiB. Two small bitsets count distinct words and adjacent word pairs.
The score also considers alphabetic content, sentence endings, title
presence and the amount of text available. A score of 0.8 or more makes the
page eligible when the byte ledger and feedback controller allow it.
Short pages and scripts with little whitespace may score lower. This
heuristic measures text variety and cannot establish factual accuracy.
JSONL imports keep their quality value, including the default of 0.5.
Explicit display tiers bypass policy selection.

## What to measure

Use the same corpus, order, process limits and queries for all policies.
Compare recall and ranking quality as well as files after packing. The
target controls future decisions. It cannot guarantee physical bytes per
document, especially for small stores, graph-heavy pages and long URLs.
`stats.density.discovery_documents` includes both kinds of nonpremium
managed rows. The active settings describe the current process.
