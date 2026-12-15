# openoid-gateway

The hosted Openoid gateway: **one MCP + REST front door** in front of the 14
free stand-in servers in `servers/`.

State: **M1** — the 122-endpoint registry is generated from the 14 servers, and
the Rust crate in `gateway/` serves the REST API, the stateless MCP Streamable
HTTP endpoint at `/mcp` (three tools: `discover`, `inspect`, `run`) and the
generated docs (`/SKILL.md`, `/llms.txt`, `/llms-full.txt`, `/openapi.json`).
Everything is keyless and stateless: no accounts, no keys, no run log, no MCP
sessions. Both images are built and deployed together: 15 containers, only the
gateway published on `127.0.0.1:8892` and `proxy-net`.

## Layout

| path | role |
| `servers/<name>` | git submodules: the 14 free servers (Node 22, built-ins only, no deps) |
| `scripts/build-registry.mjs` | generates `registry/registry.json` (122 endpoints) and `deploy/servers.json` from the 14 handlers |
| `registry/registry.json` | static catalog: 14 providers, 122 endpoints with canonical ids and input schemas |
| `gateway/` | the Rust crate: `axum` + `rmcp` + `reqwest`, the single MCP server and REST router |
| `deploy/Dockerfile.servers` | one image `ghcr.io/eduardoneville/openoid-servers` for all 14 |
| `deploy/Dockerfile.gateway` | the gateway image: multi-stage `rust:1-slim` build, `debian:trixie-slim` runtime, CA certs copied from the builder, non-root uid 10001, `--healthcheck` |
| `deploy/gateway.toml` | the production config baked into the image at `/etc/openoid/gateway.toml` (keys match `gateway/src/config.rs`) |
| `deploy/servers.json` | backend name -> `http://<compose-service>:8080`, generated with the registry |
| `deploy/docker-compose.yml` | 15 services: 14 backends on the private `openoid-gw-net` (192m/0.5 cpu each) plus `gateway` on `openoid-gw-net` + `proxy-net` (256m/1.0 cpu, `127.0.0.1:8892:8892`, Traefik labels for `gateway.openoid.eduardoneville.com`) |

The 14 servers (122 endpoints): aaa-gas-prices 13, artificial-analysis 9,
carfax 11, edmunds 3, finviz 5, idealist 9, iqair 4, nasdaq 20, secform4 11,
the-companies-api 6, weather-underground 10, web3.career 9, yahoo-finance 6,
ycombinator 6. Provider id `yahoo-finance-free` for the `yahoo-finance` service;
`web3-career` is the DNS-safe service name for `servers/web3.career`.

## Run the servers (M0)

```bash
git submodule update --init --recursive
docker build -f deploy/Dockerfile.servers -t ghcr.io/eduardoneville/openoid-servers:manual .
OPENOID_GW_TAG=manual docker compose -f deploy/docker-compose.yml up -d --wait --wait-timeout 120
docker ps --filter label=com.docker.compose.project=openoid-gateway   # want 14 backends (healthy)
docker run --rm --network openoid-gw-net alpine:3.21 \
  wget -qO- http://nasdaq:8080/health                                 # from a peer container
OPENOID_GW_TAG=manual docker compose -f deploy/docker-compose.yml down
```

Each server exposes `GET /health`, `GET /openapi.json` and
`POST /v1/run {"endpoint":"<id>","input":{...}}` inside the network; nothing is
published to the host. Only the gateway joins `proxy-net`.

## Build and run the stack (gateway + 14 servers)

Both images share the `OPENOID_GW_TAG` tag variable, so one deploy switches
everything:

```bash
git submodule update --init --recursive
docker build -f deploy/Dockerfile.servers -t ghcr.io/eduardoneville/openoid-servers:manual .
docker build -f deploy/Dockerfile.gateway -t ghcr.io/eduardoneville/openoid-gateway:manual .
OPENOID_GW_TAG=manual docker compose -f deploy/docker-compose.yml up -d --wait --wait-timeout 180
docker ps --filter label=com.docker.compose.project=openoid-gateway   # want 15 (healthy)
curl -s http://127.0.0.1:8892/health                                  # 122 endpoints, 14 backends up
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
# config ok: 122 endpoints, 14 providers, 14 backends
```

