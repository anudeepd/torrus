#!/usr/bin/env bash
# End-to-end checks against the real binary and a disposable SSH server.
# Usage: rust/scripts/e2e.sh [web-port] [ssh-port-a] [ssh-port-b]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
RUST_DIR="$REPO_ROOT/rust"
WEB_PORT="${1:-18080}"
SSH_PORT_A="${2:-12241}"
SSH_PORT_B="${3:-12242}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/torrus-e2e.XXXXXX")"
ssh-keygen -q -t ed25519 -N "" -f "$WORK/id_ed25519" >/dev/null
cat >"$WORK/ssh_config" <<EOF
Host mockalias
  HostName 127.0.0.1
  Port $SSH_PORT_A
  IdentityFile $WORK/id_ed25519
EOF
TORRUS_PID=""
MOCK_PID=""

cleanup() {
  [[ -n "$MOCK_PID" ]] && kill "$MOCK_PID" 2>/dev/null || true
  [[ -n "$TORRUS_PID" ]] && kill "$TORRUS_PID" 2>/dev/null || true
  wait 2>/dev/null || true
  rm -rf "$WORK"
}
trap cleanup EXIT

json_field() {
  node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>process.stdout.write(String(JSON.parse(s)[process.argv[1]])))' "$1"
}

start_torrus() {
  TORRUS_SSH_KNOWN_HOSTS="$WORK/known_hosts" \
  TORRUS_ALLOW_PRIVATE_HOSTS=true \
  TORRUS_API_TOKEN=test-token \
  TORRUS_SESSIONS_FILE="$WORK/sessions.json" \
  TORRUS_SSH_IDENTITY="$WORK/id_ed25519" \
  TORRUS_SSH_CONFIG="$WORK/ssh_config" \
  TORRUS_SSH_AGENT=0 \
  TORRUS_LOG_FILE="$WORK/torrus.log" \
  "$RUST_DIR/target/debug/torrus" serve --no-browser --host 127.0.0.1 --port "$WEB_PORT" \
    >"$WORK/torrus.stdout" 2>&1 &
  TORRUS_PID=$!
  disown "$TORRUS_PID" 2>/dev/null || true
  for _ in $(seq 1 80); do
    if curl -fsS "http://127.0.0.1:$WEB_PORT/healthz" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "torrus did not start" >&2
  cat "$WORK/torrus.stdout" >&2 || true
  exit 1
}

start_mock() {
  local port="$1"
  local root="${2:-}"
  local keep_known="${3:-}"
  [[ -z "$keep_known" ]] && rm -f "$WORK/known_hosts"
  if [[ -n "$root" ]]; then
    TORRUS_MOCK_ROOT="$root" "$RUST_DIR/target/debug/examples/mock_ssh" "$port" \
      >"$WORK/mock-$port.log" 2>&1 &
  else
    "$RUST_DIR/target/debug/examples/mock_ssh" "$port" >"$WORK/mock-$port.log" 2>&1 &
  fi
  MOCK_PID=$!
  disown "$MOCK_PID" 2>/dev/null || true
  for _ in $(seq 1 50); do
    if nc -z 127.0.0.1 "$port" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "mock ssh did not start on $port" >&2
  cat "$WORK/mock-$port.log" >&2 || true
  exit 1
}

stop_torrus() {
  if [[ -n "$TORRUS_PID" ]]; then
    kill "$TORRUS_PID" 2>/dev/null || true
    wait "$TORRUS_PID" 2>/dev/null || true
    TORRUS_PID=""
  fi
}

stop_mock() {
  local port="${1:-}"
  if [[ -n "$MOCK_PID" ]]; then
    kill "$MOCK_PID" 2>/dev/null || true
    wait "$MOCK_PID" 2>/dev/null || true
    MOCK_PID=""
  fi
  if [[ -n "$port" ]]; then
    for _ in $(seq 1 30); do
      nc -z 127.0.0.1 "$port" >/dev/null 2>&1 || return 0
      sleep 0.1
    done
    echo "mock ssh still listening on $port" >&2
    exit 1
  fi
}

prepare_root() {
  local root="$WORK/root"
  rm -rf "$root"
  mkdir -p "$root/sub" "$root/etc"
  printf 'hello sftp\n' >"$root/hello.txt"
  printf 'nested\n' >"$root/sub/nested.txt"
  printf 'tester:x:501:20::/home/tester:/bin/sh\n' >"$root/etc/passwd"
  printf 'staff:x:20:\n' >"$root/etc/group"
  printf '%s' "$root"
}

