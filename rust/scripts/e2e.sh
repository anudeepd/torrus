#!/usr/bin/env bash
# End-to-end checks against the real binary and a disposable SSH server.
# Usage: rust/scripts/e2e.sh [web-port] [ssh-port-a] [ssh-port-b] [admin-port]
# The admin section needs target/debug/torrus-ldap built with --features ldap.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
RUST_DIR="$REPO_ROOT/rust"
WEB_PORT="${1:-18080}"
SSH_PORT_A="${2:-12241}"
SSH_PORT_B="${3:-12242}"
ADMIN_PORT="${4:-18091}"
TORRUS_BIN="${TORRUS_BIN:-$RUST_DIR/target/debug/torrus}"
ADMIN_BIN="${TORRUS_ADMIN_BIN:-$RUST_DIR/target/debug/torrus-ldap}"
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
ALT_PID=""
TLS_PID=""
BROWSER_PID=""

cleanup() {
  [[ -n "$MOCK_PID" ]] && kill "$MOCK_PID" 2>/dev/null || true
  [[ -n "$TORRUS_PID" ]] && kill "$TORRUS_PID" 2>/dev/null || true
  [[ -n "$ALT_PID" ]] && kill "$ALT_PID" 2>/dev/null || true
  [[ -n "$TLS_PID" ]] && kill "$TLS_PID" 2>/dev/null || true
  [[ -n "$BROWSER_PID" ]] && kill "$BROWSER_PID" 2>/dev/null || true
  wait 2>/dev/null || true
  if [[ "${E2E_KEEP_WORK:-}" == "1" ]]; then
    echo "e2e work dir kept: $WORK" >&2
  else
    rm -rf "$WORK"
  fi
}
trap cleanup EXIT

json_field() {
  node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>process.stdout.write(String(JSON.parse(s)[process.argv[1]])))' "$1"
}

port_open() {
  node -e 'const s=require("net").connect(Number(process.argv[1]),"127.0.0.1");s.on("connect",()=>{s.destroy();process.exit(0)});s.on("error",()=>process.exit(1));s.setTimeout(500,()=>{s.destroy();process.exit(1)})' "$1"
}

