# Torrus — Rust backend

Torrus is a web-based SSH terminal. The backend is written in Rust and serves
the React/xterm.js frontend: the server speaks the same Socket.IO events and
HTTP endpoints, so saved servers, split panes, the SFTP browser and the chunked
upload client keep working.

## Quick start

```bash
cd rust
cargo build --release -p torrus
./target/release/torrus serve
```

The binary embeds the built frontend from `static/`, so it is a single
deployable file. Build the frontend first if you change it:

```bash
cd frontend && npm ci && npm run build
cd ../rust && cargo build --release -p torrus
```

Useful flags:

```bash
torrus serve --host 0.0.0.0 --port 8080 --no-browser
torrus serve --ssl-keyfile key.pem --ssl-certfile cert.pem
torrus serve --log-file /var/log/torrus.log
```

## What is implemented

- Web terminal over Socket.IO with the existing xterm.js client, plus WebGL
  rendering, programming ligatures and inline SIXEL/iTerm images when the
  browser supports them.
- Multiple tabs, clone, resize, interrupt (Ctrl+C priority over queued input).
- Multiple clients attach to one server-owned session and all receive output.
- Server-owned sessions: browser reload/reconnect replays only the bytes the
  terminal has not drawn, using `(stream, offset)` resume tokens.
- tmux persistence when the remote host has tmux (`TORRUS_TMUX=off` disables).
- SFTP: browse, list, inline download, streaming download, bulk ZIP download,
  upload, delete, rename, mkdir, mkdir -p, chmod, chown, account maps.
- Resumable chunked uploads with byte-range accounting, duplicate-window
  tolerance, hidden staging files and atomic publish.
- Outbound SSH auth with password, SSH agent, private key files and OpenSSH
  certificates (`TORRUS_SSH_IDENTITY`, `TORRUS_SSH_AGENT`), plus
  `~/.ssh/config` host aliases/ports/identity files (`TORRUS_SSH_CONFIG`).
- Restart-survivable sessions for key/agent auth: host/user/port/size are
  persisted (no passwords) and reconnected on startup, so tmux-backed shells
  can be reattached after a Torrus restart.
- Server-side terminal capture (vt100 state) and a bearer-token agent API for
  create, input, output, resize, interrupt, capture, wait and delete, plus a
  lifecycle SSE stream (`/api/v1/events`).
- Trust-on-first-use host keys, strict mode, hashed/wildcard `known_hosts`,
  and host-key-change detection.
- Private/loopback/link-local/CGNAT/metadata target blocking, resolved once and
  dialed by IP so DNS rebinding cannot bypass it.
- Bounded sessions, input queues, output replays, upload sessions and socket
  buffers. Every limit has an environment override.
- TLS, security headers, CSP nonce, immutable asset caching, health and
  Prometheus metrics endpoints, graceful shutdown, optional file logging.
- Optional embedded LDAP authentication with `--features ldap`: login form,
  signed sessions, Basic auth, allowlist or group checks. No LDAP sidecar.
- LDAP admin console for allowlist policy, users, live sessions, interrupt,
  kick, and the SQLite terminal/SFTP audit trail with activity, retention, and
  purge (`TORRUS_ADMIN_USERS`).
- Trusted reverse-proxy header authentication with peer-CIDR checks; embedded
  LDAP wins when both sources are configured.

## Not in this backend

LDAP, the admin console, the audit trail, and trusted-proxy authentication
require building with `--features ldap`; the default binary fails closed when
`--ldap-config`, `--trusted-auth-proxy`, or `--require-auth` is set rather than
silently serving unauthenticated terminals.

Also still ahead: per-web-user SSH keys/quotas (needs the account model),
ProxyJump/ProxyCommand (explicitly refused for now), port forwarding,
application-level per-IP throttling (handle it at the edge when Torrus is behind
a NAT/proxy), server-side layout sync, shell integration/notifications, and
HA/session migration. Password sessions are intentionally not restored: there is
no safe place to persist a user's password.

## Architecture

```
axum + socketioxide          HTTP, static shell, Socket.IO
        │
SessionManager               one async read task + one write task per tab
        │                     bounded input channel, priority interrupt
        └── russh             one SSH transport, N shell/SFTP channels
SftpManager                  per-tab subsystem channel, multiplexed requests
UploadStore                  byte-range accounting + HTTP streaming
HostKeyStore                 TOFU + OpenSSH known_hosts compatibility
OutputRing                   zero-copy Bytes replay window (64 KiB/session)
```

There is no thread per session. An idle terminal is a parked read future and a
small replay ring. The default is 1024 sessions per process, and the ceiling is
a deployment choice.

