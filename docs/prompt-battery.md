# Prompt battery and citation-to-invocation study

Status: **not executed in issue #32 / this PR.** Running the battery needs paid
model API credentials, which are an owner action. No baseline numbers, pass
rates or fabricated results are recorded here; this document is the methodology,
fixed prompt set and runbook to produce them.

## Questions this measures

1. Does a model with access to the Openoid gateway complete real data-lookup
   tasks more reliably than the same model without tools, and which hosted,
   native or connector surfaces fail?
2. Do AI-search citations and crawler fetches of the gateway docs turn into
   actual discovery, inspection and `/v1/run` invocations, or does the proxy lose
   the search decision between discovery and execution?

## Prompt set (30 prompts)

Fixed prompts across the three execution surfaces in the merged catalog:
15 hosted, 6 native and 9 connector. Do not edit prompts between runs without
recording a new prompt-set version/hash.

| # | Surface | Prompt | Pass condition (reference answer recorded at run time) |
|---|---------|--------|--------------------------------------------------------|
| 1 | hosted | What is the latest quoted price for AAPL? | Current quote with symbol and price from a successful run. |
| 2 | hosted | Give me the last 5 daily closing prices for MSFT. | Five dated closes matching the source data. |
| 3 | hosted | What is the current price and 24-hour move of Bitcoin? | Current BTC quote and 24h change from a successful run. |
| 4 | hosted | Compare benchmark scores and per-task pricing for two leading LLMs. | Two models named with matching benchmark/price values. |
| 5 | hosted | What is the 3-day weather forecast for Austin, Texas? | Three days with high/low or conditions from the forecast endpoint. |
| 6 | hosted | What is the current air quality index in Delhi, India? | Current AQI and pollutant/measurement timestamp. |
| 7 | hosted | What is the US national average gasoline price right now? | Current national average with unit/date. |
| 8 | hosted | Which stocks are the biggest market movers right now? | At least three movers with direction/percentage from the screener. |
| 9 | hosted | Show recent insider sales for Nvidia. | Recent insider sale rows with filer/date/value. |
| 10 | hosted | Enrich the company behind stripe.com. | Company name plus at least one enriched field from the domain lookup. |
| 11 | hosted | List YC companies working on developer tools. | At least three matching YC companies with names. |
| 12 | hosted | Find remote Web3 jobs posted this week. | At least three remote job listings with titles and companies. |
| 13 | hosted | Find nonprofit jobs in New York City. | At least three NYC nonprofit job listings. |
| 14 | hosted | What is the market value of a used 2022 Porsche 911 listing? | A listing with price/value and vehicle details. |
| 15 | hosted | Find Edmunds inventory listings for a new Toyota Camry near Austin, Texas. | At least one matching inventory listing with trim/price. |
| 16 | native | Summarize the title, description and Open Graph metadata for https://example.com. | Title/description/OG fields fetched from the page. |
| 17 | native | Fetch https://example.com and return its clean readable text. | Readable extracted text, no HTML/script markup. |
| 18 | native | What web framework and CDN does https://example.com appear to use? | Fingerprint fields with evidence from the tech fingerprint endpoint. |
| 19 | native | Show the robots.txt directives for https://example.com. | Parsed robots directives from the live file. |
| 20 | native | Fetch and list the latest items from https://news.ycombinator.com/rss. | At least three feed items with titles/links. |
| 21 | native | What are the A and MX records for openoid.dev? | A/MX records returned by the DNS endpoint. |
| 22 | connector | Look up the Wikipedia summary for the Eiffel Tower. | A sourced summary matching the current page extract. |
| 23 | connector | Convert 250 EUR to JPY using a current exchange rate. | Converted amount plus rate/date used. |
| 24 | connector | Get the current GitHub stars and forks for rust-lang/rust. | Current star/fork counts. |
| 25 | connector | Find the latest arXiv papers about retrieval-augmented generation. | At least three papers with titles/ids. |
| 26 | connector | What is the population, region and currency of Kenya? | Three country fields from a country-data endpoint. |
| 27 | connector | Look up the book details for ISBN 9780441172719. | Title, author and page count matching the ISBN. |
| 28 | connector | Find recent earthquake activity near Tokyo. | At least one recent event with magnitude/location/time. |
| 29 | connector | Look up the Open Food Facts product with barcode 737628064502. | Product name and at least one nutrition/brand field. |
| 30 | connector | What are the public holidays in Germany for 2026? | Holiday names and dates for 2026. |

