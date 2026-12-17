#!/usr/bin/env bash
# Post-deploy retention for locally built Openoid images and build cache.
# Keeps OPENOID_GW_TAG, PREVIOUS_TAG and the newest KEEP_COUNT (default 5)
# sha-* tags per repo; never touches :latest or other non-sha tags.
set -euo pipefail

REPOS=(
  ghcr.io/eduardoneville/openoid-gateway
  ghcr.io/eduardoneville/openoid-servers
)
KEEP_COUNT="${KEEP_COUNT:-5}"
BUILDER_CACHE_UNTIL="${BUILDER_CACHE_UNTIL:-168h}"
DRY_RUN="${DRY_RUN:-0}"
SELF_TEST=0

usage() {
  cat <<'EOF'
Usage: prune-local-images.sh [--dry-run] [--self-test]

Prunes old local ghcr.io/eduardoneville/openoid-{gateway,servers}:sha-* tags,
dangling images and build cache older than BUILDER_CACHE_UNTIL (default 168h).

Environment:
  OPENOID_GW_TAG       currently deployed tag to keep (optional)
  PREVIOUS_TAG         recorded rollback tag to keep (optional)
  KEEP_COUNT           newest sha-* tags to keep per repo (default 5)
  BUILDER_CACHE_UNTIL  builder prune filter until=... (default 168h)
EOF
}

for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY_RUN=1 ;;
    --self-test) SELF_TEST=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown argument: $arg" >&2; usage >&2; exit 2 ;;
  esac
done

self_test() {
  local tmp
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN

  cat > "$tmp/docker" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
  "image ls") cat "$FAKE_DOCKER_LS" ;;
  "image rm"|"image prune"|"builder prune") echo "$*" >> "$FAKE_DOCKER_LOG" ;;
  "system df") echo "fake docker system df" ;;
  *) echo "fake docker: unexpected args: $*" >&2; exit 1 ;;
esac
EOF
  chmod +x "$tmp/docker"

  cat > "$tmp/images" <<'EOF'
2026-12-01 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:sha-0001
2026-12-02 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:sha-0002
2026-12-03 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:sha-0003
2026-12-04 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:sha-0004
2026-12-05 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:sha-0005
2026-12-06 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:sha-0006
2026-12-07 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:sha-0007
2026-12-08 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:sha-0008
2026-12-08 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:latest
2026-12-08 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-gateway:manual
2026-12-01 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:sha-0001
2026-12-02 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:sha-0002
2026-12-03 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:sha-0003
2026-12-04 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:sha-0004
2026-12-05 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:sha-0005
2026-12-06 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:sha-0006
2026-12-07 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:sha-0007
2026-12-08 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:sha-0008
2026-12-08 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid-servers:latest
2026-12-08 10:00:00 +0000 UTC|ghcr.io/eduardoneville/openoid:sha-9999
EOF

  cat > "$tmp/expected" <<'EOF'
builder prune -f --filter until=168h
image prune -f
image rm ghcr.io/eduardoneville/openoid-gateway:sha-0002
image rm ghcr.io/eduardoneville/openoid-gateway:sha-0003
image rm ghcr.io/eduardoneville/openoid-servers:sha-0002
image rm ghcr.io/eduardoneville/openoid-servers:sha-0003
EOF
  sort -o "$tmp/expected" "$tmp/expected"

  : > "$tmp/log"
  PATH="$tmp:$PATH" \
    FAKE_DOCKER_LS="$tmp/images" FAKE_DOCKER_LOG="$tmp/log" DRY_RUN=0 \
    OPENOID_GW_TAG=sha-0008 PREVIOUS_TAG=sha-0001 KEEP_COUNT=5 \
    BUILDER_CACHE_UNTIL=168h \
    bash "${BASH_SOURCE[0]}" >"$tmp/out" 2>&1

  sort -o "$tmp/log" "$tmp/log"
  if ! diff -u "$tmp/expected" "$tmp/log"; then
    cat "$tmp/out" >&2
    echo "self-test failed: unexpected docker invocations" >&2
    return 1
  fi

  : > "$tmp/log"
  PATH="$tmp:$PATH" \
    FAKE_DOCKER_LS="$tmp/images" FAKE_DOCKER_LOG="$tmp/log" DRY_RUN=0 \
    OPENOID_GW_TAG=sha-0008 PREVIOUS_TAG=sha-0001 KEEP_COUNT=5 \
    BUILDER_CACHE_UNTIL=168h \
    bash "${BASH_SOURCE[0]}" --dry-run >"$tmp/dry-out" 2>&1
  if [ -s "$tmp/log" ]; then
    cat "$tmp/dry-out" >&2
    echo "self-test failed: dry-run invoked mutating docker commands" >&2
    return 1
  fi

  echo "self-test ok"
}

if [ "$SELF_TEST" = "1" ]; then
  self_test
  exit 0
fi

case "$KEEP_COUNT" in
  ''|*[!0-9]*) echo "KEEP_COUNT must be a positive integer" >&2; exit 2 ;;
esac
if [ "$KEEP_COUNT" -lt 1 ]; then
  echo "KEEP_COUNT must be >= 1" >&2
  exit 2
fi

declare -A keep_tag=()
if [ -n "${OPENOID_GW_TAG:-}" ]; then keep_tag["$OPENOID_GW_TAG"]=1; fi
if [ -n "${PREVIOUS_TAG:-}" ]; then keep_tag["$PREVIOUS_TAG"]=1; fi

remove_tag() {
  local ref="$1"
  if [ "$DRY_RUN" = "1" ]; then
    echo "DRY-RUN: docker image rm $ref"
  else
    echo "removing $ref"
    docker image rm "$ref" || echo "warning: failed to remove $ref" >&2
  fi
}

for repo in "${REPOS[@]}"; do
  idx=0
  while IFS= read -r ref; do
    [ -n "$ref" ] || continue
    tag="${ref#"${repo}:"}"
    idx=$((idx + 1))
    if [ "$idx" -gt "$KEEP_COUNT" ] && [ -z "${keep_tag[$tag]:-}" ]; then
      remove_tag "$ref"
    fi
  done < <(
    docker image ls --format '{{.CreatedAt}}|{{.Repository}}:{{.Tag}}' |
      awk -F'|' -v p="${repo}:sha-" 'index($2, p) == 1 { print $1 "|" $2 }' |
      sort -r |
      cut -d'|' -f2
  )
done

if [ "$DRY_RUN" = "1" ]; then
  echo "DRY-RUN: docker image prune -f"
  echo "DRY-RUN: docker builder prune -f --filter until=${BUILDER_CACHE_UNTIL}"
else
  docker image prune -f || echo "warning: docker image prune failed" >&2
  docker builder prune -f --filter "until=${BUILDER_CACHE_UNTIL}" \
    || echo "warning: docker builder prune failed" >&2
  docker system df || true
fi
