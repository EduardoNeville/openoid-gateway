# MCP tool-surface eval (#33)

Question: should the gateway keep its three MCP meta-tools (`discover`,
`inspect`, `run`), or expose the top ~40 endpoints as concrete MCP tools (with
the meta-tools still available as a fallback)? This change adds the measurement
harness and its task/catalog fixtures only. **The concrete-tool variant is not
shipped in this PR**: the gateway still exposes exactly the three meta-tools,
and no Rust code changed.

Everything here is deterministic with `--provider mock` and needs no network or
credentials. Real OpenAI/Anthropic tool-search measurement is **owner-run and
pending API credentials**; mock numbers are a self-test of the harness, not
vendor accuracy evidence.

## Arms

The harness compares three tool-surface arms from the same loaded catalog:

| arm | tools exposed | count (fixture) | notes |
| --- | --- | --- | --- |
| `meta3` | `discover`, `inspect`, `run` | 3 | the shipped gateway MCP surface |
| `concrete40` | top 40 concrete endpoint tools + fallback meta-tools (`discover`, `inspect`, `run` by default) | 43 | fallback is configurable with `--fallback-tools`; the top-40 selection is configurable with `--top` and `--traffic` |
| `all` | every endpoint in the loaded catalog as a concrete tool | 202 (fixture) | no meta-tool fallback; `--all-limit` can cap it |

Tools are encoded per provider:

- OpenAI (`--provider openai`, Responses API): `--openai-shape namespace`
  (default, one namespace per provider) or `function` (flat function tools).
- Anthropic (`--provider anthropic`, Messages API): tool names are sanitized
  to `^[a-zA-Z0-9_-]{1,64}$`.
- With `--tool-search auto` (default), concrete endpoint tools are deferred
  (`defer_loading: true`) for the vendor arms and the provider's tool-search
  tool is added. `--tool-search off` sends every tool directly with no deferral
  and no tool-search tool. `--tool-search on` forces vendor tool search for
  every arm. The mock provider ignores vendor tool search.
- `--anthropic-tool-search bm25|regex` selects the Anthropic tool-search
  variant (`tool_search_tool_<variant>_20251119`).

## Task set

`scripts/eval-tool-surface.tasks.json` contains 100 realistic selection tasks,
each with an `id`, a natural-language `prompt`, and a canonical
`expected_endpoint`:

- 46 hosted endpoints, 30 native endpoints and 24 connector (`kind: "http"`)
  endpoints, spanning 53 providers (86 free, 14 paid).
- Prompts describe the user need, including provider names where two providers
  overlap, so the expected endpoint is unambiguous.
- The harness resolves every `expected_endpoint` against the loaded catalog and
  reports unresolved tasks under `skipped_tasks`. `--self-test` also fails if
  any expected endpoint is missing or if the task set stops spanning
  hosted/native/connector entries.

`scripts/eval-tool-surface.catalog.json` is a checked-in 202-endpoint fixture
(122 hosted, 49 native, 31 connector) used for hermetic runs. It is not the
live multi-thousand-endpoint production catalog. Pass `--catalog <file>` or
`--catalog-url <url>` (public `/public/v1/endpoints` pagination) to evaluate
another catalog; tasks whose expected endpoints are absent are skipped and
listed in the report.

## Concrete arm selection heuristic

`selectTopEndpoints` is deterministic: **free-and-unique** free endpoints with
maximal provider diversity.

1. Free endpoints rank ahead of paid endpoints.
2. Within a tier, rank by optional traffic weight descending, then endpoint id
   ascending. With no traffic file every weight is 0, so the order is by id.
3. Pick provider-diverse passes: one endpoint per provider in pass 1, then a
   second per provider in pass 2, and so on, until `--top N` endpoints are
   picked. Free endpoints fill first; paid endpoints only fill leftover slots.
4. The result is returned in ranked order.

`--traffic <file>` accepts a JSON object mapping canonical endpoint ids to
non-negative numbers (invalid or negative weights fail fast):

