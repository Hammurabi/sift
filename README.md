# SIFT 0.27 alpha

SIFT is a self-hosted search engine for a hand-picked list of sources. It crawls only the sites in its lists ([sources.json](sources.json), [threat sources](seeds/thread_sources.json) and [shops](seeds/commerce.csv)), splits every page into passages, and finds the passages that answer a search. It runs as one Linux program and needs no GPU.

This version is a new engine. It cannot open data folders from 0.26 or earlier, or from earlier 0.27 alphas, including builds from before 22 December 2026, whose text model differs. Start with a new folder. If your earlier 0.27 alpha has the `export` command (the first one does not), its pages can be moved. The crawl queue is not moved, so the crawler finds its links again.

```bash
./old-sift --dir /data/old export > pages.jsonl
./sift --dir /data/new import pages.jsonl
```

## Run it

```bash
./sift --dir /data/sift27 --max-storage 2TB --user-agent "SkimBot/0.4 (+https://your-site.example)"
```

Open http://127.0.0.1:8787. The first start downloads a 531 MB language model and checks it. Press Ctrl+C to stop. Use the same folder to continue later.

While it crawls, SIFT also loads six collections from the bulk downloads they publish, each in its own background thread:

| Source | What | From |
|---|---|---|
| Wikipedia | Kurdish, Arabic, Egyptian Arabic and English | Wikimedia's search dumps |
| OpenAlex | Research papers cited at least 10 times | The OpenAlex snapshot |
| arXiv | Every abstract | arXiv's OAI-PMH interface, a month at a time, 3 seconds between requests |
| PubMed | Every citation with an abstract, except retracted ones | NIH's yearly baseline, then the daily update files |
| Stack Exchange | Each question with its accepted and best answers, for the sites in the source list | The quarterly data dump on archive.org |
| Project Gutenberg | Every book, in pages of about 150 KB | Gutenberg's catalog and its pglaf.org mirror |

Files are read straight from the download, and an interrupted file continues where it stopped. The only scratch files are for Stack Exchange, whose answers come before their questions in the dump: one site's posts are kept in the `tmp` folder inside the data folder until that site is loaded, then deleted. Sorting waits while the folder is at `--max-storage` or the disk below `--min-disk-free`, and a sort that reaches either limit is deleted and tried again an hour later. A paper in OpenAlex and PubMed or arXiv is stored once. English Wikipedia, OpenAlex, PubMed and Stack Overflow each take days. Loading uses spare processor time at low priority. New dumps are picked up daily.

To read pages that need JavaScript, install Chrome or Chromium. SIFT finds it by itself:

```bash
wget https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb
sudo apt install ./google-chrome-stable_current_amd64.deb
```

To share the search page on your network, add the machine's own address, for example `--bind 192.168.1.50:8787`. There is no login or encryption, so keep it on a trusted network.

| Command | What it does |
|---|---|
| *(none)* | Crawl and serve search |
| `serve` | Serve search without crawling |
| `crawl` | Crawl without serving search |
| `wikipedia ar` | Load Wikipedia in one language |
| `openalex --min-citations 10 --limit 1000000` | Load research papers from the OpenAlex snapshot |
| `arxiv`, `pubmed`, `stackexchange`, `gutenberg` | Load one of these on its own. Each takes `--limit` |
| `import file.jsonl` | Load records with `url`, `title` and `text`, or a file made by `export` |
| `search "words"` | Search from the terminal, with the operators below |
| `page URL` | Show what the crawler reads from one page, with and without JavaScript |
| `export` | Print every stored page as JSON Lines, exactly as saved |
| `stats` | Count pages and passages, and show the size of each part |
| `sites` | List approved sites and their trust |
| `eval folder` | Measure search quality on a judged data set in BEIR format |

Only one process can write to a folder. Stop the crawler before loading or importing on their own. Interrupted loads continue where they stopped. `sift --help` lists every setting.

| Setting | Default | What it does |
|---|---|---|
| `--workers` (or `--crawl-workers`) | 256 | Sites fetched at the same time. Each site still gets one request at a time |
| `--threads` | every core | Threads for reading pages and building the index |
| `--browser` | `auto` | Chrome or Chromium for JavaScript pages: `auto`, `off`, or a path |
| `--render-workers` | half the cores, at most 16 | Pages open in the browser at the same time |
| `--wikipedia` | `ckb,ku,ar,arz,en` | Wikipedia languages loaded while crawling, or `none` |
| `--openalex-min-citations` | 10 | Papers loaded from OpenAlex while crawling need this many citations |
| `--no-openalex`, `--no-arxiv`, `--no-pubmed`, `--no-stackexchange`, `--no-gutenberg` | | Do not load that source while crawling |
| `--stackexchange-min-score` | 1 | Stack Exchange questions and answers need at least this score |
| `--delay-ms` | 1500 | Pause between requests to one site |
| `--max-storage` | 100GB | Crawling and loading pause when the data folder reaches this size |
| `--min-disk-free` | 20GB | Crawling and loading pause when the disk has less free space than this |
| `--sources` | the built-in lists | Use these lists instead: JSON with `categories`, or CSV with a `domain` column. Repeat to combine |

