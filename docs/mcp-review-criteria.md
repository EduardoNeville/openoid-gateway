# MCP review criteria checklist (directory submissions #28/#31)

Mapping of Anthropic's MCP directory review checklist to the Openoid gateway
MCP surface (`POST /mcp`). This is reference material for the directory
submissions; nothing is submitted from this repo.

| Criterion | Status | How this implementation satisfies it |
| --- | --- | --- |
| No catch-all `api_request` / generic `run` tool | Pass | The generic `run` tool is split into `run_read` (hosted/native endpoints and GET/HEAD/OPTIONS connector rows) and `run_write` (POST/PUT/PATCH/DELETE connector rows). `run_read` rejects mutating endpoints and `run_write` rejects read-only endpoints with `isError: true`, `invalid_input` (400) and the REST error JSON before auth, claim or execution. `discover` and `inspect` only navigate the catalog. |
| Domain match | Pass | All four tools are named and titled for the Openoid data catalog: `discover` (Search Openoid Catalog), `inspect` (Inspect Openoid Endpoint), `run_read` (Run Read-Only Endpoint), `run_write` (Run Mutating Endpoint). Provider guidance in the `discover` description and results is generated from the live registry. |
| Tool annotations | Pass | Every tool in `tools/list` has `annotations.readOnlyHint` and `annotations.destructiveHint`: `discover`, `inspect` and `run_read` are `readOnlyHint: true, destructiveHint: false`; `run_write` is `readOnlyHint: false, destructiveHint: true`. Covered by `gateway/tests/mcp.rs`. |
| Human-readable `title` | Pass | Every tool sets a top-level `title` alongside `annotations` in serialized `tools/list` output. |
| Intent-first descriptions with usage guidance | Pass | Every description starts with its use case and contains both `Use when ...` and `Not for ...` (for search, inspection, read-only execution and mutating execution respectively). Server `instructions` stay short (counts, discover -> inspect -> run_read/run_write flow, auth/keys, errors, docs URL) and no longer enumerate providers. |
| Small tool surface | Pass | Four tools total (`discover`, `inspect`, `run_read`, `run_write`), well below Anthropic's 30-50 tool threshold. No `runs` tool: the gateway keeps no run history. |
| Provider enumeration outside `instructions` | Pass | `instructions` only reports endpoint/provider counts. The `discover` description carries the live provider count and representative provider ids, and `discover` cards carry each endpoint's `provider`. |
| Verification | Pass | `gateway/tests/mcp.rs` checks tool names, `title`, annotations, `Use when`/`Not for`, provider guidance in `discover`, short instructions, and `run_read`/`run_write` classification for GET/POST connector rows and native/hosted endpoints. `gateway/tests/docs.rs` checks the generated docs and OpenAPI `/mcp` summary. |