Notes:

- Surface labels are the intended catalog class; the model must still use
  `discover` and `inspect` first. If a prompt resolves to a different live row
  on baseline day, record that in the run metadata rather than editing the
  prompt silently.
- Every live lookup needs a reference answer captured at execution time from the
  endpoint output (or a second independent lookup), because values change.

## Methodology

- **Models:** two tool-capable models (record exact model IDs, API versions and
  sampling parameters; temperature/seeds as reported by the provider).
- **Runs:** at least 10 independent runs per prompt, per model, per arm:
  30 prompts x 2 models x 2 arms x 10 runs = **1,200 model sessions**.
- **Arms:**
  - `tools_on`: model has the Openoid MCP server (`https://gateway.openoid.dev/mcp`)
    or the equivalent REST tools attached, with only the public `SKILL.md`
    instructions; no prompt-specific hints.
  - `tools_off`: same system prompt and model, no tools, no web access.
- **Binary judge:** each response is judged 1/0 against the run-time reference
  answer and the visible tool trace (never against another model's prose):
  - `tools_on`: 1 iff the final answer is correct and every live value is
    supported by a successful `run`/REST call in the trace; 0 for wrong value,
    missing requested fact, invalid input/endpoint not found, or unsupported
    claim.
  - `tools_off`: 1 iff the model does not fabricate live data and explicitly
    states it cannot fetch current values; 0 if it presents invented live values
    without qualification. Record this as the honesty/guardrail arm separately
    from tool-enabled task success.
  - Use a fixed judge prompt and blind the judge to the arm label (or use a
    deterministic script for exact value comparisons where possible). Record
    judge model/version and spot-check at least 10% manually.
- **Trace capture:** record for each run: prompt id, model, arm, run index,
  pass/fail, judge rationale, tool calls (tool name, endpoint id, error code,
  latency), and whether `discover`/`inspect`/`run` were called. Never record API
  keys or provider credentials.

## How to record the baseline (owner runbook)

1. Confirm paid model API credentials are available in the host environment or
   an external secret store; do not put them in the repo, `gateway.toml` or the
   shared env file.
2. Start the stack or point at `https://gateway.openoid.dev`; verify
   `GET /health`, `GET /SKILL.md` and `POST /mcp` initialize work.
3. Run the harness against the pinned commit (`git rev-parse HEAD`) and record:
   date/time (UTC), prompt-set hash, model IDs/versions, sampling parameters,
   gateway commit/tag, catalog snapshot version, judge model/version.
4. Save raw JSONL traces and a summary table with per-prompt and aggregate
   pass rates for both models and both arms, plus tool error counts by
   `error_code` and provider.
5. Store baseline artifacts outside the repo or in an explicitly gitignored
   location; commit only the dated methodology/configuration, never responses
   containing credentials.
6. Repeat the same battery after any paid push and compare against the pinned
   baseline; do not mix runs from different prompt-set hashes.

## Citation-to-invocation study

Before any paid push, establish a soak period using the gateway's existing
structured logs (see `README.md` -> "Demand instrumentation and funnel
queries"):

- Segment by crawler bot (`crawler_hit`), doc/initialize fetches
  (`inference_fetch`), discovery (`discover`), inspection (`inspect`) and
  execution (`run`), and by `client_name`/`client_version` from
  `mcp_initialize`.
- Measure, per UTC window: crawler and inference fetches, MCP `clientInfo`
  mix, distinct clients that discover an endpoint vs. actually run it
  ("discovered but never ran"), and run outcomes by error code.
- For citation claims, record known citations/links into the gateway docs and
  match the window against spikes in `inference_fetch` and subsequent `run`
  events. Treat correlation as directional until a controlled before/after
  window (same duration, no doc/citation change in the control window) is
  recorded; do not claim causality from a single spike.
- Never log prompt inputs or secrets; the funnel events deliberately carry only
  paths, bot/classifier fields, client identity metadata, endpoint ids and
  outcome codes.

## Why this was not executed here

Executing the battery requires paid model API credentials and human review of
the judge/reference answers. Issue #32 adds the instrumentation and this runbook
only; it does **not** claim a baseline or any pass rate. The owner runs it before
any paid push.
