# openoid-gateway

The Openoid gateway: **the data plane for the whole Openoid catalog** behind one
MCP + REST front door. It merges the 122 hosted endpoints from the 14 servers in
`servers/`, the 49 native endpoints from `servers/openoid-native`, and the live
connector catalog from Node's control plane into one registry, then runs every
endpoint (hosted backend, native `/v1/run`, or the Rust HTTP connector executor)
with control-plane auth, billing/audit and idempotency.

Remaining work for future agents: see [ROADMAP.md](ROADMAP.md).

## Architecture

Two origins, two services:

- **Gateway** (`gateway.openoid.dev`, this repo, Rust): public data
  plane. `POST /v1/discover`, `/v1/inspect`, `/v1/run`, stateless MCP
  Streamable HTTP at `/mcp` (four tools: `discover`, `inspect`, `run_read`,
  `run_write`) and the generated docs (`/SKILL.md`, `/llms.txt`,
  `/llms-full.txt`, `/openapi.json`, `/.well-known/*`). It also serves
  `GET /registry.json` — the raw hosted 122-endpoint registry, public and
  `cache-control: no-store` — which Node polls every 60 s.
- **Node Openoid** (`openoid.dev`, separate repo, `http://openoid:8890`
  on `proxy-net`): control plane and website. It owns accounts, API keys, the
  live catalog at `GET /internal/catalog`, idempotent run booking
  (`POST /internal/runs/claim` / `runs/finish`), BYOK provider keys, and the key
  minting UI.

Canonical catalogue browsing and counts live only on Node:
`https://openoid.dev/public/v1/{stats,endpoints,endpoints/{id},providers,categories}`.
The gateway's former duplicate `/public/v1/*` merged-catalog views were removed
(ROADMAP item 8) so the two catalogs cannot drift; gateway clients discover the
live merged catalog with `POST /v1/discover` and inspect it with
`POST /v1/inspect`.