```json
{
  "nasdaq--get_stock_quote": 1000,
  "weather_underground--get_forecast": 250
}
```

The same heuristic and string are included in every report as
`selectionHeuristic`.

## Run

Hermetic self-check and mock run (Node 22 built-ins, no network):

```bash
node scripts/eval-tool-surface.mjs --self-test
node scripts/eval-tool-surface.mjs \
  --provider mock --arms meta3,concrete40,all --out /tmp/eval-mock.json > /dev/null
```

The harness writes the JSON report to stdout (and `--out`) and prints the
summary table to stderr. The table includes per-arm selection accuracy,
average input/output/total tokens per task, errors, and tool-definition token
estimates (`defFull` for all definitions, `defInit` for what is loaded
initially under deferred/vendor tool search). The JSON report additionally
contains per-task results, selected endpoints, tool calls, skipped tasks,
catalog counts, measurement kind, and risk notes.

### Real vendor measurement (owner-run, credentials required)

Set the provider key only in your shell or secret store; never commit keys or
report files containing raw account data. `OPENAI_BASE_URL` and
`ANTHROPIC_BASE_URL` are optional full request URLs (default
`https://api.openai.com/v1/responses` and
`https://api.anthropic.com/v1/messages`); `ANTHROPIC_VERSION` overrides the
API version header.

```bash
OPENAI_API_KEY=... node scripts/eval-tool-surface.mjs \
  --provider openai --model <openai-model> \
  --arms meta3,concrete40,all --runs 3 --out eval-openai.json > /dev/null

ANTHROPIC_API_KEY=... node scripts/eval-tool-surface.mjs \
  --provider anthropic --model <anthropic-model> \
  --arms meta3,concrete40,all --runs 3 --out eval-anthropic.json > /dev/null
```

Useful variants: `--tool-search off` (concrete tools exposed directly, no
vendor tool search), `--openai-shape function`, `--anthropic-tool-search
regex`, `--top <n>`, `--traffic <file>`, `--catalog-url <url>`.

Required measurement before any shipping decision:

| vendor | model | arm | selection accuracy | avg total tokens/task | avg input | avg output | definition tokens (initial/full) |
| --- | --- | --- | --- | --- | --- | --- | --- |
| OpenAI | | `meta3` | | | | | |
| OpenAI | | `concrete40` | | | | | |
| OpenAI | | `all` | | | | | |
| Anthropic | | `meta3` | | | | | |
| Anthropic | | `concrete40` | | | | | |
| Anthropic | | `all` | | | | | |

Record the model name, date, harness commit and `--runs` with the results. Run
at least 3 runs per arm on the same 100 tasks and the same model settings;
report per-run variance if results differ between runs. Run both default
vendor tool search and `--tool-search off` if the proposal is specifically a
directly-exposed 40-tool MCP surface. No mock numbers may be used to fill this
table.

## Decision rule

Ship the top-40 concrete-tool surface (replacing the 3 meta-tools in the
gateway MCP server) **only if it wins on the required measurement**:

- On **both** OpenAI and Anthropic, `concrete40` selection accuracy is strictly
  higher than `meta3` on the same task set and runs; and
- `concrete40` average total tokens per task is within an acceptable token
  cost: no more than **1.25x** `meta3` on either vendor (or a tighter threshold
  agreed by the owner before running), and its initial tool-definition tokens
  fit the client context budget; and
- the result is not mixed across vendors.

If `concrete40` ties or loses accuracy on either vendor, is mixed, or only
wins at token cost above the threshold, keep the 3 meta-tools. `all` is a
reference arm, not a shipping candidate.

## Why the variant is not shipped in this PR

- Only the harness, fixture/task data and this document are added.
- No real vendor run has been performed: API credentials are owner-held and
  vendor tool-search request shapes/model names still need owner verification.
- Mock accuracy/token output is deterministic self-test only and is not
  evidence for or against the concrete surface.
- The gateway MCP surface stays at 3 meta-tools; no Rust changes or deploy
  changes are included.
