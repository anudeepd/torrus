<p align="center">
  <img src="https://raw.githubusercontent.com/anudeepd/torrus/main/assets/logo.svg" alt="Torrus" width="120"/>
</p>

<h1 align="center">Torrus</h1>

<p align="center">A web-based SSH terminal that works behind any reverse proxy.</p>

Torrus is a single Rust binary that serves a React/xterm.js terminal, SFTP
browser, and chunked upload client. The server speaks Socket.IO and HTTP, so the
frontend works through ordinary reverse proxies without a special transport.

## Features

- Web SSH terminal with full xterm.js emulation, WebGL rendering, programming
  ligatures, and inline SIXEL/iTerm images.
- Tabs, split panes, clone/duplicate, resize, and interrupt with Ctrl+C priority.
- Server-owned sessions: reloading or reconnecting a tab replays only the bytes
  the terminal has not drawn.
- Multiple clients can attach to the same session and all receive output.
- Optional tmux persistence when the remote host has tmux (`TORRUS_TMUX=off`
  disables it).
- SFTP browse, list, inline and streaming download, bulk ZIP download, upload,
  delete, rename, mkdir, chmod, and chown.
- Resumable chunked uploads with byte-range accounting, duplicate-window
  tolerance, hidden staging files, and atomic publish.
- SSH auth with password, SSH agent, private key files, and OpenSSH
  certificates. OpenSSH `~/.ssh/config` aliases, ports, and identity files are
  honoured.
- Restart-survivable sessions for key/agent auth. Passwords are never persisted.
- Trust-on-first-use host keys, strict mode, hashed/wildcard `known_hosts`, and
  host-key-change detection.
- Private, loopback, link-local, CGNAT, and cloud-metadata targets are blocked
  by default, including DNS names resolved to those addresses.
- Bounded sessions, input queues, replay buffers, uploads, and socket buffers.
- TLS, security headers, CSP nonce, immutable asset caching, health checks,
  Prometheus metrics, graceful shutdown, and optional file logging.
- Bearer-token agent API (`/api/v1`) with create, input, output, resize,
  interrupt, capture, wait, delete, and a lifecycle SSE stream.
- Embedded LDAP authentication, compiled into release builds and wheels: login
  form, signed session cookies, Basic auth for CLI clients, allowlist or group
  checks, and in-process authentication. There is no LDAP sidecar or proxy hop.
- LDAP admin console for allowlist policy, users, live sessions, interrupt,
  kick, and the persistent terminal/SFTP audit trail. Set
  `TORRUS_ADMIN_USERS=alice,bob` in addition to the LDAP config.
- Trusted reverse-proxy header authentication for deployments where another
  proxy already authenticates users. The header is accepted only from configured
  peer CIDRs.

## Quick start

Build the frontend and the release binary:

```bash
make build
```

Or build each part directly:

```bash
cd frontend
npm ci
npm run build
cd ../rust
cargo build --release -p torrus
```

Run it:

```bash
./rust/target/release/torrus serve
```

On Windows, use the native commands instead of `make`:

```powershell
cd frontend
npm ci
npm run build
cd ..
cargo build --release --features ldap -p torrus --manifest-path rust/Cargo.toml
.\rust\target\release\torrus.exe serve --no-browser
```

Windows uses Pageant for SSH-agent authentication and falls back to identity
files or a password. Linux, macOS, and Windows are all first-class release
targets.

This opens the terminal in your browser. Useful flags:

```bash
torrus serve --host 0.0.0.0 --port 8080 --no-browser
torrus serve --ssl-keyfile key.pem --ssl-certfile cert.pem
torrus serve --log-file /var/log/torrus.log
```

Pass `--ssl-keyfile` and `--ssl-certfile` together to serve HTTPS directly.
When TLS ends at a reverse proxy, run Torrus over its private HTTP hop.

## LDAP authentication

Build Torrus with the embedded ldapgate middleware and point it at a
LDAPGate-compatible YAML file:

```bash
cargo build --release -p torrus --features ldap
./rust/target/release/torrus serve \
  --ldap-config /etc/torrus/ldapgate.yaml
```

The file uses the same `ldap:` and `proxy:` sections as LDAPGate. Torrus fills
in its own app name and cookie name, and keeps `/healthz`, `/metrics`, and
`/api/v1` reachable without a browser session.

Browsers get a login form and a signed session cookie. Scripts and WebDAV-style
clients can use HTTP Basic credentials.

Set `TORRUS_ADMIN_USERS` to a comma-separated list of LDAP usernames to enable
the admin console. The console manages the allowlist, lists live sessions, and
can interrupt or kick them. Policy writes are atomic, keep bounded backups, and
apply to new logins without a restart. Disabled users persist in a sidecar file,
and disabling an LDAP identity revokes its cookies and closes its tabs. When Torrus sits behind a TLS proxy, set
`proxy.secure_cookies: true` and list the proxy in `proxy.trusted_proxies` so
`X-Forwarded-Proto: https` is trusted. For plain-HTTP development only, set
`secure_cookies: false`.

The console also exposes the SQLite audit trail: terminal commands, SFTP
downloads and mutations, uploads, activity filters, retention counts, and purge.
The database path is `TORRUS_AUDIT_DB`, defaulting to
`$XDG_DATA_HOME/torrus/audit.db`. Open admin consoles receive live refresh
events after policy and session actions.

For deployments where a reverse proxy authenticates users, skip LDAP and use
trusted headers:

```bash
torrus serve --trusted-auth-proxy 127.0.0.1/32 \
  --user-header X-Forwarded-User --require-auth
```

Only a direct peer inside the listed CIDR can supply the header, and the proxy
must overwrite it. Embedded LDAP wins if both sources are configured. This mode
also requires `--features ldap`; the default binary fails closed when the flag or
its environment variables are set.

## Wheel packaging

Torrus also builds as a pip wheel that carries the same native binary. The wheel
has no Python runtime dependencies; `pip install` puts `torrus` on PATH.

```bash
make wheel
pip install dist/torrus-*.whl
torrus serve
```

The wheel is platform-specific, because it contains the compiled binary. Build
it on each target platform, or use the release artifacts for Linux, macOS, and
Windows. Every release publishes both the standalone binary and the wheel for
each target. `make
install-smoke` installs a built wheel into a throwaway venv and checks the CLI,
`/healthz`, and the embedded frontend.

LDAP is compiled into the wheel. `make wheel` builds with `--features ldap`
(set in `[tool.maturin]`), and the YAML config activates authentication at
runtime. There is no plain wheel target and no `ldapgate` wheel to install
alongside it.

## Connecting to private hosts

Torrus refuses targets that are not publicly routable by default. Set
`TORRUS_ALLOW_PRIVATE_HOSTS=true` when the machines you connect to are on your
LAN:

```bash
TORRUS_ALLOW_PRIVATE_HOSTS=true torrus serve
```

A refused connection reports that private, loopback, link-local, and shared
(CGNAT) addresses are not allowed. This keeps the web UI from being used as an
SSH pivot into the network Torrus runs in.

## Configuration

Every setting is an environment variable. The full table is in
[rust/README.md](rust/README.md#configuration). Common options:

| Variable | Default | Purpose |
|---|---|---|
| `TORRUS_HOST` | `127.0.0.1` | Bind address. |
| `TORRUS_PORT` | `8080` | Bind port. |
| `TORRUS_LOG_FILE` | *(empty)* | Append application logs to a file. |
| `TORRUS_SSH_HOST_KEY_POLICY` | `accept-new` | `strict` also refuses unknown hosts. |
| `TORRUS_SSH_KNOWN_HOSTS` | XDG state | Trust-on-first-use host-key store. |
| `TORRUS_ALLOW_PRIVATE_HOSTS` | `false` | Allow LAN, loopback, and CGNAT targets. |
| `TORRUS_MAX_SSH_SESSIONS` | `1024` | Live shells per process. |
| `TORRUS_REPLAY_BYTES` | `65536` | Per-session replay window. |
| `TORRUS_IDLE_TIMEOUT` | `14400` | Seconds before a detached, silent session is reaped. |
| `TORRUS_SSH_AGENT` | `true` | Try the local SSH agent for outbound auth. |
| `TORRUS_SSH_IDENTITY` | `~/.ssh/id_ed25519,id_ecdsa,id_rsa` | Key files tried after password/agent. |
| `TORRUS_SSH_CONFIG` | `~/.ssh/config` | Host aliases, ports, and `IdentityFile`. |
| `TORRUS_API_TOKEN` | *(empty)* | Enable the bearer-token agent API. |

Host keys are recorded on first use and refused if they later change. Remove a
stale entry from the store above if a host key legitimately changed.

## Agent API

Set `TORRUS_API_TOKEN` to enable `/api/v1`. Without it, those routes return 404.
Every request needs `Authorization: Bearer <token>`.

```bash
export TORRUS_API_TOKEN=change-me

curl -s http://127.0.0.1:8080/api/v1/sessions \
  -H "Authorization: Bearer $TORRUS_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"host":"example.com","port":22,"username":"alice","password":"...","cols":120,"rows":40,"capture":true}'
```

The response contains `session_id`, `tab_id`, and `stream_id`. Use
`/api/v1/sessions/{session}/{tab}/output?offset=0` to read base64 output,
`/input` to write, `/capture` for a plain-text screen snapshot, and `/wait` to
block until output arrives. `/api/v1/events` streams lifecycle events over SSE.

## Development

Requirements: Rust 1.94+, Node 22+, and `curl`/`nc` for the end-to-end suite.

```bash
make test          # Rust and frontend tests
make lint          # cargo fmt/clippy and ESLint
make check         # lint, tests, and committed-bundle freshness
```

The end-to-end suite starts the real binary and a disposable SSH server:

```bash
bash rust/scripts/e2e.sh
```

For a real browser run, install Playwright once and use the confirmation script:

```bash
npm install --no-save playwright
SCREENSHOT_DIR=rust/docs node rust/scripts/browser-confirm.mjs http://127.0.0.1:18110 12340
```

It fills the actual React form, connects with a password and with key auth,
waits for terminal output, checks for page/console errors, and writes
screenshots.

## Current scope

Per-web-user SSH keys and quotas (the account model), ProxyJump/ProxyCommand,
port forwarding, application-level per-IP throttling, server-side layout sync,
shell integration/notifications, and HA/session migration are still ahead.
LDAP, the admin console, the audit trail, and trusted-proxy authentication
require `--features ldap`; without that feature, the related flags fail closed
rather than silently serving unauthenticated terminals.

ProxyJump/ProxyCommand, port forwarding, application-level per-IP throttling,
server-side layout sync, shell integration/notifications, and HA/session
migration are also future work.

## License

MIT
