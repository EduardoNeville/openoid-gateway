# openoid-gateway

The hosted Openoid gateway: **one MCP + REST front door** in front of the 14
free stand-in servers in `servers/`.

State: **M0** — the 14 servers are containerised here as one shared image and
one private compose network. The Rust router (the single MCP server, REST
`/v1/discover|inspect|run`, `/SKILL.md`, `/llms.txt`) lands in M1 and joins the
same compose project as the `gateway` service.

## Layout

| path | role |
| `servers/<name>` | git submodules: the 14 free servers (Node 22, built-ins only, no deps) |
| `deploy/Dockerfile.servers` | one image `ghcr.io/eduardoneville/openoid-servers` for all 14 |
| `deploy/docker-compose.yml` | 14 services on the private `openoid-gw-net`, 192m/0.5 cpu each, healthchecks, no published ports |
| `gateway/` | (M1) the Rust crate: `axum` + `rmcp` + `reqwest`, the single MCP server and REST router |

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
docker ps --filter label=com.docker.compose.project=openoid-gateway   # want 14 (healthy)
docker run --rm --network openoid-gw-net alpine:3.21 \
  wget -qO- http://nasdaq:8080/health                                 # from a peer container
OPENOID_GW_TAG=manual docker compose -f deploy/docker-compose.yml down
```

Each server exposes `GET /health`, `GET /openapi.json` and
`POST /v1/run {"endpoint":"<id>","input":{...}}` inside the network; nothing is
published to the host. The gateway will be the only member on `proxy-net`.

## Secrets

Only `weather-underground` takes one: `WU_API_KEY` (optional — the server falls
back to a rotated public page key when unset, and a rejected key is non-fatal).
Pass it through the host environment when starting compose; never bake it into
the image.

## Licence

MIT — see `LICENSE`. The server code has no dependencies: Node built-ins only.
