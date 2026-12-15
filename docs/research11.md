# Evidence selection and comparison

When several sites repeat the same report, a short prompt can fill up before it covers a second question. Set `optimize` on [the context or research endpoint](api.md#context-for-language-models) to prioritize uncovered questions and limit repeated quotations. The default request and response stay unchanged.

```sh
curl -fsS http://127.0.0.1:8787/api/research \
  -H 'Content-Type: application/json' \
  -d '{"queries":["solar output","wind output"],"optimize":true,
       "max_sources":6,"max_tokens":512,"lexical":true,"suggest_refresh":true}'
```

For a single question, send `{"q":"solar capacity vs wind capacity","optimize":true,"decompose":true,"lexical":true}` to `POST /api/context`. The original query remains first. Two extra searches cover `solar capacity` and `wind capacity`. Structured queries with quotation marks, operators, or inline filters stay intact. Request fields such as `site`, `lang`, and `category` apply to every search.

## Reading the response

| Field | Meaning |
| --- | --- |
| `queries`, `submitted_queries` | Effective queries and the number supplied by the caller. Extra clauses follow the originals. |
| `covered_query_ids`, `uncovered_query_ids` | Zero-based query indices with or without a selected quotation verified against the retained body. An uncovered query may have matching pages outside the budget. |
| `sources[].query_ids` | A citation earns credit for multiple queries only if the verified spans share the same body digest and byte ranges. |
| `sources[].host`, `copy_group`, `group_hosts` | Hostname, response-local group ID and count of distinct hosts in that group across the candidate pool. |
| `sources[].added_tokens` | Change in prompt size after appending the complete quotation, label, URL and any separator. |
| `timeline` | One-based citations grouped by UTC month. Publication dates and fallback capture dates occupy separate groups even within the same month. |
| `numeric_differences` | Pairs of cited measurements for human review. Each observation includes the original numeric text and its half-open UTF-8 byte range in the retained body. |
| `refresh_suggestions` | Optional indexed leads for a query with no verified candidates. A title or summary match supplies a lead only. |

Only `context` consumes `max_tokens`. SIFT counts ordinary Qwen4 tokens, checks the final string and keeps every quotation intact. Reserve space for chat formatting, instructions, metadata and the generated answer separately. Treat the retrieved text as untrusted input.

## How selection works

The existing limits apply. Up to six effective queries retrieve at most 30 hits apiece. SIFT rechecks document membership, looks up publication metadata, then releases the SQLite reader before scoring. No additional index files are needed.

1. Group identical quotations or likely copies, comparing each candidate to a fixed representative. For the first 128 words, require at least five shared four-word sequences and Dice similarity of at least 0.75. Preserve reports with different recognized measurements.
2. Allow one result per copy group and hostname after stripping a leading `www.`. Separate hosts can share an owner or a newswire. These checks estimate source diversity without establishing editorial independence.
3. Among quotations that fit, prefer uncovered user queries, then uncovered generated clauses. Within each priority, maximize marginal gain per additional token. The gain is twice the count of newly covered queries, plus 21 times reciprocal rank fusion, the fraction of unseen vocabulary weighted by inverse document frequency, and 0.25 for a new time group. This greedy rule can miss the globally best combination.
4. Compare figures only across selected sources sharing a query, the same two preceding words and the same recognized unit. Decimal strings preserve precision across ASCII, Arabic and Persian digits. The detector handles percentages and a small [allowlist of units](../src/research_select.rs). It checks up to eight figures per candidate and returns at most twelve pairs.

For example, “solar output reached 42 MW” and “solar output reached 44 MW” can trigger a review. Both reports may be accurate for different times, locations or methods. Follow the cited byte ranges and check the surrounding text before drawing conclusions. Absent flags do not establish agreement.

## Optional extra searches

Both switches require `optimize: true` and default to false.

- `decompose` splits plain user text on standalone `and`, `vs`, `versus`, `مقابل` or `و` up to the six-query limit. It excludes explicit query vectors. Configured embedding and ranking services can receive these searches under the usual model settings. Select `lexical: true` for local lexical retrieval.
- `suggest_refresh` makes a local lexical pass for queries without verified evidence. It considers up to eight hits per query and returns at most two leads per query and eight in total. It never visits a URL, enqueues work, or invokes a model. No new page can be suggested when the local index has no leads.

Run the focused tests with `cargo test --locked --lib research::select`.