SFTP writes are multiplexed by `russh-sftp`; listing/mutation calls for one tab
are serialized so the tab's current directory stays coherent. Upload windows are
serialized on one staging file handle, which makes out-of-order retries safe.

## Performance

Measured on macOS arm64, loopback, release build, with the included mock SSH
server:

| Metric | Rust |
|---|---:|
| Idle RSS, no sessions | **4.9 MB** |
| 1 MiB terminal echo | **71.4 MiB/s** |
| Release binary | **11 MB** (frontend embedded) |

Against local terminals (different layer — see the caveat below):

| Metric | Torrus | Ghostty 1.4 | Rex 1.0.1 |
|---|---:|---:|---:|
| Idle RSS | **4.9 MiB** (server) | 130.5 MiB (app + login) | 226.3 MiB (app + server) |
| Peak RSS, 256 MiB stream | **10.2 MiB** (server) | 172.9 MiB (app) | 358.6 MiB (app + server) |
| 256 MiB output ingestion | **316–322 MiB/s** (server/WebSocket, no xterm) | 211–215 MiB/s (full render) | 247.8 MiB/s (app attached) |
| Startup | **11 ms** | 228–237 ms warm | 57 ms (server) |
| Footprint | **11 MB binary** | 67 MB app | 114 MB app |

Torrus's number is the server/SSH/WebSocket path with a draining Socket.IO
client, not xterm.js rendering. Ghostty and Rex include their GUI rendering;
Rex was measured both headless (353–371 MiB/s, 116.4 MiB peak) and with its app
attached (247.8 MiB/s, 358.6 MiB peak). See
[docs/PERFORMANCE.md](docs/PERFORMANCE.md) for the exact commands and caveats.

The echo test measures the full path: browser-style Socket.IO input → SSH →
remote echo → Socket.IO binary output. It is a localhost sanity benchmark, not
a WAN claim. See [docs/PERFORMANCE.md](docs/PERFORMANCE.md) for methodology and
the per-session memory budget.

## Testing

```bash
cd rust
cargo test                 # unit + SFTP handshake
cargo clippy --all-targets -- -D warnings
cargo bench -p torrus      # replay ring and range tracker
```

The end-to-end suite starts the real binary and a disposable SSH server, then
runs the same Socket.IO client the browser uses:

```bash
rust/scripts/e2e.sh
```

It covers the wire protocol, multi-client attach, terminal echo/resize/
interrupt/resume, host-key pinning and mismatch, SSH key auth, the agent API,
SFTP listing/download/mutations, resumable uploads with a duplicate window,
bulk ZIP, and security headers. It requires `node`, `curl` and `nc`. The
frontend's `node_modules` must be installed (it reuses its `socket.io-client`).

### Coverage

Install the reporter once, then run the instrumented suite:

```bash
cargo install cargo-llvm-cov
rustup component add llvm-tools-preview

cd rust
cargo llvm-cov clean --workspace
eval "$(cargo llvm-cov show-env --sh)"
export RUSTC_BOOTSTRAP=1
export RUSTFLAGS="-Z coverage-options=branch"
cargo test --lib --bins --tests
cargo build --features ldap
cp target/debug/torrus target/debug/torrus-ldap
touch crates/torrus/src/lib.rs
cargo build
cargo build -p torrus --example mock_ssh
bash scripts/e2e.sh
scripts/coverage.sh
```

`scripts/coverage.sh` reports per-line and per-branch production coverage from
LCOV. Use those numbers: `llvm-cov report` also counts duplicate function
instantiations from each binary, so its summary is lower even when every source
line and branch is exercised.

For a real browser run, install Playwright once and use the confirmation script:

```bash
npm install --no-save playwright
SCREENSHOT_DIR=docs node scripts/browser-confirm.mjs http://127.0.0.1:18110 12340
```

It fills the actual React form, connects with a password and a second context
with a blank password (SSH key auth), waits for binary terminal output, checks
for page/console errors, and writes screenshots. `docs/browser-password.png`
and `docs/browser-keyauth.png` are from that run.

## Agent API

Set `TORRUS_API_TOKEN` to enable a JSON API under `/api/v1`. Without the token
the routes return 404. Every request needs `Authorization: Bearer <token>`.

```bash
export TORRUS_API_TOKEN=change-me

curl -s http://127.0.0.1:8080/api/v1/sessions \
  -H "Authorization: Bearer $TORRUS_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"host":"example.com","port":22,"username":"alice","password":"...","cols":120,"rows":40,"capture":true}'
```

That returns `session_id`, `tab_id` and `stream_id`. Then:

```bash
BASE=http://127.0.0.1:8080/api/v1/sessions/$SESSION/$TAB
curl -s $BASE/output?offset=0 -H "Authorization: Bearer $TORRUS_API_TOKEN"
curl -s $BASE -H "Authorization: Bearer $TORRUS_API_TOKEN"
curl -s $BASE/capture -H "Authorization: Bearer $TORRUS_API_TOKEN"
curl -s $BASE/input -H "Authorization: Bearer $TORRUS_API_TOKEN" \
  -H 'Content-Type: application/json' -d '{"data":"ls -la\r"}'
curl -s $BASE/wait?timeout_ms=30000 -X POST -H "Authorization: Bearer $TORRUS_API_TOKEN"
curl -s -X DELETE $BASE -H "Authorization: Bearer $TORRUS_API_TOKEN"

# Server-sent lifecycle events (opened/closed). EventSource cannot set headers,
# so this one endpoint also accepts ?token=; prefer the header when possible.
curl -N "http://127.0.0.1:8080/api/v1/events?token=$TORRUS_API_TOKEN"
```

`output` returns base64 bytes plus `next_offset`/`reset`; poll with the offset.
`capture` is a plain-text screen + cursor snapshot. `capture` is true by default
for API sessions. Browser sessions capture when `TORRUS_CAPTURE=true`.

## Configuration

Environment variables:

| Variable | Default | Purpose |
|---|---|---|
| `TORRUS_MAX_SSH_SESSIONS` | `1024` | Live shells per process. |
| `TORRUS_REPLAY_BYTES` | `65536` | Per-session replay window. |
| `TORRUS_INPUT_QUEUE_BYTES` | `1048576` | Per-session input backpressure bound. |
| `TORRUS_IDLE_TIMEOUT` | `14400` | Seconds before a detached, silent session is reaped. |
| `TORRUS_KEEPALIVE_INTERVAL` | `30` | SSH keepalive seconds. |
| `TORRUS_TMUX` | `auto` | `off` disables remote tmux persistence. |
| `TORRUS_SSH_AGENT` | `true` | Try the local SSH agent for outbound auth. |
| `TORRUS_SSH_IDENTITY` | `~/.ssh/id_ed25519,id_ecdsa,id_rsa` | Key files tried after password/agent. |
| `TORRUS_SSH_CONFIG` | `~/.ssh/config` | Host aliases, ports and IdentityFile. |
| `TORRUS_SESSIONS_FILE` | XDG state | Restart-survivable key/agent session descriptors. |
| `TORRUS_API_TOKEN` | *(empty)* | Enable the bearer-token agent API. |
| `TORRUS_CAPTURE` | `false` | Maintain vt100 state for browser sessions. |
| `TORRUS_SSH_HOST_KEY_POLICY` | `accept-new` | `strict` also refuses unknown hosts. |
| `TORRUS_SSH_KNOWN_HOSTS` | XDG state | TOFU store; system `known_hosts` is also read. |
| `TORRUS_ALLOW_PRIVATE_HOSTS` | `false` | Allow LAN/loopback/CGNAT targets. |
| `TORRUS_SFTP_INLINE_MAX_BYTES` | `5242880` | Inline download cap. |
| `TORRUS_BULK_ZIP_MAX_BYTES` | `2147483648` | Bulk archive cap. |
| `TORRUS_MAX_UPLOAD_BYTES` | `1099511627776` | Single upload cap. |
| `TORRUS_UPLOAD_CHUNK_BYTES` | `33554432` | Window size advertised to the browser. |
| `TORRUS_UPLOAD_CONCURRENCY` | `4` | Windows the browser may keep in flight. |
| `TORRUS_UPLOAD_SESSION_TTL` | `3600` | Resume window for an interrupted upload. |
| `TORRUS_UPLOAD_MAX_SESSIONS` | `512` | Concurrent upload sessions. |

## Scaling

SSH sessions are stateful and live on the node that terminated the TCP
connection. Scale horizontally with:

1. Many Torrus processes behind a load balancer.
2. Sticky routing for `/socket.io` (Engine.IO polling and websocket upgrade need
   the same node). Websocket-only deployments can use a consistent-hash rule.
3. A shared or per-node known_hosts volume; it is only read/written during
   connection setup.
4. Per-node limits sized to RAM: the budget is roughly
   `64 KiB replay + up to 1 MiB input + 128 SSH channel messages` per active
   shell, plus one SFTP channel and one upload handle per active transfer.

There is no global mutable session registry, so adding nodes is linear; nothing
coordinates across them on the terminal data path.
