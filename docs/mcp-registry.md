# Official MCP Registry: `server.json`, publication and aggregator pickup

Issue: [#29](https://github.com/EduardoNeville/openoid-gateway/issues/29).

The official MCP Registry (`https://registry.modelcontextprotocol.io`) is free
and unreviewed. It hosts metadata, not packages or code. Downstream aggregators
(for example PulseMCP) scrape its read-only REST API, typically hourly. The
registry is in preview: breaking changes or data resets are possible, and
published version metadata is immutable.

**Publication, DNS changes and the 30-day aggregator watch are owner actions.**
Nothing in this repository runs `mcp-publisher`, edits DNS or registers anything
externally. The entry below is prepared in-repo and is **not yet published** as
of the commit that added this document.

## Entry prepared in-repo

`server.json` at the repository root is the official MCP Registry metadata for
the gateway:

- `name`: `dev.openoid/gateway` (reverse-DNS namespace for `openoid.dev`)
- `version`: `0.1.0` (matches `gateway/Cargo.toml`)
- `description`: 82 characters (the registry limit is 100)
- `remotes`: `streamable-http` at `https://gateway.openoid.dev/mcp`
- `$schema`: `https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json`
- `repository` and `websiteUrl`: source and project links

The gateway is remote-only, so there is no `packages` entry. The public remote
URL must stay reachable, but the registry verifies namespace ownership, not the
remote URL. Existing listings do not reserve a remote URL.

## Namespace and DNS proof

`dev.openoid/gateway` uses domain-based authentication: the namespace must be
the reverse-DNS form of a domain the publisher controls. For `openoid.dev` that
is `dev.openoid`.

Ownership is proved with an Ed25519 TXT record on the **apex** of
`openoid.dev`:

```text
openoid.dev. IN TXT "v=MCPv1; k=ed25519; p=<base64 public key>"
```

- The record must be at `openoid.dev`, **not** at a selector such as
  `_mcp-auth.openoid.dev` or `_mcp-registry.openoid.dev`. The registry follows
  SPF-style apex placement and will not find selector records.
- Add and remove the record from the DNS provider's control panel as a manual
  owner action. Do not put DNS changes or private keys in repository automation,
  CI or committed files.
- Keep the private key outside the repository with `0600` permissions. Never
  paste it into an issue, PR or shell history.
- Rotate by publishing the new TXT record, verifying it, then removing the old
  one. A stale record can make verification fail; the registry tries all valid
  published MCP keys.

## Owner runbook: publish

Run these steps from the repository root on the owner's machine. Prerequisites:
OpenSSL 3 (Ed25519 is unsupported by macOS's default LibreSSL), `curl`, `dig`,
and a publicly reachable gateway (`curl -fsS https://gateway.openoid.dev/health`).

### 1. Preflight and install `mcp-publisher`

Confirm the public gateway and `/mcp` are live (see the MCP section of
`README.md` for an initialize request). Then install the official publisher
binary:

```bash
curl -L "https://github.com/modelcontextprotocol/registry/releases/latest/download/mcp-publisher_$(uname -s | tr '[:upper:]' '[:lower:]')_$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/').tar.gz" \
  | tar xz mcp-publisher && sudo mv mcp-publisher /usr/local/bin/
mcp-publisher --help
```

### 2. Validate `server.json`

```bash
cd /path/to/openoid-gateway
mcp-publisher validate server.json
```

Expected: `✅ server.json is valid`. Fix any schema or description error before
continuing.

### 3. Generate the key pair and apex TXT record

Choose a directory outside the repository (for example
`~/mcp-registry-keys/openoid.dev`) and keep it private:

```bash
KEY_DIR="${HOME}/mcp-registry-keys/openoid.dev"
mkdir -p "$KEY_DIR" && chmod 700 "$KEY_DIR"
cd "$KEY_DIR"

openssl genpkey -algorithm Ed25519 -out key.pem
chmod 600 key.pem

PUBLIC_KEY="$(openssl pkey -in key.pem -pubout -outform DER | tail -c 32 | base64)"
echo "openoid.dev. IN TXT \"v=MCPv1; k=ed25519; p=${PUBLIC_KEY}\""

PRIVATE_KEY="$(openssl pkey -in key.pem -noout -text | grep -A3 "priv:" | tail -n +2 | tr -d ' :\n')"
printf '%s' "$PRIVATE_KEY" > key.hex && chmod 600 key.hex
```

Add the printed TXT record at the apex of `openoid.dev` in the DNS provider's
control panel. Wait for propagation, then verify what the registry will see:

```bash
dig TXT openoid.dev +short
# expect: "v=MCPv1; k=ed25519; p=..."
```

### 4. Log in with DNS proof and publish

```bash
cd /path/to/openoid-gateway
mcp-publisher login dns --domain openoid.dev --private-key-file "$KEY_DIR/key.hex"
mcp-publisher publish server.json
mcp-publisher logout
```

`--private-key-file` keeps the key out of process arguments (the CLI also
accepts `--private-key` or `MCP_PRIVATE_KEY`; use whichever the installed
`mcp-publisher login --help` documents). `publish` reads the registry URL from
the login token and prints the published name and version.

Do not commit `key.pem` or `key.hex`. They are owner-held secrets.

### 5. Verify the registry API and record the entry in issue #29

```bash
curl -fsS "https://registry.modelcontextprotocol.io/v0.1/servers?search=openoid&version=latest" \
  | python3 -m json.tool
curl -fsS "https://registry.modelcontextprotocol.io/v0.1/servers/dev.openoid%2Fgateway/versions/0.1.0" \
  | python3 -m json.tool
```

Expect `servers[].server.name == "dev.openoid/gateway"` and `version == "0.1.0"`,
with the `streamable-http` remote at `https://gateway.openoid.dev/mcp` and
`_meta["io.modelcontextprotocol.registry/official"].status == "active"`. The
v0.1 API has no separate opaque entry id: identify the entry by
`dev.openoid/gateway` + `0.1.0` (and its `publishedAt` timestamp). If a later
API revision adds an id field, record that too.

Post a comment on issue #29 with the entry details:

```text
Published: dev.openoid/gateway@0.1.0
Published at: <_meta.io.modelcontextprotocol.registry/official.publishedAt>
Status: active
Registry URL: https://registry.modelcontextprotocol.io/v0.1/servers/dev.openoid%2Fgateway/versions/0.1.0
Aggregator watch: started YYYY-MM-DD (30-day watch log below)
```

Keep issue #29 open until the 30-day watch log is complete.

### 6. Later versions and rollback

Published version metadata is immutable. To update the entry, bump the version
in both `server.json` and `gateway/Cargo.toml`, then repeat validation, login
and publish with a new unique version string. Never reuse a version.

To hide or unpublish a version (status change only; history is retained):

```bash
mcp-publisher status --status deleted --message "No longer maintained" \
  dev.openoid/gateway 0.1.0
```

## Aggregator pickup checklist

The official aggregators guide says downstream consumers scrape
`GET /v0.1/servers` (and `updated_since`) on a regular schedule, for example
hourly, and keep local copies. It does not publish a complete consumer list.
PulseMCP is a registry backer and auto-ingests the registry; Glama and other
marketplaces may ingest it or require a separate submission. Verify each one
rather than assuming pickup.

| Consumer | Expected pickup | How to verify | Watch outcome |
| - | - | - | - |
| Official MCP Registry API | Immediate after `mcp-publisher publish` | `GET /v0.1/servers?search=openoid` and `/versions/0.1.0` | Day 0: record status, `isLatest`, `publishedAt` in issue #29 |
| PulseMCP | Auto-ingests the official registry (issue #29; PulseMCP is a registry backer) | Search PulseMCP for `dev.openoid/gateway` / `openoid`; record listing URL or absence | Record first seen date/URL in watch log |
| Glama | Not confirmed in official docs; check for automatic pickup | Search `https://glama.ai/mcp/servers` for `openoid`; if absent after 7 days, evaluate Glama's manual submission flow as an owner action | Record first seen date/URL or manual-submission decision |
| Other aggregators | Docs describe generic registry API consumers; no official list | Search any marketplace the owner cares about; track only observed pickups | Record name, date and listing URL if found |

Pickup verification notes:

- Search by server name (`dev.openoid/gateway`), not just the remote URL; the
  registry warns that multiple server names can share a URL.
- Aggregators may lag by hours or days, and the preview registry can reset data.
- A missing listing is not a publication failure; re-check the registry API
  first, then the aggregator's own submission process if desired.

## 30-day watch log template

Copy this table into issue #29 (or the owner's tracking note) after publishing.
Use `found: <url>`, `absent`, or `n/a` in the aggregator columns; check daily
for the first week and at least at the listed checkpoints thereafter.

```markdown
### 30-day watch log: dev.openoid/gateway@0.1.0

Published: YYYY-MM-DD
Registry entry: dev.openoid/gateway@0.1.0 (publishedAt: ...)
Owner: @...

| Day | Date (UTC) | Registry status / isLatest | PulseMCP | Glama | Other | Notes |
| --- | --- | --- | --- | --- | --- | --- |
| 0 | | | | | | |
| 1 | | | | | | |
| 2 | | | | | | |
| 3 | | | | | | |
| 4 | | | | | | |
| 5 | | | | | | |
| 6 | | | | | | |
| 7 | | | | | | |
| 8 | | | | | | |
| 9 | | | | | | |
| 10 | | | | | | |
| 11 | | | | | | |
| 12 | | | | | | |
| 13 | | | | | | |
| 14 | | | | | | |
| 15 | | | | | | |
| 16 | | | | | | |
| 17 | | | | | | |
| 18 | | | | | | |
| 19 | | | | | | |
| 20 | | | | | | |
| 21 | | | | | | |
| 22 | | | | | | |
| 23 | | | | | | |
| 24 | | | | | | |
| 25 | | | | | | |
| 26 | | | | | | |
| 27 | | | | | | |
| 28 | | | | | | |
| 29 | | | | | | |
| 30 | | | | | | |
```

Daily checks:

1. `curl -fsS "https://registry.modelcontextprotocol.io/v0.1/servers/dev.openoid%2Fgateway/versions/0.1.0"` — status still `active`, `isLatest` true, remote URL unchanged.
2. `curl -fsS https://gateway.openoid.dev/health` — public remote still healthy.
3. Search PulseMCP, Glama and any other tracked aggregator for `dev.openoid/gateway`; record first-seen URL.
4. Note any registry preview reset, aggregator takedown, or metadata drift; open a follow-up issue if action is needed.
5. At day 30, record the outcome in issue #29 and close it (or link follow-ups for missing aggregator listings).

## Claude and ChatGPT directories

The official MCP Registry feeds aggregators, not Claude's or ChatGPT's own
directories; Claude and ChatGPT do not ingest it (the official docs also say the
registry is not intended to be consumed directly by host applications).
Listing in the Claude connectors directory or ChatGPT apps directory is a
separate owner submission and is out of scope for issue #29.

## Subregistry investigation

**Finding:** official documentation describes a subregistry as an *aggregator*
that also implements the MCP Registry OpenAPI spec so host applications can
consume server metadata through a standardized interface. Subregistries can
inject custom metadata via `_meta` using a reverse-DNS key such as
`com.example.subregistry/custom`. A subregistry is therefore a consumer role
(an API a host can query), not a type of published registry entry.

There is no subregistry field or listing type in the `server.json` schema, and
nothing in the docs describes registering a subregistry in the official
registry. The registry API had no `openoid` entries when this document was
written (`GET /v0.1/servers?search=openoid` returned zero results), so there is
no evidence anyone occupies a subregistry "slot" for Openoid.

**Verify before building anything:**

1. Re-read the official aggregators and about pages and confirm subregistries
   are still described only as downstream API consumers.
2. Re-check the registry API for `openoid` / `dev.openoid` entries to confirm
   nothing has appeared and no reservation mechanism exists.
3. Confirm concrete host/client demand: which MCP host apps consume the MCP
   Registry OpenAPI spec directly, and which need Openoid-provided `_meta`
   (ratings, scan results, etc.) rather than reading the official registry or a
   marketplace?
4. Only if that demand is real, implement a separate feature exposing the MCP
   Registry OpenAPI endpoints (for example `/v0.1/servers` and version routes)
   as a consumer-facing metadata API. Do not add a "subregistry" entry to
   `server.json` and do not publish one to the official registry; no such
   mechanism was found.

## References

- Quickstart (remote-only servers included): https://modelcontextprotocol.io/registry/quickstart
- Publishing remote servers and ownership verification: https://modelcontextprotocol.io/registry/remote-servers
- Authentication methods, including DNS proof: https://modelcontextprotocol.io/registry/authentication
- Aggregators and acting as a subregistry: https://modelcontextprotocol.io/registry/registry-aggregators
- Registry overview and ecosystem: https://modelcontextprotocol.io/registry/about
- FAQ (status changes and immutable metadata): https://modelcontextprotocol.io/registry/faq
- Current `server.json` schema: https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json