start_torrus() {
  TORRUS_SSH_KNOWN_HOSTS="$WORK/known_hosts" \
  TORRUS_AUDIT_DB="$WORK/audit.db" \
  TORRUS_ALLOW_PRIVATE_HOSTS=true \
  TORRUS_API_TOKEN=test-token \
  TORRUS_SESSIONS_FILE="$WORK/sessions.json" \
  TORRUS_SSH_IDENTITY="$WORK/id_ed25519" \
  TORRUS_SSH_CONFIG="$WORK/ssh_config" \
  TORRUS_SSH_AGENT=0 \
  TORRUS_LOG_FILE="$WORK/torrus.log" \
  "$TORRUS_BIN" serve --no-browser --host 127.0.0.1 --port "$WEB_PORT" \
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

start_alt_torrus() {
  local port="$1"
  shift
  env \
    TORRUS_SSH_KNOWN_HOSTS="$WORK/alt-$port-known_hosts" \
    TORRUS_AUDIT_DB="$WORK/alt-$port-audit.db" \
    TORRUS_ALLOW_PRIVATE_HOSTS=true \
    TORRUS_SESSIONS_FILE="$WORK/alt-$port-sessions.json" \
    "$@" \
    "$TORRUS_BIN" serve --no-browser --host 127.0.0.1 --port "$port" \
    >"$WORK/alt-$port.stdout" 2>&1 &
  ALT_PID=$!
  disown "$ALT_PID" 2>/dev/null || true
  for _ in $(seq 1 80); do
    if curl -fsS "http://127.0.0.1:$port/healthz" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  echo "alternate torrus did not start on $port" >&2
  cat "$WORK/alt-$port.stdout" >&2 || true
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
    if port_open "$port"; then
      return 0
    fi
    sleep 0.1
  done
  echo "mock ssh did not start on $port" >&2
  cat "$WORK/mock-$port.log" >&2 || true
  exit 1
}

stop_pid() {
  local pid="$1"
  [[ -n "$pid" ]] || return 0
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 1 50); do
    kill -0 "$pid" 2>/dev/null || return 0
    sleep 0.1
  done
  kill -9 "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

stop_torrus() {
  if [[ -n "$TORRUS_PID" ]]; then
    stop_pid "$TORRUS_PID"
    TORRUS_PID=""
  fi
}

start_mock_env() {
  local port="$1"
  local root="$2"
  shift 2
  rm -f "$WORK/known_hosts"
  env "$@" TORRUS_MOCK_ROOT="$root" "$RUST_DIR/target/debug/examples/mock_ssh" "$port" \
    >"$WORK/mock-$port.log" 2>&1 &
  MOCK_PID=$!
  disown "$MOCK_PID" 2>/dev/null || true
  for _ in $(seq 1 50); do
    if port_open "$port"; then
      return 0
    fi
    sleep 0.1
  done
  echo "mock ssh did not start on $port" >&2
  cat "$WORK/mock-$port.log" >&2 || true
  exit 1
}

stop_mock() {
  local port="${1:-}"
  if [[ -n "$MOCK_PID" ]]; then
    stop_pid "$MOCK_PID"
    MOCK_PID=""
  fi
  if [[ -n "$port" ]]; then
    for _ in $(seq 1 30); do
      port_open "$port" || return 0
      sleep 0.1
    done
    echo "mock ssh still listening on $port" >&2
    exit 1
  fi
}

prepare_root() {
  local root="$WORK/root"
  rm -rf "$root"
  mkdir -p "$root/sub/inner" "$root/etc" "$root/empty"
  printf 'hello sftp\n' >"$root/hello.txt"
  printf 'nested\n' >"$root/sub/nested.txt"
  printf 'tester:x:501:20::/home/tester:/bin/sh\nother:x:502:20::/home/other:/bin/sh\n' >"$root/etc/passwd"
  printf 'staff:x:20:\nother:x:21:\n' >"$root/etc/group"
  ln -s hello.txt "$root/link.txt"
  ln -s sub "$root/linkdir"
  ln -s .. "$root/sub/inner/cycle"
  ln -s nested.txt "$root/sub/link_nested"
  ln -s missing-target "$root/sub/dangling"
  printf 'stale' >"$root/.stale.upload-part-test"
  touch -t 202001010000 "$root/.stale.upload-part-test"
  printf 'fresh' >"$root/.fresh.upload-part-test"
  mkdir -p "$root/many"
  for index in $(seq 1 120); do printf 'x' >"$root/many/f$index"; done
  dd if=/dev/zero of="$root/large.bin" bs=1048576 count=6 2>/dev/null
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

echo "== admin console with trusted auth =="
ROOT="$(prepare_root)"
start_mock "$SSH_PORT_A" "$ROOT"
PREV_BIN="$TORRUS_BIN"
TORRUS_BIN="$ADMIN_BIN"
start_alt_torrus "$ADMIN_PORT" \
  TORRUS_TRUSTED_AUTH_PROXIES=127.0.0.1/32 \
  TORRUS_ADMIN_USERS=alice
TORRUS_BIN="$PREV_BIN"
node "$RUST_DIR/scripts/sftp-smoke.mjs" "http://127.0.0.1:$ADMIN_PORT" "$SSH_PORT_A"
node "$RUST_DIR/scripts/admin-smoke.mjs" "http://127.0.0.1:$ADMIN_PORT" "$SSH_PORT_A"
stop_mock "$SSH_PORT_A"
rm -f "$WORK/alt-$ADMIN_PORT-known_hosts"
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_CLOSE_SHELL=1
node "$RUST_DIR/scripts/admin-smoke.mjs" "http://127.0.0.1:$ADMIN_PORT" "$SSH_PORT_A" remote-close
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"
ALT_PID=""
stop_mock "$SSH_PORT_A"

assert_torrus() {
  if ! kill -0 "$TORRUS_PID" 2>/dev/null; then
    echo "main torrus exited before $1" >&2
    cat "$WORK/torrus.stdout" >&2 || true
    cat "$WORK/torrus.log" >&2 || true
    exit 1
  fi
  if ! curl -fsS "http://127.0.0.1:$WEB_PORT/healthz" >/dev/null 2>&1; then
    echo "main torrus unhealthy before $1" >&2
    cat "$WORK/torrus.stdout" >&2 || true
    cat "$WORK/torrus.log" >&2 || true
    exit 1
  fi
}

assert_torrus "fault injection"
echo "== fault injection =="
ROOT="$(prepare_root)"
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_READ=1 TORRUS_MOCK_FAIL_WRITE=1 TORRUS_MOCK_FAIL_MKDIR=1 TORRUS_MOCK_FAIL_REMOVE=1 TORRUS_MOCK_FAIL_RENAME=1 TORRUS_MOCK_FAIL_SETSTAT=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" io
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_READDIR=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" open
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_NO_SFTP=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" no-sftp
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_FAIL=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" auth
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_TMUX=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" tmux
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_NO_PROBE=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" no-probe
stop_mock "$SSH_PORT_A"

LIMIT_PORT=$((WEB_PORT + 52))
TORRUS_MAX_SSH_SESSIONS=1 TORRUS_MAX_SESSIONS_PER_SID=1 \
TORRUS_SSH_KNOWN_HOSTS="$WORK/limit-known_hosts" \
TORRUS_ALLOW_PRIVATE_HOSTS=true \
TORRUS_SESSIONS_FILE="$WORK/limit-sessions.json" \
"$TORRUS_BIN" serve --no-browser --host 127.0.0.1 --port "$LIMIT_PORT" \
  >"$WORK/limit.stdout" 2>&1 &
LIMIT_PID=$!
for _ in $(seq 1 80); do
  if curl -fsS "http://127.0.0.1:$LIMIT_PORT/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$LIMIT_PORT" "$SSH_PORT_A" limits
stop_mock "$SSH_PORT_A"
stop_pid "$LIMIT_PID"
echo "fault injection ok"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_RENAME_EXISTING_FAIL=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" publish-existing
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_RENAME=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" publish-fail
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_OPEN=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" sftp-open
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_CLOSE_SFTP=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" sftp-handshake
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_REALPATH=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" sftp-realpath
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_CHANNEL_OPEN_AFTER=0
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" channel-open
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_CHANNEL_OPEN_AFTER=2
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" sftp-channel-open
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_CHANNEL_OPEN_AFTER=3
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-channel-open
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_SFTP_SUBSYSTEM_AFTER=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-sftp-subsystem
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_CLOSE_SFTP_AFTER=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-sftp-handshake
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_STAT=1
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" sftp-stat
stop_mock "$SSH_PORT_A"

echo "== ssh agent and identity errors =="
eval "$(ssh-agent -s)" >/dev/null
ssh-add "$WORK/id_ed25519" >/dev/null 2>&1
TORRUS_MOCK_PASSWORD_FAIL=1 start_mock "$SSH_PORT_A" "$ROOT"
AGENT_PORT=$((WEB_PORT + 53))
start_alt_torrus "$AGENT_PORT" TORRUS_SSH_AGENT=1 TORRUS_SSH_IDENTITY=
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$AGENT_PORT" "$SSH_PORT_A" agent
stop_pid "$ALT_PID"
stop_mock "$SSH_PORT_A"
ssh-agent -k >/dev/null 2>&1 || true

TORRUS_MOCK_PASSWORD_FAIL=1 start_mock "$SSH_PORT_A" "$ROOT"
MISSING_PORT=$((WEB_PORT + 54))
start_alt_torrus "$MISSING_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/missing-key"
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$MISSING_PORT" "$SSH_PORT_A" auth
stop_pid "$ALT_PID"
stop_mock "$SSH_PORT_A"

printf 'not a key\n' >"$WORK/bad-key"
TORRUS_MOCK_PASSWORD_FAIL=1 start_mock "$SSH_PORT_A" "$ROOT"
BAD_KEY_PORT=$((WEB_PORT + 55))
start_alt_torrus "$BAD_KEY_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/bad-key"
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$BAD_KEY_PORT" "$SSH_PORT_A" auth
stop_pid "$ALT_PID"
stop_mock "$SSH_PORT_A"

TORRUS_MOCK_PASSWORD_FAIL=1 start_mock "$SSH_PORT_A" "$ROOT"
BAD_AGENT_PORT=$((WEB_PORT + 56))
SSH_AUTH_SOCK="$WORK/missing-agent.sock" \
  start_alt_torrus "$BAD_AGENT_PORT" TORRUS_SSH_AGENT=1 TORRUS_SSH_IDENTITY=
node "$RUST_DIR/scripts/fault-smoke.mjs" "http://127.0.0.1:$BAD_AGENT_PORT" "$SSH_PORT_A" auth
stop_pid "$ALT_PID"
stop_mock "$SSH_PORT_A"
echo "ssh agent/identity ok"

echo "== edge sessions and listings =="
ROOT="$(prepare_root)"
start_mock "$SSH_PORT_B" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_B" session
stop_mock "$SSH_PORT_B"

start_mock "$SSH_PORT_B" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_B" sftp-reopen
stop_mock "$SSH_PORT_B"

start_mock "$SSH_PORT_B" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_B" invalid-events
stop_mock "$SSH_PORT_B"

start_mock_env "$SSH_PORT_B" "$ROOT" TORRUS_MOCK_RMDIR_PERMISSION=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_B" delete-dir
stop_mock "$SSH_PORT_B"

start_mock_env "$SSH_PORT_B" "$ROOT" TORRUS_MOCK_FAIL_READDIR_PATH=sub
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_B" delete-dir
stop_mock "$SSH_PORT_B"

start_mock "$SSH_PORT_B" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_B" bulk
stop_mock "$SSH_PORT_B"

start_mock_env "$SSH_PORT_B" "$ROOT" TORRUS_MOCK_NO_STAT_SIZE=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_B" listing-no-size
stop_mock "$SSH_PORT_B"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_SLOW_DATA_MS=1000
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" stall
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_DISCONNECT_ON_DATA=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" drop-data
stop_mock "$SSH_PORT_A"

BULK_LIMIT_PORT=$((WEB_PORT + 60))
start_alt_torrus "$BULK_LIMIT_PORT" TORRUS_BULK_ZIP_MAX_BYTES=1024
start_mock "$SSH_PORT_B" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$BULK_LIMIT_PORT" "$SSH_PORT_B" bulk-limit
stop_mock "$SSH_PORT_B"
stop_pid "$ALT_PID"

echo "== edge uploads =="
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_SLOW_RENAME_MS=2000
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-body-error
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-slow-body
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-params
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-cancel-race
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FSYNC=1 TORRUS_MOCK_FAIL_FSYNC_AFTER=2
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-fsync
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_POSIX_RENAME=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-posix
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_POSIX_RENAME=1 TORRUS_MOCK_FAIL_POSIX_RENAME=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-posix-fail
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_STAGING_RENAME=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-staging
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_FIRST_STAGING_RENAME=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-first-staging
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_WRITE=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" upload-write
stop_mock "$SSH_PORT_A"

SWEEP_PORT=$((WEB_PORT + 61))
start_alt_torrus "$SWEEP_PORT" TORRUS_UPLOAD_SESSION_TTL=1 TORRUS_UPLOAD_SWEEP_INTERVAL=1
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$SWEEP_PORT" "$SSH_PORT_A" upload-sweep
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

echo "== connection limits and races =="
RACE_PORT=$((WEB_PORT + 62))
start_alt_torrus "$RACE_PORT" TORRUS_MAX_SSH_SESSIONS=2 TORRUS_MAX_SESSIONS_PER_SID=10 TORRUS_CONNECT_TIMEOUT=5
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_DELAY_MS=2000
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$RACE_PORT" "$SSH_PORT_A" connect-race
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

PER_SID_PORT=$((WEB_PORT + 63))
start_alt_torrus "$PER_SID_PORT" TORRUS_MAX_SSH_SESSIONS=2 TORRUS_MAX_SESSIONS_PER_SID=1
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$PER_SID_PORT" "$SSH_PORT_A" limits-per-sid
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

CLONE_CAP_PORT=$((WEB_PORT + 64))
start_alt_torrus "$CLONE_CAP_PORT" TORRUS_MAX_SSH_SESSIONS=1 TORRUS_MAX_SESSIONS_PER_SID=2
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$CLONE_CAP_PORT" "$SSH_PORT_A" limits-clone
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

CLONE_PENDING_PORT=$((WEB_PORT + 85))
start_alt_torrus "$CLONE_PENDING_PORT" TORRUS_MAX_SSH_SESSIONS=2 TORRUS_MAX_SESSIONS_PER_SID=10 TORRUS_CONNECT_TIMEOUT=5
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_DELAY_MS=2000
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$CLONE_PENDING_PORT" "$SSH_PORT_A" clone-capacity
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

echo "== auth, probe, and maintenance edges =="
AUTH_ERR_PORT=$((WEB_PORT + 65))
start_alt_torrus "$AUTH_ERR_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY=
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_ERROR=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$AUTH_ERR_PORT" "$SSH_PORT_A" auth-error password
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

IDENTITY_ERR_PORT=$((WEB_PORT + 66))
start_alt_torrus "$IDENTITY_ERR_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/id_ed25519"
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_ERROR=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$IDENTITY_ERR_PORT" "$SSH_PORT_A" auth-error
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

TIMEOUT_PORT=$((WEB_PORT + 67))
start_alt_torrus "$TIMEOUT_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY= TORRUS_CONNECT_TIMEOUT=1
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_DELAY_MS=3000
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$TIMEOUT_PORT" "$SSH_PORT_A" auth-timeout password
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_FAIL_EXEC=1 TORRUS_MOCK_EMPTY_DATA=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" probe-fail
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_PROBE_BIG=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" probe-big
stop_mock "$SSH_PORT_A"

start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_SILENT_SHELL=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A" silent
stop_mock "$SSH_PORT_A"

TMUX_OFF_PORT=$((WEB_PORT + 68))
start_alt_torrus "$TMUX_OFF_PORT" TORRUS_TMUX=off
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$TMUX_OFF_PORT" "$SSH_PORT_A" tmux-off
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

MAINT_PORT=$((WEB_PORT + 69))
start_alt_torrus "$MAINT_PORT" TORRUS_IDLE_TIMEOUT=1 TORRUS_CLEANUP_INTERVAL=1 TORRUS_KEEPALIVE_INTERVAL=1
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$MAINT_PORT" "$SSH_PORT_A" maintenance
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

SESSIONS_DIR_PORT=$((WEB_PORT + 70))
mkdir -p "$WORK/sessions-dir"
start_alt_torrus "$SESSIONS_DIR_PORT" TORRUS_SESSIONS_FILE="$WORK/sessions-dir"
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$SESSIONS_DIR_PORT" "$SSH_PORT_A" sessions-dir
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

KNOWN_DIR_PORT=$((WEB_PORT + 71))
mkdir -p "$WORK/known-hosts-dir"
start_alt_torrus "$KNOWN_DIR_PORT" TORRUS_SSH_KNOWN_HOSTS="$WORK/known-hosts-dir"
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$KNOWN_DIR_PORT" "$SSH_PORT_A" known-hosts-dir
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"
echo "edge cases ok"

echo "== ssh agent certificates =="
ssh-keygen -q -t ed25519 -N "" -f "$WORK/agent_ca" >/dev/null
ssh-keygen -q -t rsa -b 2048 -N "" -f "$WORK/agent_rsa" >/dev/null
ssh-keygen -q -t ed25519 -N "" -f "$WORK/agent_cert_key" >/dev/null
ssh-keygen -q -s "$WORK/agent_ca" -I torrus-test -n tester "$WORK/agent_cert_key.pub" >/dev/null
eval "$(ssh-agent -a "$WORK/cert-agent.sock")" >/dev/null
ssh-add "$WORK/agent_rsa" "$WORK/agent_cert_key" "$WORK/agent_cert_key-cert.pub" >/dev/null 2>&1 || true
CERT_AGENT_PORT=$((WEB_PORT + 72))
SSH_AUTH_SOCK="$WORK/cert-agent.sock" \
  start_alt_torrus "$CERT_AGENT_PORT" TORRUS_SSH_AGENT=1 TORRUS_SSH_IDENTITY=
TORRUS_MOCK_AUTH_FAIL=1 start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$CERT_AGENT_PORT" "$SSH_PORT_A" agent-cert
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"
SSH_AUTH_SOCK="$WORK/cert-agent.sock" ssh-agent -k >/dev/null 2>&1 || true

ID_CERT_PORT=$((WEB_PORT + 73))
start_alt_torrus "$ID_CERT_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/agent_cert_key"
TORRUS_MOCK_AUTH_FAIL=1 start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$ID_CERT_PORT" "$SSH_PORT_A" id-cert
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

ssh-keygen -q -t ed25519 -N "" -f "$WORK/bad_cert_key" >/dev/null
printf 'not a certificate\n' >"$WORK/bad_cert_key-cert.pub"
BAD_CERT_PORT=$((WEB_PORT + 87))
start_alt_torrus "$BAD_CERT_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/bad_cert_key"
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$BAD_CERT_PORT" "$SSH_PORT_A" id-cert-ok
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

ID_CERT_OK_PORT=$((WEB_PORT + 86))
start_alt_torrus "$ID_CERT_OK_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/agent_cert_key"
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$ID_CERT_OK_PORT" "$SSH_PORT_A" id-cert-ok
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"

node "$RUST_DIR/scripts/bad-agent.mjs" "$WORK/bad-agent.sock" >"$WORK/bad-agent.log" 2>&1 &
BAD_AGENT_PID=$!
for _ in $(seq 1 50); do
  [[ -S "$WORK/bad-agent.sock" ]] && break
  sleep 0.1
done
BAD_AGENT_PORT=$((WEB_PORT + 74))
SSH_AUTH_SOCK="$WORK/bad-agent.sock" \
  start_alt_torrus "$BAD_AGENT_PORT" TORRUS_SSH_AGENT=1 TORRUS_SSH_IDENTITY=
TORRUS_MOCK_AUTH_FAIL=1 start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$BAD_AGENT_PORT" "$SSH_PORT_A" bad-agent
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"
stop_pid "$BAD_AGENT_PID"

AGENT_ERR_PORT=$((WEB_PORT + 75))
start_alt_torrus "$AGENT_ERR_PORT" TORRUS_SSH_AGENT=1 TORRUS_SSH_IDENTITY=
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_ERROR=1
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$AGENT_ERR_PORT" "$SSH_PORT_A" auth-error
stop_mock "$SSH_PORT_A"
stop_pid "$ALT_PID"
echo "== auth transport errors =="
AUTH_DROP_PORT=$((WEB_PORT + 77))
PROXY_PORT=$((WEB_PORT + 78))
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_DELAY_MS=1000
node "$RUST_DIR/scripts/drop-proxy.mjs" "$PROXY_PORT" "$SSH_PORT_A" 300 >"$WORK/drop-proxy.log" 2>&1 &
PROXY_PID=$!
for _ in $(seq 1 50); do
  port_open "$PROXY_PORT" && break
  sleep 0.1
done
start_alt_torrus "$AUTH_DROP_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY=
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$AUTH_DROP_PORT" "$PROXY_PORT" auth-error password
stop_pid "$ALT_PID"
stop_pid "$PROXY_PID"
stop_mock "$SSH_PORT_A"

IDENTITY_DROP_PORT=$((WEB_PORT + 79))
PROXY_PORT=$((WEB_PORT + 80))
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_DELAY_MS=1000
node "$RUST_DIR/scripts/drop-proxy.mjs" "$PROXY_PORT" "$SSH_PORT_A" 300 >"$WORK/drop-proxy.log" 2>&1 &
PROXY_PID=$!
for _ in $(seq 1 50); do
  port_open "$PROXY_PORT" && break
  sleep 0.1
done
start_alt_torrus "$IDENTITY_DROP_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/id_ed25519"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$IDENTITY_DROP_PORT" "$PROXY_PORT" auth-error
stop_pid "$ALT_PID"
stop_pid "$PROXY_PID"
stop_mock "$SSH_PORT_A"

CERT_DROP_PORT=$((WEB_PORT + 81))
PROXY_PORT=$((WEB_PORT + 82))
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_DELAY_MS=1000
node "$RUST_DIR/scripts/drop-proxy.mjs" "$PROXY_PORT" "$SSH_PORT_A" 300 >"$WORK/drop-proxy.log" 2>&1 &
PROXY_PID=$!
for _ in $(seq 1 50); do
  port_open "$PROXY_PORT" && break
  sleep 0.1
done
start_alt_torrus "$CERT_DROP_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/agent_cert_key"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$CERT_DROP_PORT" "$PROXY_PORT" auth-error
stop_pid "$ALT_PID"
stop_pid "$PROXY_PID"
stop_mock "$SSH_PORT_A"

AGENT_DROP_PORT=$((WEB_PORT + 83))
PROXY_PORT=$((WEB_PORT + 84))
eval "$(ssh-agent -a "$WORK/drop-agent.sock")" >/dev/null
SSH_AUTH_SOCK="$WORK/drop-agent.sock" ssh-add "$WORK/id_ed25519" >/dev/null 2>&1
start_mock_env "$SSH_PORT_A" "$ROOT" TORRUS_MOCK_AUTH_DELAY_MS=1000
node "$RUST_DIR/scripts/drop-proxy.mjs" "$PROXY_PORT" "$SSH_PORT_A" 300 >"$WORK/drop-proxy.log" 2>&1 &
PROXY_PID=$!
for _ in $(seq 1 50); do
  port_open "$PROXY_PORT" && break
  sleep 0.1
done
SSH_AUTH_SOCK="$WORK/drop-agent.sock" \
  start_alt_torrus "$AGENT_DROP_PORT" TORRUS_SSH_AGENT=1 TORRUS_SSH_IDENTITY=
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$AGENT_DROP_PORT" "$PROXY_PORT" auth-error
stop_pid "$ALT_PID"
stop_pid "$PROXY_PID"
stop_mock "$SSH_PORT_A"
SSH_AUTH_SOCK="$WORK/drop-agent.sock" ssh-agent -k >/dev/null 2>&1 || true
echo "auth transport errors ok"

echo "ssh agent certificates ok"

echo "== kex drop =="
KEX_DROP_PORT=$((WEB_PORT + 88))
KEX_PROXY_PORT=$((WEB_PORT + 89))
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/kex-drop-proxy.mjs" "$KEX_PROXY_PORT" "$SSH_PORT_A" >"$WORK/kex-proxy.log" 2>&1 &
KEX_PROXY_PID=$!
for _ in $(seq 1 50); do
  port_open "$KEX_PROXY_PORT" && break
  sleep 0.1
done
start_alt_torrus "$KEX_DROP_PORT" TORRUS_SSH_AGENT=0 TORRUS_SSH_IDENTITY="$WORK/id_ed25519"
node "$RUST_DIR/scripts/edge-smoke.mjs" "http://127.0.0.1:$KEX_DROP_PORT" "$KEX_PROXY_PORT" kex-drop
stop_pid "$ALT_PID"
stop_pid "$KEX_PROXY_PID"
stop_mock "$SSH_PORT_A"
echo "kex drop ok"

echo "== tls and browser startup =="
openssl req -x509 -newkey rsa:2048 -nodes -keyout "$WORK/tls.key" -out "$WORK/tls.crt"   -days 1 -subj "/CN=localhost" >/dev/null 2>&1
TLS_PORT=$((WEB_PORT + 50))
TORRUS_SSH_KNOWN_HOSTS="$WORK/tls-known_hosts" \
TORRUS_ALLOW_PRIVATE_HOSTS=true \
TORRUS_SESSIONS_FILE="$WORK/tls-sessions.json" \
"$TORRUS_BIN" serve --no-browser --host 127.0.0.1 --port "$TLS_PORT" \
  --ssl-keyfile "$WORK/tls.key" --ssl-certfile "$WORK/tls.crt" \
  >"$WORK/tls.stdout" 2>&1 &
TLS_PID=$!
for _ in $(seq 1 80); do
  if curl -kfsS "https://127.0.0.1:$TLS_PORT/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
TLS_HEALTH=$(curl -kfsS "https://127.0.0.1:$TLS_PORT/healthz")
grep -q '"ok":true' <<<"$TLS_HEALTH"
stop_pid "$TLS_PID"

mkdir -p "$WORK/bin"
printf '#!/bin/sh\ntouch "%s/browser-opened"\n' "$WORK" >"$WORK/bin/open"
chmod +x "$WORK/bin/open"
ln -sf open "$WORK/bin/xdg-open"
BROWSER_PORT=$((WEB_PORT + 51))
PATH="$WORK/bin:$PATH" \
TORRUS_SSH_KNOWN_HOSTS="$WORK/browser-known_hosts" \
TORRUS_ALLOW_PRIVATE_HOSTS=true \
TORRUS_SESSIONS_FILE="$WORK/browser-sessions.json" \
"$TORRUS_BIN" serve --host 127.0.0.1 --port "$BROWSER_PORT" \
  >"$WORK/browser.stdout" 2>&1 &
BROWSER_PID=$!
for _ in $(seq 1 80); do
  if curl -fsS "http://127.0.0.1:$BROWSER_PORT/healthz" >/dev/null 2>&1; then
    break
  fi
  sleep 0.1
done
sleep 1
[[ -f "$WORK/browser-opened" ]] || { echo "browser command was not invoked" >&2; exit 1; }
stop_pid "$BROWSER_PID"
echo "tls/browser startup ok"

echo "== security headers =="
assert_torrus "security headers"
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

SIGINT_PORT=$((WEB_PORT + 76))
start_alt_torrus "$SIGINT_PORT"
kill -INT "$ALT_PID"
for _ in $(seq 1 100); do
  kill -0 "$ALT_PID" 2>/dev/null || break
  sleep 0.1
done
kill -0 "$ALT_PID" 2>/dev/null && { echo "SIGINT did not stop the server" >&2; exit 1; }
ALT_PID=""

if "$RUST_DIR/target/debug/torrus" serve --ldap-config "$WORK/ldap.yml" \
  --no-browser --host 127.0.0.1 --port 0 >"$WORK/ldap.out" 2>&1; then
  echo "LDAP config was accepted by a build without LDAP" >&2
  exit 1
fi
grep -q "LDAP authentication is not built in" "$WORK/ldap.out"

node "$RUST_DIR/scripts/rate-smoke.mjs" "http://127.0.0.1:$WEB_PORT" 1
head -c 70000 /dev/zero | tr '\0' 'a' >"$WORK/oversized.json"
STATUS=$(curl -sS -o /dev/null -w '%{http_code}' -X POST \
  "http://127.0.0.1:$WEB_PORT/_upload/init?session_id=s&tab_id=t" \
  -H 'Content-Type: application/json' --data-binary @"$WORK/oversized.json")
[[ "$STATUS" == "400" ]] || { echo "oversized upload body status $STATUS" >&2; exit 1; }
start_mock "$SSH_PORT_A" "$ROOT"
node "$RUST_DIR/scripts/leave-upload.mjs" "http://127.0.0.1:$WEB_PORT" "$SSH_PORT_A"
stop_torrus
stop_mock "$SSH_PORT_A"

echo "== CLI guards =="
if "$RUST_DIR/target/debug/torrus" serve --ldap-config "$WORK/ldap.json" >/dev/null 2>&1; then
  echo "ldap config was accepted" >&2
  exit 1
fi
if TORRUS_LDAP_CONFIG="$WORK/ldap.json" "$RUST_DIR/target/debug/torrus" serve >/dev/null 2>&1; then
  echo "ldap env was accepted" >&2
  exit 1
fi
if "$RUST_DIR/target/debug/torrus" serve --trusted-auth-proxy 127.0.0.1/32 --user-header X-Forwarded-User >/dev/null 2>&1; then
  echo "trusted proxy was accepted without the ldap feature" >&2
  exit 1
fi
if TORRUS_TRUSTED_AUTH_PROXIES="127.0.0.1/32" "$RUST_DIR/target/debug/torrus" serve >/dev/null 2>&1; then
  echo "trusted proxy env was accepted without the ldap feature" >&2
  exit 1
fi
if "$RUST_DIR/target/debug/torrus" serve --require-auth >/dev/null 2>&1; then
  echo "require-auth was accepted without an auth source" >&2
  exit 1
fi
echo "cli guards ok"
echo "e2e ok"
