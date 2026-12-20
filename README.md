# SIFT 0.27 alpha

SIFT is a self-hosted search engine for a hand-picked list of sources. It crawls only the sites in [sources.json](sources.json), splits every page into passages, and finds the passages that answer a search. It runs as one Linux program and needs no GPU.

This version is a new engine. It cannot open data folders from 0.26 or earlier, or from the first 0.27 alpha, so start with a new folder.

## Run it

```bash
./sift --dir /data/sift27 --max-storage 2TB --user-agent "SkimBot/0.4 (+https://your-site.example)"
```

Open http://127.0.0.1:8787. The first start downloads a 531 MB language model and checks it. Press Ctrl+C to stop. Use the same folder to continue later.

To share the search page on your network, add the machine's own address, for example `--bind 192.168.1.50:8787`. There is no login or encryption, so keep it on a trusted network.

| Command | What it does |
|---|---|
| *(none)* | Crawl and serve search |
| `serve` | Serve search without crawling |
| `crawl` | Crawl without serving search |
| `wikipedia ar` | Load Wikipedia in one language |
| `openalex --min-citations 10 --limit 1000000` | Load research papers from the OpenAlex snapshot |
| `import file.jsonl` | Load records with `url`, `title` and `text` |
| `search "words"` | Search from the terminal |
| `export` | Print every stored page as JSON Lines, exactly as saved |
| `stats` | Count pages and passages |
| `sites` | List approved sites and their trust |
| `eval folder` | Measure search quality on a judged data set in BEIR format |

Only one process can write to a folder. Stop the crawler before `wikipedia`, `openalex` or `import`. Interrupted Wikipedia and OpenAlex loads continue where they stopped. `sift --help` lists every setting.

## How it stores pages

- `pages.db` is an SQLite file with one row per page: id, URL, title, site, language and dates. It also holds the crawl queue.
- `text.db` holds the text of each page as one compressed record. Titles, headings and passages come back exactly.
- `passages/` is the search index. For each passage it keeps the page id, position, type, trust, searchable words and a 256-bit meaning code. The first 64 bits of that code stay in memory as a fast filter.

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

The first alpha used the Zstandard blocks. Reading a page back takes about 2.4 ms on one core. The shipped file was trained the same way, with all sites included.

The statistics are in [model/pages.sqz](model/pages.sqz) and built into the program. **Text can only be read with the same file that wrote it**, so SIFT marks each data folder with it and refuses to open one that does not match.

To rebuild the file, export pages from a large folder and train on them. This needs about 70 GB of memory. Use the result only with new data folders.

```bash
sift --dir /data/sift27 export > pages.jsonl
cd train
cargo run --release -- ../model/pages.sqz new.sqz --hold pages.jsonl
```

`--hold` keeps 8% of the sites out of training, to measure on sites the model has not seen. Leave it out for the final file.

## How it searches

1. Word matching picks up to 1,000 passages. It handles English endings, Arabic articles and spelling variants.
2. The 64-bit filter picks the 4,000 passages closest in meaning.
3. Both groups are scored on words and on the full 256-bit code, half each.
4. A page scores by its best passage, plus a small share of its next three. Source trust then scales the score between 70% and 100%.

Put words in double quotes to require an exact phrase.

## Measured quality

nDCG@10 on public question sets, where 1.0 is perfect. Run `sift eval` to repeat them.

| Test | Words only | 64-bit only | 256-bit only | Combined |
|---|---:|---:|---:|---:|
| SciFact, English science claims | 0.653 | 0.118 | 0.367 | **0.655** |
| XQuAD, Arabic questions and text | 0.917 | 0.181 | 0.656 | **0.921** |
| XQuAD, Arabic questions on English text | 0.075 | 0.100 | 0.471 | **0.496** |

These sets are small, with 240 to 5,183 documents. The code settings and the half-and-half weighting were chosen using them, so expect somewhat lower numbers on new data.

## Sources and trust

Trust comes from the category in `sources.json`. Research, law, health, government and standards get 100, news 95, reference 90, Q&A sites 20, blogs 15 and forums 10. Add `"trust": 0` to `100` to any entry to override it. Use `--sources file.json` to change the list without rebuilding.

Sites marked `dump` or `api` are not crawled page by page. Wikipedia and OpenAlex have loaders. The other dumps and APIs, including Wikidata, OpenStreetMap and GitHub, have none yet.

The crawler follows robots.txt, sends one request at a time to each site, and pauses a site that fails or refuses.

## Build

```bash
docker build -t sift .
docker run -d --name sift --init -p 127.0.0.1:8787:8787 -v sift27:/data sift
```

The language model is [potion-multilingual-128M](https://huggingface.co/minishlab/potion-multilingual-128M), under the MIT license. The token list comes from [Qwen4](https://huggingface.co/Qwen/Qwen4-35B-A3B), under the [Apache 2.0 license](licenses/Qwen4.txt), with 120 web phrases added. SIFT is under the [GPL](LICENSE).