The gateway has no `depends_on`: a backend that is down or still starting is
a 503 `upstream_unavailable` on `/v1/run`, not a failed gateway start. It
publishes only `127.0.0.1:8892` on the host (host curl / `tailscale serve`);
Traefik routes `gateway.openoid.eduardoneville.com` over `proxy-net`.

## Run the gateway locally

```bash
cd gateway
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --release
```

Point a config file at the repo's registry and servers files, then start it:

```toml
# /tmp/gateway.toml — omitted sections keep the defaults in src/config.rs
[server]
bind = "127.0.0.1:8892"
public_origin = "https://gateway.openoid.eduardoneville.com"

[registry]
path = "/path/to/openoid-gateway/registry/registry.json"
servers = "/path/to/openoid-gateway/deploy/servers.json"

[mcp]
public_hosts = ["gateway.openoid.eduardoneville.com"]
```

```bash
./target/release/openoid-gateway --config /tmp/gateway.toml --check   # validate config + registry
./target/release/openoid-gateway --config /tmp/gateway.toml           # serve
./target/release/openoid-gateway --config /tmp/gateway.toml --healthcheck
curl -s http://127.0.0.1:8892/health
```

`--config` also reads `OPENOID_GW_CONFIG` and defaults to
`/etc/openoid/gateway.toml`. Without live backends, `/v1/run` answers 503
`upstream_unavailable`; `/v1/discover`, `/v1/inspect`, `/public/v1/*`, `/mcp`
and the generated docs work from the registry alone.

### REST

All routes are keyless JSON with `cache-control: no-store`; every endpoint id
accepts the canonical form (`nasdaq--get_stock_quote`) or the original repo id
as an alias.

```bash
curl -s -X POST http://127.0.0.1:8892/v1/discover \
  -H 'content-type: application/json' -d '{"query":"stock quote","provider":"nasdaq"}'
curl -s -X POST http://127.0.0.1:8892/v1/inspect \
  -H 'content-type: application/json' -d '{"endpoint":"nasdaq--get_stock_quote"}'
curl -s -X POST http://127.0.0.1:8892/v1/run \
  -H 'content-type: application/json' \
  -d '{"endpoint":"nasdaq--get_stock_quote","input":{"symbol":"AAPL"}}'
```

Also: `GET /health`, `GET /public/v1/stats`, `GET /public/v1/endpoints`,
`GET /public/v1/endpoints/{id}`, `GET /public/v1/providers`,
`GET /public/v1/categories`.

## MCP (Streamable HTTP)

`POST /mcp` is a stateless MCP Streamable HTTP endpoint (no `Mcp-Session-Id`;
`GET`/`DELETE` return 405). It exposes exactly three tools:

- `discover {query, limit?: 1..50 (default 10), provider?}` — same payload as `/v1/discover`
- `inspect {endpoint}` — same payload as `/v1/inspect`, with the authoritative `input_schema`
- `run {endpoint, input?}` — same envelope as `/v1/run`

Tool failures (validation 400, upstream 422/429/502/503/504) come back as a tool
result with `isError: true` and the REST error JSON as text; unknown tools are
JSON-RPC `-32602`. There is no `runs` tool: the gateway keeps no run history.