The gateway talks to Node's token-gated `/internal/*` API with
`x-openoid-internal: $OPENOID_INTERNAL_TOKEN`. The gateway attaches the shared
env file `/home/eduardoneville/.config/openoid-shared/env` with `env_file:` in
compose for that token and any connector provider credentials it needs. The
BYOK sealing key `OPENOID_SECRET` is Node-only and belongs in a separate
`/home/eduardoneville/.config/openoid-secret/env` file (two-file split; see
[Secrets](#secrets)). Until the host split lands, the shared file still
contains it, so the gateway container temporarily inherits it. Nothing secret
is baked into either image.

Merged catalog: ~4,388 endpoints from ~151 providers (~236 free) — 122 hosted
free tools from 14 providers, 49 native endpoints, and ~4,217 connector rows
(`kind: "http"` specs executed by `gateway/src/connector.rs`). The hosted
`registry/registry.json` stays at 122 endpoints; Node's snapshot is merged in at
runtime and refreshed every `control.catalog_refresh` (30 s) with an ETag
(`304` keeps the current registry). Snapshot rows may carry optional additive
`keywords` and `aliases` for discovery scoring; absent fields (or blank entries)
are treated as empty. Node's `GET /internal/catalog` must export them for
connector/native rows to rank on them (paired `openoid` lane item 5).

### Auth, audit and keys

- Free endpoints (`free: true`) need no key: anonymous calls are booked to the
  anonymous account.
- Paid or BYOK endpoints need an Openoid API key (`POST
  https://openoid.dev/v1/keys`) sent as `Authorization: Bearer
  <key>` or `X-API-Key: <key>`. A provider's own account key is stored once at
  `POST https://openoid.dev/v1/provider-keys` and fetched per
  run; a set env var (e.g. `ACME_API_KEY`) takes precedence.
- Every run is claimed before execution and finished with its output or
  `code: message` error afterwards. `Idempotency-Key` (or body
  `idempotency_key`) replays the stored outcome for authenticated callers.
- **Fail-closed audit**: if Node is down, the catalog refresh keeps the last
  merged registry and the docs still work, but `/v1/run` and MCP `run_read`/`run_write` answer
  `503 upstream_unavailable` (control plane unavailable) instead of executing
  unaudited runs.

### Rate limits

- Every caller (anonymous and keyed) is bounded by a trusted-client-IP token
  bucket (`[limits] rate_limit_per_min = 120`, `rate_limit_burst = 40`);
  `/health` is exempt. Client IP trust only applies when the TCP peer is
  loopback/private: `CF-Connecting-IP` first, then the right-most untrusted
  `X-Forwarded-For` hop, else the peer.
- Authenticated callers additionally have a per-account token bucket keyed by
  the `account_id` resolved from `/internal/auth`
  (`per_account_rate_limit_per_min = 300`, `per_account_rate_limit_burst = 60`;
  set both to `0` to disable). It is enforced in `execute_run` after auth and
  before validation, claim, execution and finish: over-limit requests get
  `429 rate_limited` (`Retry-After: 1`) with no claim, backend call or finish.
  There are no separate per-API-key limits; keys belonging to the same account
  share one bucket.
- **Anonymous policy**: free endpoints are keyless and anonymous. The per-IP
  burst is the only anonymous control — there is no long-window anonymous
  quota (the old Node 300-runs-per-5-hours quota was not carried over).

### Connector limits

Connector rows (`Exec::Connector`) get per-provider state keyed lazily by the
catalog `provider_id` from the merged registry, so providers introduced by the
Node snapshot are covered without startup enumeration. Keys under `[connector]`:

- `max_inflight_per_provider` (default `4`): in-flight requests per provider.
  A full provider answers `503 upstream_unavailable` immediately (try-acquire,
  no queue) instead of consuming global concurrency slots.
- `failures_to_open` (default `5`): consecutive upstream failures before that
  provider's breaker opens. Transport errors, upstream timeouts, 5xx and
  unreadable responses count; 4xx client errors and connector config/validation
  errors (`provider_not_configured`, `invalid_spec`, `blocked_target`,
  `dns_failure`) do not.
- `open_for` (default `"15s"`): how long an open breaker rejects calls with
  `503 upstream_unavailable` before admitting one half-open probe; a successful
  probe closes it and a failed probe reopens it. Validation errors stay `422`.

## Layout

| path | role |
| `servers/<name>` | git submodules: the 14 free servers plus `openoid-native` (Node 22+, built-ins only, no deps) |
| `scripts/build-registry.mjs` | generates `registry/registry.json` (122 hosted endpoints), `deploy/servers.json` (15 backends) and the test fixture from the 14 handlers |
| `scripts/eval-tool-surface.mjs` | MCP tool-surface eval harness: `meta3`, `concrete40`, `all` arms; deterministic mock self-test plus OpenAI/Anthropic adapters |
| `docs/tool-surface-eval.md` | arms, task set, selection heuristic, vendor measurement and decision rule for issue #33 |
| `registry/registry.json` | static hosted catalog: 14 providers, 122 endpoints with canonical ids and input schemas (kept for Node's sync) |
| `gateway/` | the Rust crate: `axum` + `rmcp` + `reqwest`, the single MCP server and REST router, control-plane client, connector executor |
| `docs/mcp-review-criteria.md` | MCP directory review-criteria checklist mapped to this implementation (submissions #28/#31) |
| `deploy/Dockerfile.servers` | one image `ghcr.io/eduardoneville/openoid-servers` for all 15 Node backends |
| `deploy/Dockerfile.gateway` | the gateway image: multi-stage `rust:1-slim` build, `debian:trixie-slim` runtime, CA certs copied from the builder, non-root uid 10001, `--healthcheck` |
| `deploy/gateway.toml` | the production config baked into the image at `/etc/openoid/gateway.toml` (keys match `gateway/src/config.rs`, including `[control]` and `[metrics]`) |
| `deploy/servers.json` | backend name -> `http://<compose-service>:8080` (15 entries incl. `openoid-native`) |
| `deploy/docker-compose.yml` | 16 services: 14 backends + `openoid-native` on the private `openoid-gw-net` (192m/0.5 cpu each) plus `gateway` on `openoid-gw-net` + `proxy-net` (256m/1.0 cpu, `127.0.0.1:8892:8892`, Traefik labels for `gateway.openoid.dev`) |

The 14 hosted servers (122 endpoints): aaa-gas-prices 13, artificial-analysis 9,
carfax 11, edmunds 3, finviz 5, idealist 9, iqair 4, nasdaq 20, secform4 11,
the-companies-api 6, weather-underground 10, web3.career 9, yahoo-finance 6,
ycombinator 6. Provider id `yahoo-finance-free` for the `yahoo-finance` service;
`web3-career` is the DNS-safe service name for `servers/web3.career`.
`servers/openoid-native` serves the 49 native endpoints from Node's catalog.

## Run the servers (M0)

```bash
git submodule update --init --recursive
docker build -f deploy/Dockerfile.servers -t ghcr.io/eduardoneville/openoid-servers:manual .
OPENOID_GW_TAG=manual docker compose -f deploy/docker-compose.yml up -d --wait --wait-timeout 120
docker ps --filter label=com.docker.compose.project=openoid-gateway   # want 15 backends (healthy)
docker run --rm --network openoid-gw-net alpine:3.21 \
  wget -qO- http://nasdaq:8080/health                                 # from a peer container
OPENOID_GW_TAG=manual docker compose -f deploy/docker-compose.yml down
```

Each backend exposes `GET /health`; hosted and native servers expose
`POST /v1/run {"endpoint":"<id>","input":{...}}` inside the network; nothing is
published to the host. Only the gateway joins `proxy-net`.

## Build and run the stack (gateway + 15 backends + Node)

Both Openoid images share the `OPENOID_GW_TAG` tag variable, so one deploy
switches everything. The compose project expects a Node Openoid container named
`openoid` on the external `proxy-net` exposing port 8890 (`control.url` in
`deploy/gateway.toml`) and the shared env file at
`/home/eduardoneville/.config/openoid-shared/env` with `OPENOID_INTERNAL_TOKEN`
set (the same token Node validates):

```bash
git submodule update --init --recursive
docker build -f deploy/Dockerfile.servers -t ghcr.io/eduardoneville/openoid-servers:manual .
docker build -f deploy/Dockerfile.gateway -t ghcr.io/eduardoneville/openoid-gateway:manual .
OPENOID_GW_TAG=manual docker compose -f deploy/docker-compose.yml up -d --wait --wait-timeout 180
docker ps --filter label=com.docker.compose.project=openoid-gateway   # want 16 (healthy)
curl -s http://127.0.0.1:8892/health                                  # merged catalog counts
curl -s http://127.0.0.1:8892/registry.json | head                    # hosted 122 endpoints
curl -s http://127.0.0.1:8892/SKILL.md | head -20
curl -s -X POST http://127.0.0.1:8892/mcp \
  -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2025-06-18' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"curl","version":"1"}}}'
OPENOID_GW_TAG=manual docker compose -f deploy/docker-compose.yml down
```

`deploy/gateway.toml` is baked into the image at `/etc/openoid/gateway.toml`
(the image sets `OPENOID_GW_CONFIG`), together with `registry.json` and
`servers.json` under `/etc/openoid/`. `--check` validates all three without
starting the server:

```bash
docker run --rm ghcr.io/eduardoneville/openoid-gateway:manual --check
# config ok: 122 endpoints, 14 providers, 15 backends
```

The gateway has no `depends_on`: a backend that is down or still starting is
a 503 `upstream_unavailable` on `/v1/run`, not a failed gateway start; if Node
is unreachable at boot the gateway warns and serves the hosted-only catalog
until the first successful refresh. It publishes only `127.0.0.1:8892` on the
host (host curl / `tailscale serve`); Traefik routes
`gateway.openoid.dev` over `proxy-net`. The private Prometheus listener is
published separately on host loopback `127.0.0.1:9091:9090` and is not on the
Traefik router (see [Observability and alerting](#observability-and-alerting)).

## Run the gateway locally

```bash
cd gateway
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release
```

Point a config file at the repo's registry and servers files and at a running
Node instance (`control.url`; without one the gateway serves the hosted-only
catalog and `/v1/run` answers 503 `upstream_unavailable`), then start it:

```toml
# /tmp/gateway.toml — omitted sections keep the defaults in src/config.rs
[server]
bind = "127.0.0.1:8892"
public_origin = "https://gateway.openoid.dev"

[registry]
path = "/path/to/openoid-gateway/registry/registry.json"
servers = "/path/to/openoid-gateway/deploy/servers.json"

[control]
url = "http://127.0.0.1:8890"
request_timeout = "2s"
catalog_refresh = "30s"

[mcp]
public_hosts = ["gateway.openoid.dev"]

[limits]
# loopback bind + local Node for testing: relax rate-limit trust as needed
```

```bash
export OPENOID_INTERNAL_TOKEN="<same token as Node>"
./target/release/openoid-gateway --config /tmp/gateway.toml --check   # validate config + registry
./target/release/openoid-gateway --config /tmp/gateway.toml           # serve
./target/release/openoid-gateway --config /tmp/gateway.toml --healthcheck
curl -s http://127.0.0.1:8892/health
```

`--config` also reads `OPENOID_GW_CONFIG` and defaults to
`/etc/openoid/gateway.toml`. With a Node instance on `control.url` the merged
catalog refreshes at boot and every `catalog_refresh`; without live backends or
Node, `/v1/discover`, `/v1/inspect`, `/mcp` and the generated docs still work
from the registry, while `/v1/run` answers 503 `upstream_unavailable`.

### REST

All routes are JSON with `cache-control: no-store`; every endpoint id accepts
the canonical form (`nasdaq--get_stock_quote`) or, for hosted endpoints, the
original repo id as an alias. CORS is enabled for the exact origins in
`[server] cors_origins` (production: `https://openoid.dev`),
allowing `GET`/`POST`/`OPTIONS` and `content-type`, `authorization`,
`x-api-key`, `idempotency-key`, `accept`.

```bash
curl -s -X POST http://127.0.0.1:8892/v1/discover \
  -H 'content-type: application/json' -d '{"query":"stock quote","provider":"nasdaq"}'
curl -s -X POST http://127.0.0.1:8892/v1/inspect \
  -H 'content-type: application/json' -d '{"endpoint":"nasdaq--get_stock_quote"}'
curl -s -X POST http://127.0.0.1:8892/v1/run \
  -H 'content-type: application/json' \
  -d '{"endpoint":"nasdaq--get_stock_quote","input":{"symbol":"AAPL"}}'
# paid/BYOK endpoint: needs an Openoid API key (and a stored provider key for BYOK)
curl -s -X POST http://127.0.0.1:8892/v1/run \
  -H 'content-type: application/json' -H 'authorization: Bearer ok_...' \
  -d '{"endpoint":"acme--get_thing","input":{"id":"42"}}'
```

Also: `GET /health`, `GET /registry.json` (hosted 122-endpoint JSON for Node).
The gateway no longer serves `/public/v1/*`: the canonical catalogue API is
Node's `https://openoid.dev/public/v1/{stats,endpoints,endpoints/{id},providers,categories}`
and the gateway's duplicate merged-catalog views were removed (ROADMAP item 8)
to avoid drift; use `POST /v1/discover` and `POST /v1/inspect` here for the live
merged catalog. Discover cards and inspect details include `read_only`
(hosted/native endpoints and GET/HEAD/OPTIONS connector rows are read-only;
POST/PUT/PATCH/DELETE connector rows are writes). Errors are
`{error:{code,message,details?}}`:
400 `invalid_input`, 401 `unauthorized`, 404 `endpoint_not_found`, 422
(`upstream_error`, `provider_not_configured`, `invalid_spec`, `timeout`,
`blocked_target`, `dns_failure`), 429 `rate_limited` (per-IP or per-account) or
`upstream_rate_limited`, 503 `upstream_unavailable`, 504 `upstream_timeout`.

## MCP (Streamable HTTP)

`POST /mcp` is a stateless MCP Streamable HTTP endpoint (no `Mcp-Session-Id`;
`GET`/`DELETE` return 405). It exposes exactly four tools:

- `discover {query, limit?: 1..50 (default 10), provider?}` — same payload as `/v1/discover`;
  description carries live provider guidance (provider count + representative ids)
- `inspect {endpoint}` — same payload as `/v1/inspect`, with the authoritative `input_schema`
  and `read_only` classification
- `run_read {endpoint, input?, idempotency_key?}` — executes read-only endpoints (hosted/native
  endpoints and connector rows whose `spec.method` is GET/HEAD/OPTIONS); same envelope as
  `/v1/run` and the same auth/claim/finish path (`Authorization: Bearer` / `X-API-Key` headers
  are forwarded from the HTTP request)
- `run_write {endpoint, input?, idempotency_key?}` — executes mutating connector rows
  (POST/PUT/PATCH/DELETE) through the same path

`run_read` rejects a mutating endpoint and `run_write` rejects a read-only endpoint
with `isError: true` and the REST `invalid_input` JSON (400) before auth, claim or
execution. Every tool carries a human-readable `title` and MCP annotations:
`discover`/`inspect`/`run_read` are `readOnlyHint: true, destructiveHint: false`;
`run_write` is `readOnlyHint: false, destructiveHint: true`. Descriptions are
intent-first (`Use when ...` / `Not for ...`); see
[docs/mcp-review-criteria.md](docs/mcp-review-criteria.md) for the directory
review checklist mapping.

Tool failures (validation 400, auth 401, connector 422, upstream 429/502/503/504)
come back as a tool result with `isError: true` and the REST error JSON as text;
unknown tools are JSON-RPC `-32602`. There is no `runs` tool: the gateway keeps no
run history (Node holds the audit log).

The `Host` header must be in `[mcp] public_hosts` or `localhost`, `127.0.0.1`,
`::1` (anything else is 403); `deploy/gateway.toml` allows both
`gateway.openoid.dev` and the tailnet host
`phalanx.tail281a7a.ts.net`. Requests need `content-type: application/json` and
`accept: application/json, text/event-stream`; send
`MCP-Protocol-Version: 2025-06-18` (supported: `2025-06-18`, `2025-03-26`).

```bash
curl -s -X POST http://127.0.0.1:8892/mcp \
  -H 'content-type: application/json' \
  -H 'accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2025-06-18' \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"curl","version":"1"}}}'

curl -s -X POST http://127.0.0.1:8892/mcp \
  -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"discover","arguments":{"query":"weather forecast","limit":3}}}'
```

Attach it from an MCP client:

```bash
claude mcp add --transport http openoid https://gateway.openoid.dev/mcp
```

Or in a project `.mcp.json` (or `.claude.json`):

```json
{ "mcpServers": { "openoid": { "type": "http", "url": "https://gateway.openoid.dev/mcp" } } }
```

Official MCP Registry metadata is prepared in [`server.json`](server.json)
(`dev.openoid/gateway`, streamable-http at `https://gateway.openoid.dev/mcp`);
it is published by the owner, not from automation. The DNS-proof and
`mcp-publisher` runbook, aggregator pickup checklist, 30-day watch log and
subregistry notes are in [`docs/mcp-registry.md`](docs/mcp-registry.md). The
registry feeds aggregators such as PulseMCP; Claude and ChatGPT directories do
not ingest it.

## Tool-surface eval (#33)

`scripts/eval-tool-surface.mjs` measures whether exposing the top ~40 endpoints
as concrete MCP tools beats the shipped 3 meta-tools (`meta3`), using a 100-task
set across hosted, native and connector catalog entries. `--provider mock` is
an offline deterministic self-test; `--provider openai|anthropic` uses
`OPENAI_API_KEY`/`ANTHROPIC_API_KEY` for owner-run vendor tool-search runs.
The concrete-tool variant is **not shipped** in this change — see
[docs/tool-surface-eval.md](docs/tool-surface-eval.md) for arms, heuristic,
required accuracy/token measurement and the decision rule.

```bash
node scripts/eval-tool-surface.mjs --self-test
```

## Generated docs

All are generated per request from the live merged registry and the configured
`server.public_origin`, so counts never drift:

- `GET /SKILL.md` — compact (≤ ~4 KB) Agent Skill `openoid` with the merged
  counts, flow, MCP + curl examples and the key/BYOK rules (no per-provider
  table: discover by `provider` filter); install with
  `mkdir -p ~/.claude/skills/openoid && curl -fsS <origin>/SKILL.md -o ~/.claude/skills/openoid/SKILL.md`
- `GET /llms.txt` — short agent-facing overview with counts, keys and
  discover/inspect/run examples
- `GET /llms-full.txt` — `llms.txt` + `SKILL.md` + FAQ
- `GET /openapi.json` — OpenAPI 3.1.0 with every REST route, `/mcp` and
  `x-endpoint-count` (no multi-MB `x-endpoints` array; `/v1/discover` lists tools)
- `GET /.well-known/agent-skills/index.json` — Agent Skills index (`name`,
  `description`, `url`, `sha256` of `SKILL.md` from the same generated bytes)
- `GET /.well-known/api-catalog` — RFC 9727 linkset to `/openapi.json`,
  `/SKILL.md`, `/llms.txt` and `<origin>/mcp`

## Demand instrumentation and funnel queries

The gateway emits stable structured events on the existing `RUST_LOG=info`
tracing pipeline (no new log sink). The MCP spec mandates `MCP-Protocol-Version`,
not a `User-Agent`, so the only client identity is
`initialize.params.clientInfo.{name,version}`; the middleware reads it from
`POST /mcp` without changing the forwarded request or response.

Events and fields:

- `mcp_initialize` — `client_name`, `client_version`, `user_agent`, `crawler`,
  `crawler_source`, `client_ip`, `path` (`/mcp`).
- `crawler_hit` — `bot` (`GPTBot`, `OAI-SearchBot`, `ChatGPT-User`,
  `ClaudeBot`, `Claude-SearchBot`, `Claude-User`, `PerplexityBot`,
  `Perplexity-User`), `source` (`ua` or `ip`), `method`, `path`,
  `client_ip`, `user_agent` on non-`/health` public requests.
- `inference_fetch` — `fetch_kind` (`docs` or `mcp_initialize`), `path`
  (`/SKILL.md`, `/llms.txt`, `/llms-full.txt`, `/openapi.json`,
  `/.well-known/*` or `/mcp`), plus `client_name`/`client_version` when known.
- `discover` — `source` (`rest` or `mcp`), `query`, `provider`,
  `category`, `tag`, `count`, `endpoint_ids` (JSON array).
- `inspect` — `source`, `endpoint`, `found`.
- `run` — `source`, `endpoint`, `provider`, `anonymous` (bool, true without
  an account), `outcome` (`ok`, `error` or `replay`), `error_code`; request
  input is never logged.

Crawler hits are classified by case-insensitive UA patterns **or** the published
crawler IP JSON lists (verified 2026-12): OpenAI
`https://openai.com/{gptbot,searchbot,chatgpt-user}.json`, Anthropic
`https://claude.com/crawling/bots.json` (shared by the three Claude bots) and
Perplexity `https://www.perplexity.ai/{perplexitybot,perplexity-user}.json`.
The lists are cached in memory, refreshed by `[instrumentation]` config, and
fail open to the previous prefixes or UA-only classification; refresh failures
never affect requests. Client IPs use the same trusted-proxy policy as the rate
limiter (`limits.rs::client_ip`): forwarded headers are trusted only from a
loopback/private peer.

```toml
[instrumentation]
crawler_ip_refresh = "6h"
crawler_ip_lists = [
  { name = "GPTBot", url = "https://openai.com/gptbot.json" },
  { name = "OAI-SearchBot", url = "https://openai.com/searchbot.json" },
  { name = "ChatGPT-User", url = "https://openai.com/chatgpt-user.json" },
  { name = "ClaudeBot", url = "https://claude.com/crawling/bots.json" },
  { name = "Claude-SearchBot", url = "https://claude.com/crawling/bots.json" },
  { name = "Claude-User", url = "https://claude.com/crawling/bots.json" },
  { name = "PerplexityBot", url = "https://www.perplexity.ai/perplexitybot.json" },
  { name = "Perplexity-User", url = "https://www.perplexity.ai/perplexity-user.json" },
]
```

These are also the defaults in `src/config.rs` and `deploy/gateway.toml`; set
`crawler_ip_lists = []` to disable IP classification (UA-only). The container
logs are text with ANSI color codes, so strip ANSI before filtering (adjust the
container name from `docker compose -f deploy/docker-compose.yml ps -q gateway`):

```bash
# Snapshot a window (e.g. last 24h) into a clean log file.
docker logs --since 24h openoid-gateway-gateway-1 2>&1 \
  | sed -r 's/\x1B\[[0-9;]*[mK]//g' > /tmp/gateway.log

# Three-stage funnel counts: crawler hit -> inference-time fetch -> /v1/run.
for e in crawler_hit inference_fetch discover inspect run; do
  printf '%-16s %s\n' "$e" "$(grep -c "event=\"$e\"" /tmp/gateway.log)"
done

# Crawler hits by bot and classifier source (ua|ip).
grep 'event="crawler_hit"' /tmp/gateway.log \
  | grep -oE 'bot=[^ ]+ source=[^ ]+' | sort | uniq -c

# Inference-time fetches by kind and path.
grep 'event="inference_fetch"' /tmp/gateway.log \
  | grep -oE 'fetch_kind=[^ ]+.*path=[^ ]+' | sort | uniq -c

# MCP client identities seen at initialize.
grep 'event="mcp_initialize"' /tmp/gateway.log \
  | grep -oE 'client_name=.* client_version=[^ ]+' | sort | uniq -c

# Runs by provider, anonymous flag, outcome and error code.
grep 'event="run"' /tmp/gateway.log \
  | grep -oE 'provider=[^ ]+ anonymous=[^ ]+ outcome=[^ ]+ error_code=[^ ]*' | sort | uniq -c

# "Discovered but never ran": endpoint ids from discover minus run endpoints.
grep 'event="discover"' /tmp/gateway.log \
  | sed -n 's/.*endpoint_ids=\[\(.*\)\]/\1/p' \
  | tr ',' '\n' | tr -d '" ' | sed '/^$/d' | sort -u > /tmp/discovered.txt
grep 'event="run"' /tmp/gateway.log \
  | grep -oE 'endpoint=[^ ]+' | cut -d= -f2- | sort -u > /tmp/ran.txt
comm -23 /tmp/discovered.txt /tmp/ran.txt > /tmp/discovered-never-ran.txt
wc -l /tmp/discovered.txt /tmp/ran.txt /tmp/discovered-never-ran.txt

# Same discovered set via jq (endpoint_ids is a JSON array field).
grep 'event="discover"' /tmp/gateway.log \
  | sed -n 's/.*endpoint_ids=\(\[.*\]\)/\1/p' | jq -r '.[]' | sort -u
```

The prompt battery (30 prompts x >=10 runs x 2 models, binary judge,
tool-enabled/tool-disabled arms) and citation-to-invocation study methodology
live in [`docs/prompt-battery.md`](docs/prompt-battery.md). They were **not
executed in issue #32**: they need paid model API credentials and are an owner
action; no baseline numbers are committed.

## Observability and alerting

`GET /metrics` serves Prometheus text exposition (`text/plain; version=0.0.4`)
from a **separate private listener** configured by `[metrics] bind` in
`gateway.toml` (default `127.0.0.1:9090`; an empty `bind` disables it). It is
not part of the public `app()` router, has no Traefik route, and is never
reachable via `gateway.openoid.dev` or the tailnet host. In production the
container listens on `0.0.0.0:9090` and compose publishes it on host loopback
only as `127.0.0.1:9091:9090`:

```bash
# Host (production compose): scrape the loopback-published port
curl -s http://127.0.0.1:9091/metrics
# Local cargo run with the default config:
curl -s http://127.0.0.1:9090/metrics
```

Metric names, labels and meaning:

| metric | labels | type | meaning |
| --- | --- | --- | --- |
| `openoid_gateway_http_requests_total` | `route`, `status` | counter | Public HTTP requests by bounded route (`/v1/discover`, `/v1/inspect`, `/v1/run`, `/mcp`, `/health`, `/registry.json`, `/SKILL.md`, `/llms.txt`, `/openapi.json`, `/.well-known/*`; unknown paths use `__other__`; raw endpoint ids never appear) and status code |
| `openoid_gateway_tool_calls_total` | `provider`, `endpoint`, `outcome` | counter | Endpoint executions from REST `/v1/run` and MCP `run_read`/`run_write` (shared `execute_run` path); `outcome` is `ok` or the gateway error code (`invalid_input`, `unauthorized`, `upstream_error`, `upstream_timeout`, `upstream_unavailable`, connector codes, ...) |
| `openoid_gateway_upstream_requests_total` | `kind`, `target`, `outcome` | counter | Outbound execution attempts: `kind="backend"` targets a backend name from `servers.json`; `kind="connector"` targets a provider id |
| `openoid_gateway_upstream_request_duration_seconds` | `kind`, `target` (+ `le`) | histogram | Outbound backend/connector execution duration with Prometheus buckets (`_bucket`, `_sum`, `_count`) |
| `openoid_gateway_breaker_state` | `kind`, `name` | gauge | Circuit breaker state (`0` closed, `1` half-open, `2` open). Backend breakers are read live from `Upstream`; connector provider breakers are read live from `Connector` per-provider state |
| `openoid_gateway_registry_endpoints` | — | gauge | Current merged registry endpoint count (updated at boot and on catalog refresh) |
| `openoid_gateway_registry_providers` | — | gauge | Current merged registry provider count (updated at boot and on catalog refresh) |
| `openoid_gateway_catalog_refresh_failures_total` | — | counter | Failed control-plane `GET /internal/catalog` refreshes (including initial fetch failure) |
| `openoid_gateway_catalog_last_success_timestamp_seconds` | — | gauge | Unix timestamp of the last successful catalog refresh (`0` if never succeeded; age = `time() - metric`) |

**Cardinality budget:** the live catalog has ~4,388 endpoints across ~151
providers, so the `endpoint` label of `tool_calls_total` is capped at **256
distinct endpoint ids** per process. Once 256 ids have been seen, new ids are
bucketed under `endpoint="__other__"` (the `provider` label is always kept, and
unknown endpoint lookups use `provider="__unknown__"` and
`endpoint="__other__"`). HTTP `route` labels use the fixed normalised set above
with `__other__` for anything else, so arbitrary paths and endpoint ids cannot
create unbounded series. `kind` is only `backend` or `connector`; connector
`target` is bounded by catalog provider ids; `outcome` is `ok` or a gateway
error code. Logs remain text `tracing` filtered by `RUST_LOG`; a JSON log
output mode is not implemented.

Alert ideas (Prometheus/Alertmanager):

- **Backend down:** `GET /health` shows `backends.down > 0` (also logged as
  `backend health changed up=false`); scrape `openoid_gateway_breaker_state`
  for a per-backend view.
- **Breaker open:** `openoid_gateway_breaker_state == 2` for a backend or connector provider sustained for > 1 minute.
- **5xx rate:** rate of `openoid_gateway_http_requests_total{status=~"5.."}`
  divided by all requests > threshold for 5 minutes, or a spike in
  `openoid_gateway_upstream_requests_total{outcome=~"upstream_.*|timeout"}`.
- **Catalog refresh failures / stale snapshot:**
  `increase(openoid_gateway_catalog_refresh_failures_total[10m]) > 0` or
  `time() - openoid_gateway_catalog_last_success_timestamp_seconds > 120`
  (also alert when it is `0` after boot).
- **Connector saturation:** spike in
  `openoid_gateway_http_requests_total{route="/v1/run",status="503"}` or
  `openoid_gateway_tool_calls_total{outcome="upstream_unavailable"}` or
  `openoid_gateway_breaker_state{kind="connector",name="<provider>"} == 2`; the
  per-provider connector cap/breaker is enforced in `connector.rs`.

## CI, deploy and the tailnet

CI and deploy run on the self-hosted runner `phalanx-EduardoNeville-openoid-gateway`
(`[self-hosted, linux, x64, phalanx]`); the live smoke runs on GitHub-hosted
`ubuntu-latest`.

- `.github/workflows/ci.yml` (push + pull request): `cargo fmt --check`,
  `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked`
  inside the `rust:1-slim` container with the `openoid-cargo-registry` and
  `openoid-cargo-target` volumes mounted; then validates the compose file with
  `docker compose -f deploy/docker-compose.yml config -q`. It does **not** build
  the service images (the deploy workflow does). No live smoke calls: the
  servers proxy real upstreams.
- `.github/workflows/deploy.yml` (push to `main` or `workflow_dispatch`): builds
  both images **locally** on the phalanx runner with `docker build` (no GHCR
  push/pull; the runner's egress cannot reach registries), tagged
  `ghcr.io/eduardoneville/openoid-gateway:sha-<commit>` and
  `ghcr.io/eduardoneville/openoid-servers:sha-<commit>`; records the tag the
  running gateway container uses via `docker inspect`; runs
  `OPENOID_GW_TAG=sha-<commit> docker compose -f deploy/docker-compose.yml up -d
  --wait --wait-timeout 180`; and loops on `http://127.0.0.1:8892/health` (30
  attempts, 2 s apart). If the swap or health check fails, it redeploys the
  recorded previous local tag and fails the job. After the new stack is healthy,
  `scripts/prune-local-images.sh` keeps the current tag (`OPENOID_GW_TAG`), the
  recorded previous rollback tag, and the newest **N=5** `sha-*` tags per repo;
  it removes older `openoid-gateway`/`openoid-servers` `sha-*` tags only (never
  `:latest`, `:manual`, or other repos such as Node's `openoid` images), runs
  `docker image prune -f` for dangling images, and bounds build cache with
  `docker builder prune -f --filter until=168h` (7 days). The step is best
  effort (`continue-on-error`) and never runs before the rollback window.
- **Retention on the live host**: as measured on 2026-12-16 the host holds ~48
  Openoid image tags (~17 GB images + ~17 GB build cache). This PR does not
  prune the live host; the next successful deploy bounds it automatically, or
  the owner can run the script manually (dry-run first):
  ```bash
  OPENOID_GW_TAG=sha-<current> PREVIOUS_TAG=sha-<previous> bash scripts/prune-local-images.sh --dry-run
  # inspect the removals, then run without --dry-run
  ```
  Expected cap after the first prune: N=5 + current + previous per repo (<= 7
  tags per repo), zero dangling images, build cache older than 168h removed.
  Post-cleanup disk usage on the host is pending.
- Tailnet: `https://phalanx.tail281a7a.ts.net:8892/` (tailnet only, valid TLS).
  Set up once with `sudo tailscale serve --bg --https=8892 http://127.0.0.1:8892`.

### Live smoke

`.github/workflows/live-smoke.yml` runs daily at 06:17 UTC and on
`workflow_dispatch`; it never runs on `push`/`pull_request`, so it cannot block
PR CI. It is `contents: read`, uses no secrets and only free/keyless endpoints,
and runs on GitHub-hosted `ubuntu-latest` (curl + python3 only; no deploy-host
docker or registry access). It is separate from the hermetic `gateway/tests`
suite, which makes no live calls.

```bash
gh workflow run live-smoke.yml
# optionally point at another gateway URL (default https://gateway.openoid.dev)
gh workflow run live-smoke.yml -f base_url=https://phalanx.tail281a7a.ts.net:8892
```

For the scheduled run, set the repository variable `LIVE_SMOKE_BASE_URL` to
override the default URL. Checks performed by `scripts/live-smoke.sh`:

1. `GET /health`: `ok` is true, `backends.down == 0`, `endpoints > 0`.
2. Hosted free run: `POST /v1/run` `nasdaq--get_stock_quote` with
   `{"symbol":"AAPL"}`.
3. Native free run: `POST /v1/run` `compute--uuid` with `{}`.
4. Free connector run: `POST /v1/run` `defillama--hacks` with `{}`.
5. MCP `initialize` at `/mcp` (`serverInfo.name == "openoid-gateway"` and a
   `protocolVersion`) plus a free `tools/call` `discover` (`query: "weather"`)
   asserting content and structured content exist (no claim).

Each check prints its result; on failure the script prints the HTTP status and
response body, emits a `::error::` annotation and exits non-zero. The failed
GitHub Actions run is the alert.

### Going public

The gateway service already carries the Traefik labels for
`gateway.openoid.dev` on `proxy-net` (and `[mcp]
public_hosts` in `deploy/gateway.toml` lists that hostname and the tailnet
host `phalanx.tail281a7a.ts.net`). The `cloudflared`
tunnel is dashboard-managed (`deepblue-tunnel`,
`01627bec-9f81-4672-9452-5e748bbdd4c2`), so the public hostname is added in
the Cloudflare dashboard, not by editing a local config:

1. Cloudflare dashboard -> Zero Trust -> Networks -> Tunnels -> `deepblue-tunnel`
   -> Public Hostname -> Add a public hostname:
   - Subdomain: `gateway` (domain `openoid.dev`)
   - Service: `http://traefik:80`
2. Create the DNS record for the tunnel:

   ```bash
   cloudflared tunnel route dns 01627bec-9f81-4672-9452-5e748bbdd4c2 gateway.openoid.dev
   ```

3. Verify:

   ```bash
   curl -fsS https://gateway.openoid.dev/health
   curl -fsS https://gateway.openoid.dev/SKILL.md | head
   ```

## Secrets

Target least-privilege split (two host files, never baked into images):

| file | mode/owner | read by | contents |
|---|---|---|---|
| `/home/eduardoneville/.config/openoid-shared/env` | `0640 eduardoneville:docker` | Node and gateway (`env_file:`) | `OPENOID_INTERNAL_TOKEN`, plus connector provider credential vars the gateway legitimately needs (catalog `auth.env`, e.g. `ACME_API_KEY`); **no `OPENOID_SECRET`** |
| `/home/eduardoneville/.config/openoid-secret/env` | `0640 eduardoneville:docker` (`0750` dir) | Node only | `OPENOID_SECRET` (BYOK AES-256-GCM sealing key; do not rotate — existing sealed provider keys must stay readable) |

Current host state (owner action, tracked as openoid lane item 3 + ROADMAP item
6): the shared file still holds `OPENOID_SECRET`, so the gateway container
temporarily receives it. Repo-side work here only documents the split and adds
the compose note. The operator/owner must do the host move (never print secret
values; never commit env files):

1. Create the Node-only file with the **same** `OPENOID_SECRET` value
   (`install -d -m 0750 -o eduardoneville -g docker
   /home/eduardoneville/.config/openoid-secret`, write the file with mode
   `0640 eduardoneville:docker`) and add it as a second `env_file:` on the
   `openoid` service only in the openoid repo compose.
2. Remove the `OPENOID_SECRET` line from
   `/home/eduardoneville/.config/openoid-shared/env` (keep
   `OPENOID_INTERNAL_TOKEN` and gateway provider credentials).
3. Recreate both containers (`docker compose -f deploy/docker-compose.yml up
   -d --force-recreate --wait`) and verify without printing values:
   `docker exec openoid-gateway-gateway-1 env | grep -c '^OPENOID_SECRET='`
   must print `0`; `docker exec openoid env | grep -q '^OPENOID_SECRET='`
   must succeed; `curl -fsS http://127.0.0.1:8892/health` must answer `ok`,
   catalog refresh must still succeed, and `/v1/run` must still audit through
   Node.

- `OPENOID_INTERNAL_TOKEN` (required for control-plane calls): read from the
  container env, which compose attaches from the shared file
  `/home/eduardoneville/.config/openoid-shared/env`. Empty/unset -> control
  calls fail fast and `/v1/run` answers 503.
- Provider credentials for connector endpoints: env var named by the catalog
  `auth.env` (e.g. `ACME_API_KEY`, also in the shared env file), or BYOK stored
  per account at `POST https://openoid.dev/v1/provider-keys`.
  The executor redacts secrets from URLs and error details.
- `weather-underground` takes an optional `WU_API_KEY` (falls back to a rotated
  public page key when unset; a rejected key is non-fatal). Pass it through the
  host environment when starting compose; never bake secrets into the image.

## Licence

MIT — see `LICENSE`. The server code has no dependencies: Node built-ins only.