start_torrus

echo "== socket protocol =="
node "$RUST_DIR/scripts/socket-smoke.mjs" "http://127.0.0.1:$WEB_PORT"
node "$RUST_DIR/scripts/coverage-smoke.mjs" "http://127.0.0.1:$WEB_PORT"

echo "== terminal session =="
start_mock "$SSH_PORT_A"
node "$RUST_DIR/scripts/ssh-smoke.mjs" "http://127.0.0.1:$WEB_PORT" 127.0.0.1 "$SSH_PORT_A"
stop_mock

echo "== multi-client session =="
start_mock "$SSH_PORT_A"
node "$RUST_DIR/scripts/multi-client.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A"
stop_mock "$SSH_PORT_A"

echo "== host key pinning =="
start_mock "$SSH_PORT_A"
node "$RUST_DIR/scripts/connect-once.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" connected
stop_mock "$SSH_PORT_A"
start_mock "$SSH_PORT_A" "" keep
node "$RUST_DIR/scripts/connect-once.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" host_key_mismatch
stop_mock "$SSH_PORT_A"
rm -f "$WORK/known_hosts"
start_mock "$SSH_PORT_A"
node "$RUST_DIR/scripts/connect-once.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" connected
stop_mock "$SSH_PORT_A"

echo "== agent API =="
start_mock "$SSH_PORT_A"
TORRUS_API_TOKEN=test-token node "$RUST_DIR/scripts/api-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A"
stop_mock "$SSH_PORT_A"

echo "== session restore after restart =="
start_mock "$SSH_PORT_A"
CREATE=$(curl -fsS "http://127.0.0.1:$WEB_PORT/api/v1/sessions" \
  -H "Authorization: Bearer test-token" -H 'Content-Type: application/json' \
  -d "{\"host\":\"127.0.0.1\",\"port\":$SSH_PORT_A,\"username\":\"tester\",\"cols\":80,\"rows\":24,\"capture\":false}")
SID=$(printf '%s' "$CREATE" | json_field session_id)
TAB=$(printf '%s' "$CREATE" | json_field tab_id)
[[ -s "$WORK/sessions.json" ]] || { echo "sessions file not written" >&2; exit 1; }
grep -q "$SID" "$WORK/sessions.json" || { echo "session descriptor missing" >&2; exit 1; }
stop_torrus
start_torrus
for _ in $(seq 1 100); do
  SESSIONS=$(curl -fsS "http://127.0.0.1:$WEB_PORT/api/v1/sessions" \
    -H "Authorization: Bearer test-token")
  if grep -q "$SID" <<<"$SESSIONS"; then
    break
  fi
  sleep 0.1
done
STATUS=$(curl -fsS "http://127.0.0.1:$WEB_PORT/api/v1/sessions/$SID/$TAB" \
  -H "Authorization: Bearer test-token")
grep -q "$SID" <<<"$STATUS"
curl -fsS -X DELETE "http://127.0.0.1:$WEB_PORT/api/v1/sessions/$SID/$TAB" \
  -H "Authorization: Bearer test-token" >/dev/null
echo "session $SID restored after restart"
stop_mock "$SSH_PORT_A"

echo "== sftp and uploads =="
ROOT="$(prepare_root)"
start_mock "$SSH_PORT_B" "$ROOT"
node "$RUST_DIR/scripts/sftp-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_B"
stop_mock "$SSH_PORT_B"

echo "== security headers =="
curl -fsS -D "$WORK/headers" -o "$WORK/index.html" "http://127.0.0.1:$WEB_PORT/"
grep -qi 'content-security-policy:' "$WORK/headers"
grep -qi 'x-frame-options: DENY' "$WORK/headers"
grep -qi 'x-content-type-options: nosniff' "$WORK/headers"
grep -q '__CSP_STYLE_NONCE__' "$WORK/index.html" && { echo "nonce placeholder not replaced" >&2; exit 1; } || true
ASSET="$(grep -o '/assets/index-[^"]*\.js' "$WORK/index.html" | head -1)"
[[ -n "$ASSET" ]] || { echo "no hashed entry asset found" >&2; exit 1; }
curl -fsS -D "$WORK/asset-headers" -o /dev/null "http://127.0.0.1:$WEB_PORT$ASSET"
METRICS=$(curl -fsS "http://127.0.0.1:$WEB_PORT/metrics")
grep -q 'torrus_sessions_active' <<<"$METRICS"
grep -qi 'cache-control: public, max-age=31536000, immutable' "$WORK/asset-headers"

echo "e2e ok"