The `Host` header must be in `[mcp] public_hosts` or `localhost`, `127.0.0.1`,
`::1` (anything else is 403); `deploy/gateway.toml` allows both
`gateway.openoid.eduardoneville.com` and the tailnet host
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
claude mcp add --transport http openoid https://gateway.openoid.eduardoneville.com/mcp
```

Or in a project `.mcp.json` (or `.claude.json`):

```json
{ "mcpServers": { "openoid": { "type": "http", "url": "https://gateway.openoid.eduardoneville.com/mcp" } } }
```

## Generated docs

All are generated per request from the live registry and the configured
`server.public_origin`, so counts and provider tables never drift:

- `GET /SKILL.md` — Agent Skill `openoid`; install with
  `mkdir -p ~/.claude/skills/openoid && curl -fsS <origin>/SKILL.md -o ~/.claude/skills/openoid/SKILL.md`
- `GET /llms.txt` — short agent-facing overview with discover/inspect/run examples
- `GET /llms-full.txt` — `llms.txt` + `SKILL.md` + FAQ
- `GET /openapi.json` — OpenAPI 3.1.0 with every REST route, `/mcp`, and all 122
  endpoints under `x-endpoints`
- `GET /.well-known/agent-skills/index.json` — Agent Skills index (`name`,
  `description`, `url`, `sha256` of `SKILL.md` from the same generated bytes)
- `GET /.well-known/api-catalog` — RFC 9727 linkset to `/openapi.json`,
  `/SKILL.md`, `/llms.txt` and `<origin>/mcp`

## CI, deploy and the tailnet

Both workflows run on the self-hosted runner `phalanx-EduardoNeville-openoid-gateway`
(`[self-hosted, linux, x64, phalanx]`).

- `.github/workflows/ci.yml` (push + pull request): `cargo fmt --check`,
  `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked`
  inside the `rust:1-slim` container with the `openoid-cargo-registry` volume
  cached; builds `openoid-servers:ci` and `openoid-gateway:ci` from both
  Dockerfiles (submodules initialised) and runs `docker compose -f
  deploy/docker-compose.yml config -q`. No live smoke calls: the servers proxy
  real upstreams.
- `.github/workflows/deploy.yml` (push to `main` or `workflow_dispatch`): builds
  and pushes `ghcr.io/eduardoneville/openoid-gateway` and
  `ghcr.io/eduardoneville/openoid-servers` tagged `latest` and `sha-<commit>`,
  then the same runner pulls both `sha-<commit>` images, runs
  `OPENOID_GW_TAG=sha-<commit> docker compose -f deploy/docker-compose.yml up -d
  --wait --wait-timeout 180`, and loops on `http://127.0.0.1:8892/health`. If
  the swap or the health check fails, it redeploys the tag that was running
  before the swap and fails the job.
- Tailnet: `https://phalanx.tail281a7a.ts.net:8892/` (tailnet only, valid TLS).
  Set up once with `sudo tailscale serve --bg --https=8892 http://127.0.0.1:8892`.

### Going public

The gateway service already carries the Traefik labels for
`gateway.openoid.eduardoneville.com` on `proxy-net` (and `[mcp]
public_hosts` in `deploy/gateway.toml` lists that hostname and the tailnet
host `phalanx.tail281a7a.ts.net`). The `cloudflared`
tunnel is dashboard-managed (`deepblue-tunnel`,
`01627bec-9f81-4672-9452-5e748bbdd4c2`), so the public hostname is added in
the Cloudflare dashboard, not by editing a local config:

1. Cloudflare dashboard -> Zero Trust -> Networks -> Tunnels -> `deepblue-tunnel`
   -> Public Hostname -> Add a public hostname:
   - Subdomain: `gateway` (domain `openoid.eduardoneville.com`)
   - Service: `http://traefik:80`
2. Create the DNS record for the tunnel:

   ```bash
   cloudflared tunnel route dns 01627bec-9f81-4672-9452-5e748bbdd4c2 gateway.openoid.eduardoneville.com
   ```

3. Verify:

   ```bash
   curl -fsS https://gateway.openoid.eduardoneville.com/health
   curl -fsS https://gateway.openoid.eduardoneville.com/SKILL.md | head
   ```

## Secrets

Only `weather-underground` takes one: `WU_API_KEY` (optional — the server falls
back to a rotated public page key when unset, and a rejected key is non-fatal).
Pass it through the host environment when starting compose; never bake it into
the image.

## Licence

MIT — see `LICENSE`. The server code has no dependencies: Node built-ins only.