## Search and the API

The search page and the API take the same operators in the query:

| Operator | What it does |
|---|---|
| `"heat stroke"` | These words together, in this order |
| `-rumour`, `-"fake news"` | Leave out pages that hold these words |
| `+symptoms` | Only pages that hold this word |
| `site:who.int`, `site:github.com/rust-lang` | Only this site, its subdomains, or a path inside it. Repeat for more sites |
| `-site:reddit.com` | Never this site |
| `lang:ar` | Only this language |
| `category:news` | Only sites in this category of the lists. `GET /api/categories` names them |
| `trust:75` | Only sites with at least this trust |
| `after:2024-01-01`, `before:2025` | Dates. Also `after:30d`, `2w`, `6m` or `1y` back from today |
| `intitle:guide`, `inurl:news` | In the title, in the address |
| `sort:newest`, `sort:oldest` | Order by date instead of relevance |

A page's date is the date it states as published, or else the day SIFT read it. Site, category and trust filters, and words required or left out, are applied inside the index, so a narrow filter still finds every match. Sorting by date orders the 2,000 most relevant matches. The search page has controls for language, date, category, trust and order. Each result links to its stored copy and to more results from its site, or none. Browsers can add SIFT as a search engine from the page.

| Endpoint | What it returns |
|---|---|
| `GET /api/search?q=` | Results. Settings below |
| `POST /api/search` | The same, with the settings as a JSON object. Lists can be arrays |
| `GET /api/page?url=` | The stored copy of one address, with every passage and its heading |
| `GET /api/sites` | The approved sites, with trust, categories, schedule and stored pages. Takes `q`, `category`, `min_trust`, `limit` and `offset` |
| `GET /api/categories` | Categories and how many sites each has |
| `GET /api/stats` | Pages, passages and crawl progress |
| `GET /api` | Every endpoint and setting |
| `GET /health` | `{"ok": true}` |

Search settings, beside the operators in `q`: `limit` (1 to 50, default 10), `offset` (up to 500) or `page` (from 1), `site` and `exclude_site` (repeat them or separate with commas), `lang`, `category`, `min_trust`, `after`, `before`, `sort`, `require` and `exclude` (one word or phrase each, repeatable), `intitle`, `inurl`, and `mode` (`hybrid`, `keywords`, `vectors` or `filter`, to compare ranking methods).

```bash
curl 'http://127.0.0.1:8787/api/search?q=heat+stroke&site=who.int,cdc.gov&after=2y&sort=newest'
curl -X POST http://127.0.0.1:8787/api/search -d '{"q": "heat stroke", "lang": ["en", "ar"], "exclude": ["myth"], "limit": 20}'
```

Each result has `rank`, `url`, `title`, `site`, `lang`, `categories`, `trust`, `score`, `published` (as the page states it, often empty), `fetched`, `date` and up to two `passages`, each with `kind`, `heading` and `text`. The answer also gives `searched` (the words without operators), `filters` as understood, `more`, `next_offset`, `offset`, `limit`, `sort` and `elapsed_ms`. A bad setting returns status 400 with `{"error": "..."}`.

## How it stores pages

- `pages.db` is an SQLite file with one small row per page: id, site, language, dates, and short hashes used to find a page by URL or content. A hash match is always checked against the real page. This file also holds the crawl queue.
- `text.db` holds each page's URL, title, headings and passages as one compressed record. All of it comes back exactly.
- `index/` holds the search index as numbered files that are never changed once written. For each passage it keeps its type, searchable words with their exact positions, and a 256-bit meaning code. Small files are merged in the background, and a newer version of a page hides the older one.

New pages and their index file become visible in the same SQLite commit, so a crash cannot leave one without the other.

Each passage is encoded together with its page title and heading, so a paragraph keeps its subject.

## How pages are compressed

1. Text is split into Qwen4 tokens, and each token gets a number.
2. The tokens sit in a Shannon-Fano tree, where every step halves the remaining choices. Tokens used in similar places share a branch.
3. Each step is predicted from the page's language, the last four tokens, and what the page has already said. The better the guess, the less space the step takes. An arithmetic coder writes the result.

Every page is read back and compared before it is saved. Pages that would not survive are kept with Zstandard instead.

Bytes per page, on pages kept out of training:

