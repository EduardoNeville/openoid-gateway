#!/usr/bin/env bash
# Scheduled live smoke for the deployed gateway (ROADMAP item 10).
# Uses only free/keyless endpoints and no secrets; failures emit ::error:: and exit non-zero.
set -euo pipefail

BASE_URL="${LIVE_SMOKE_BASE_URL:-https://gateway.openoid.dev}"
BASE_URL="${BASE_URL%/}"
CURL_TIMEOUT="${LIVE_SMOKE_TIMEOUT:-45}"

tmpdir="$(mktemp -d)"
trap 'rm -rf "$tmpdir"' EXIT

echo "live smoke target: $BASE_URL"

request() {
  local name="$1"
  shift
  local status
  : > "$tmpdir/$name.body"
  if ! status="$(curl -sS --max-time "$CURL_TIMEOUT" -o "$tmpdir/$name.body" -w '%{http_code}' "$@")"; then
    status="000"
  fi
  printf '%s\n' "$status" > "$tmpdir/$name.status"
  echo "fetched $name: HTTP $status"
}

request health "$BASE_URL/health"

request hosted_run -X POST "$BASE_URL/v1/run" \
  -H 'content-type: application/json' \
  -d '{"endpoint":"nasdaq--get_stock_quote","input":{"symbol":"AAPL"}}'

request native_run -X POST "$BASE_URL/v1/run" \
  -H 'content-type: application/json' \
  -d '{"endpoint":"compute--uuid","input":{}}'

request connector_run -X POST "$BASE_URL/v1/run" \
  -H 'content-type: application/json' \
  -d '{"endpoint":"defillama--hacks","input":{}}'

mcp_headers=(
  -H 'content-type: application/json'
  -H 'accept: application/json, text/event-stream'
  -H 'MCP-Protocol-Version: 2025-06-18'
)

request mcp_initialize -X POST "$BASE_URL/mcp" "${mcp_headers[@]}" \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"live-smoke","version":"1"}}}'

request mcp_discover -X POST "$BASE_URL/mcp" "${mcp_headers[@]}" \
  -d '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"discover","arguments":{"query":"weather","limit":1}}}'

python3 - "$tmpdir" <<'PY'
import json
import pathlib
import sys

root = pathlib.Path(sys.argv[1])


def expect(condition, message):
    if not condition:
        raise AssertionError(message)


def check(name, verify):
    status = (root / f"{name}.status").read_text().strip()
    body = (root / f"{name}.body").read_text(encoding="utf-8", errors="replace")
    problem = None
    if status != "200":
        problem = f"expected HTTP 200, got {status}"
    else:
        try:
            data = json.loads(body)
        except json.JSONDecodeError as exc:
            problem = f"response is not valid JSON: {exc}"
        else:
            try:
                verify(data)
            except AssertionError as exc:
                problem = str(exc) or "assertion failed"
            except (KeyError, TypeError) as exc:
                problem = f"unexpected response shape: {exc!r}"
    if problem is None:
        print(f"ok: {name}")
        return True
    print(f"::error::live smoke check '{name}' failed: {problem}")
    print(f"  status: {status}")
    if body:
        truncated = body[:4000]
        suffix = "...[truncated]" if len(body) > 4000 else ""
        print(f"  body: {truncated}{suffix}")
    else:
        print("  body: <empty>")
    return False


def verify_health(data):
    expect(isinstance(data, dict), "response is not a JSON object")
    expect(data.get("ok") is True, f"ok is {data.get('ok')!r}, expected true")
    backends = data.get("backends") or {}
    expect(
        backends.get("down") == 0,
        f"backends.down is {backends.get('down')!r}, expected 0",
    )
    endpoints = data.get("endpoints")
    expect(
        isinstance(endpoints, int) and endpoints > 0,
        f"endpoints is {endpoints!r}, expected > 0",
    )


def verify_run(data):
    expect(isinstance(data, dict), "response is not a JSON object")
    expect(
        data.get("status") == "ok",
        f"status is {data.get('status')!r}, expected 'ok'",
    )
    expect(bool(data.get("run_id")), f"run_id missing: {data.get('run_id')!r}")
    expect(
        "output" in data and data["output"] is not None,
        f"output missing: {data.get('output')!r}",
    )


def verify_mcp_initialize(data):
    expect(isinstance(data, dict), "response is not a JSON object")
    expect("error" not in data, f"JSON-RPC error: {data.get('error')!r}")
    result = data.get("result") or {}
    server_info = result.get("serverInfo") or {}
    expect(
        server_info.get("name") == "openoid-gateway",
        f"serverInfo.name is {server_info.get('name')!r}, expected 'openoid-gateway'",
    )
    expect(bool(result.get("protocolVersion")), "protocolVersion is missing")


def verify_mcp_discover(data):
    expect(isinstance(data, dict), "response is not a JSON object")
    expect("error" not in data, f"JSON-RPC error: {data.get('error')!r}")
    result = data.get("result") or {}
    expect(result.get("isError") is not True, "discover returned a tool error")
    content = result.get("content")
    expect(
        isinstance(content, list) and len(content) > 0,
        f"content is missing or empty: {content!r}",
    )
    expect(
        result.get("structuredContent") is not None,
        "structuredContent is missing",
    )


checks = [
    ("health", verify_health),
    ("hosted_run", verify_run),
    ("native_run", verify_run),
    ("connector_run", verify_run),
    ("mcp_initialize", verify_mcp_initialize),
    ("mcp_discover", verify_mcp_discover),
]

ok = True
for name, verify in checks:
    ok = check(name, verify) and ok

sys.exit(0 if ok else 1)
PY
