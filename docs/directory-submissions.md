# MCP directory submissions (#28, #31)

These submissions are **external owner actions**: nothing here publishes or
submits the server automatically. Prepare the review checklist and run the
owner steps manually after the #27 MCP tool-surface PR is merged and deployed
(`docs/mcp-review-criteria.md` / README checklist tracks the tool annotations
and intent-first description criteria).

Remote endpoint for both directories: `https://gateway.openoid.dev/mcp`
(stateless Streamable HTTP, `MCP-Protocol-Version: 2025-06-18`). Public docs:
`https://gateway.openoid.dev/SKILL.md`, `https://gateway.openoid.dev/openapi.json`,
`https://gateway.openoid.dev/llms.txt`, and `https://openoid.dev/docs`.
Free public data endpoints are keyless; no OAuth is needed for the public-data
tools (paid/BYOK endpoints optionally accept an Openoid API key).

## Pre-submission gate (both directories)

- [ ] #27 merged and deployed: `tools/list` includes `title`,
      `readOnlyHint`, `destructiveHint` on every tool; tool descriptions are
      intent-first with an explicit "Not for X"; provider enumeration is out of
      the server `instructions` string; the surface stays small (4 tools:
      `discover`, `inspect`, `run_read`, `run_write`).
- [ ] Verify live without printing secrets:
      ```bash
      curl -sS -X POST https://gateway.openoid.dev/mcp \
        -H 'content-type: application/json' \
        -H 'accept: application/json, text/event-stream' \
        -H 'MCP-Protocol-Version: 2025-06-18' \
        -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
      ```
      Check every tool has `title` and `annotations.readOnlyHint` /
      `annotations.destructiveHint`; `discover`/`inspect`/`run_read` are
      read-only, `run_write` is destructive.
- [ ] Confirm the public endpoint `/health` is `ok` and the remote URL uses
      HTTPS (`https://gateway.openoid.dev/mcp`).
- [ ] Re-read the current review criteria and directory policy at submission
      time (links below) — policies change.

## #28 — Claude Connectors Directory (Community)

Requirements (re-read at submission time):
<https://claude.com/docs/connectors/building/submission>,
<https://claude.com/docs/connectors/building/review-criteria>,
<https://support.claude.com/en/articles/13145358-anthropic-software-directory-policy>.

- [ ] Remote HTTPS MCP only (local/MCPB deprecated).
- [ ] Per-tool `title` + `readOnlyHint`/`destructiveHint` (from #27).
- [ ] Public docs URL available (see docs URLs above) — required by publish
      date.
- [ ] OAuth 2.0 only for authed tools; none required for public data. Do not
      add OAuth unless an authed tool needs it.
- [ ] Submit at `claude.ai/directory/manage` from a paid Claude plan; expect
      an automatic policy scan and an initial **Community** listing; Verified
      is an automatic escalation with functional testing.
- [ ] Record the listing URL and review outcome in issue #28.

## #31 — ChatGPT app directory (do this last)

Requirements (re-read at submission time):
<https://developers.openai.com/plugins/deploy/app-review>,
<https://developers.openai.com/plugins/plugin-guidelines>.

- [ ] Build a **plugin wrapper** around the remote MCP gateway — a bare remote
      MCP server is not listed.
- [ ] Complete org identity verification (enforced at review) and use a public
      domain (`openoid.dev` / `gateway.openoid.dev`).
- [ ] One published and one in-review version at a time.
- [ ] Tool scan re-check: every tool must still carry `readOnlyHint` (and
      `destructiveHint` where applicable) after #27.
- [ ] Prepare and run test cases that must pass at review (e.g. keyless free
      calls: `discover`, `inspect`, hosted `nasdaq--get_stock_quote`, native
      `openmeteo--forecast`, connector `defillama--hacks`).
- [ ] Submit through the ChatGPT app/plugin review flow; "Enhanced
      distribution" is explicitly not requestable.
- [ ] Record the submission date and review outcome in issue #31; expect a slow
      review, not a fast listing.