| Pages | Plain text | Zstandard, 32 KB blocks | Brotli 11 | 0.26 token codec | Now |
|---|---:|---:|---:|---:|---:|
| Web, sites never seen | 13,720 | 4,387 | 3,707 | 5,306 | **2,495** |
| Web, other pages of known sites | 7,096 | 2,593 | 2,181 | 2,914 | **1,289** |
| English Wikipedia | 4,943 | 1,888 | 1,626 | 2,036 | **1,012** |
| Arabic Wikipedia | 3,999 | 1,217 | 1,194 | 1,320 | **581** |
| Research papers | 1,588 | 641 | 597 | 596 | **317** |

The first alpha used the Zstandard blocks. Pages longer than 16,000 bytes are split into pieces that are read back in parallel.

The shipped file was trained again for this release, on 250,000 freshly crawled web pages and on pages from every bulk source, with all sites included. Bytes per page on pages left out of training, against the file before it:

| Pages | Plain text | Before | Now |
|---|---:|---:|---:|
| arXiv abstracts | 800 | 191 | **155** |
| PubMed abstracts | 1,100 | 244 | **204** |
| Stack Exchange questions | 2,489 | 548 | **478** |
| Gutenberg books, per 150 KB page | 168,505 | 40,470 | **36,260** |
| OpenAlex papers | 1,592 | 314 | **304** |
| Web | 6,571 | 1,271 | **1,256** |
| English Wikipedia | 4,411 | 898 | 904 |
| Arabic Wikipedia | 5,369 | 815 | 831 |

The earlier file had seen most of these Wikipedia and web pages in training, so those rows favour it. On 41,877 crawled pages that neither file had seen, page text went from 1,427 to 1,420 bytes per page. Word list tables trained on the same pages were 0.2% larger than the shipped ones, so `lists.bin` is unchanged.

The statistics are in [model/pages.sqz](model/pages.sqz) and built into the program.

To rebuild the file, export pages from a large folder and train on them. This needs about 70 GB of memory. Use the result only with new data folders.

```bash
sift --dir /data/sift27 export > pages.jsonl
cd train
cargo run --release -- ../model/pages.sqz new.sqz --hold pages.jsonl
```

`--hold` keeps 8% of the sites out of training, to measure on sites the model has not seen. Leave it out for the final file.

## How the index is compressed

- Pages are sorted by site, so neighbouring pages share words and their gaps are small.
- A word lists each page once, then the passages inside it. Titles and headings are listed once, not once per passage.
- Every number is written by an arithmetic coder (rANS) using trained tables in [model/lists.bin](model/lists.bin).
- The first 64 bits of each meaning code are stored as they are, for fast scanning. The other 192 are predicted from earlier passages of the same page.

Nothing the previous alpha used for searching is dropped. Bytes per page on the same 116,564 web pages, about 20 passages each:

| Part | Previous alpha | Now |
|---|---:|---:|
| Page text | 1,486 | 1,521 |
| Word lists with positions | 3,289 | 1,501 |
| Meaning codes and passage facts | 685 | 559 |
| Dictionary | 370 | 331 |
| Page table | 321 | 65 |
| Length table and other stored fields | 122 | 0 |
| **Total** | **6,275** | **3,981** |

Page text grew slightly because it now includes the URL, title and dates.

The crawl queue went from about 267 to 29 bytes per known URL.

To rebuild the tables, run this in `train`. The folder is the one with the language model.

```bash
cargo run --release -- lists ../model/lists.bin /data/sift27/model pages.jsonl
```

**A data folder can only be read with the same `pages.sqz` and `lists.bin` that wrote it.** SIFT marks each folder with them and refuses to open one that does not match.

## How it searches

1. Word matching picks up to 1,000 passages. It handles English endings, Arabic articles and spelling variants.
2. The 64-bit filter picks the 4,000 passages closest in meaning.
3. Both groups are scored on words and on the full 256-bit code, half each.
4. A page scores by its best passage, plus a small share of its next three. Source trust then scales the score between 70% and 100%.

Filters are described under [Search and the API](#search-and-the-api).

## Measured quality

nDCG@10 on public question sets, where 1.0 is perfect. Run `sift eval` to repeat them.

| Test | Words only | 64-bit only | 256-bit only | Combined |
|---|---:|---:|---:|---:|
| SciFact, English science claims | 0.653 | 0.119 | 0.370 | **0.656** |
| XQuAD, Arabic questions and text | 0.917 | 0.184 | 0.673 | **0.921** |
| XQuAD, Arabic questions on English text | 0.075 | 0.104 | 0.486 | **0.496** |

These sets are small, with 240 to 5,183 documents. The code settings and the half-and-half weighting were chosen using them, so expect somewhat lower numbers on new data.

## Sources and trust

Three lists are built into the program, about 10,900 sites in all:

- [sources.json](sources.json): 6,754 sites in news, research, law, health, government, reference, documentation, data and everyday topics.
- [seeds/thread_sources.json](seeds/thread_sources.json): 566 vulnerability and threat sources, such as CVE records, government alerts, vendor advisories and security research. Feeds named in the list are read along with those a home page links to.
- [seeds/commerce.csv](seeds/commerce.csv): 4,047 shops, makers and marketplaces. They are read monthly, at most 2,000 pages each. Rows marked doubtful are left out.

Trust follows each entry's tier: A (primary or authoritative) 100, B (edited and accountable) 90, C (expert or specialist) 75, D (general, user-generated or state-controlled) 45, E (commercial) 25. Forums, blogs, podcasts, gaming and shops cannot rise above their category: forums 10, Q&A sites 20, blogs 15, podcasts and gaming 30, shops 25 and shop reviews 60. Entries without a tier get their category's trust. Add `"trust": 0` to `100` to any entry to override it. A site in several lists keeps its best standing.

Some sources are never read:

- Lists of live malicious addresses, marked `"handling": "signal_only"` or with "do not index" in their note. Their hosts are left out even if another list includes them.
- Sources that need a key or an account (`auth`).

On code and social hosts such as GitHub, Medium and Reddit, a threat source covers only its own address and the pages below it, not the whole host.

Wikipedia, OpenAlex, arXiv, PubMed, Stack Exchange and Project Gutenberg are loaded from their dumps and never crawled. Turning one off with its `--no-` setting leaves it out entirely. Gutenberg in particular bans automated use of its main site. Every other site is crawled, including those marked `dump` or `api`, such as Europe PMC. Loaded pages get the trust of their site in the list: arXiv and PubMed 100, Gutenberg 90, Stack Exchange 20.

## How it crawls

- It follows robots.txt under the name in `--user-agent`. A site whose robots.txt closes its home page to that name is skipped, and checked again daily. Single pages that robots.txt closes are skipped too.
- It sends one request at a time to each site, with at least `--delay-ms` between them, or longer if robots.txt asks.
- It introduces itself as `Mozilla/5.0 (compatible; SkimBot/0.4; +your-site)`, the usual form for crawlers. Put a contact page in `--user-agent`.
- It keeps cookies, accepts compressed answers, and tries `www.` or plain `http://` when a home page fails.
- A site that refuses with 401, 403, 429 or a bot check is paused, first briefly, then for up to a day. SIFT does not try to get past bot checks.

Pages that show little text without JavaScript, or are built by scripts, are opened in headless Chrome. The browser has no network of its own. Every request it makes goes through SIFT, which checks robots.txt and refuses private addresses. Images, fonts, media, analytics and advertising are never fetched, and every page gets a new private profile. If every browser tab is busy, the page is kept as fetched, so the crawl never waits for the browser. Raise `--render-workers` to build more of them.

Chrome runs in its own sandbox. Where the sandbox cannot start, as in most containers, SIFT says so and runs it without one. The network rules still apply.

## What is kept from a page

Only the content is indexed: the title, the description, and the article or main text with its headings, lists, tables and quotes. Links are still followed from the parts that are left out.

- **Left out by tag:** scripts, styles, hidden elements, forms, navigation, footers, sidebars, and a site header outside the article.
- **Left out by role, class or id:** cookie and consent banners, newsletter and sign-up boxes, related and "you may also like" blocks, share buttons, comments, ads and sponsored blocks, breadcrumbs, and "most read" lists.
- **Left out because it repeats:** once SIFT has seen 20 pages of a site, text that appears on at least 10 of them and on 30% of the site's pages is dropped. This catches footers, disclaimers and site-wide popups with no telling class. Popups and dialogs are not judged by their class, because sites also put key points and figures in them. A teaser on a few listing pages is kept. The counts are kept in memory and start again after a restart. A page stored before its site was known is cleaned the next time the site sends it in full.
- **Never lost:** inline styles are not judged, because closed FAQ answers and tabs hide real content with them. Utility classes such as `md:grid-cols-sidebar` are not read as names. A container whose class only looks like furniture, such as `post has-comments`, is caught by comparing the page with and without these rules. If the rules would leave almost nothing, the page is read without them.

## Build

```bash
docker build -t sift .
docker run -d --name sift --init -p 127.0.0.1:8787:8787 -v sift27:/data sift
```

The language model is [potion-multilingual-128M](https://huggingface.co/minishlab/potion-multilingual-128M), under the MIT license. The token list comes from [Qwen4](https://huggingface.co/Qwen/Qwen4-35B-A3B), under the [Apache 2.0 license](licenses/Qwen4.txt), with 120 web phrases added. SIFT is under the [GPL](LICENSE).
