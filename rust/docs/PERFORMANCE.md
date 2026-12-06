# Performance notes

All numbers below are from a macOS arm64 machine, loopback networking, release
build (`lto = "fat"`, `codegen-units = 1`), with the included
`examples/mock_ssh.rs` server. They are sanity checks for the rewrite, not
promises about a particular WAN or a particular remote host.

## Idle memory

Command:

```bash
TORRUS_SSH_KNOWN_HOSTS=/tmp/kh TORRUS_ALLOW_PRIVATE_HOSTS=true \
  ./target/release/torrus serve --no-browser --port 18090 &
ps -o rss= -p $!
```

| Build | RSS |
|---|---:|
| Rust release, no sessions | 4,896 KiB (~4.78 MiB) |
| Python 0.2.66, no sessions | 74,368 KiB (~72.6 MiB) |

Both were measured one second after startup, before any browser connected. The
Rust binary embeds the frontend; the Python process had already imported
FastAPI, Uvicorn, Socket.IO, Paramiko and the ASGI stack.

## Terminal throughput

`rust/scripts/throughput.mjs` sends one 1 MiB string through the browser-style
Socket.IO client, lets the mock SSH server echo it, and measures until the last
binary output byte arrives:

```bash
node rust/scripts/throughput.mjs http://127.0.0.1:18090 12270 1048576
```

| Build | 1 MiB echo | Throughput |
|---|---:|---:|
| Rust release | 0.014 s | 71.4 MiB/s (71–77 across runs) |
| Python 0.2.66 | 0.204 s | 4.9 MiB/s |

This exercises the whole path: Socket.IO framing, the session input queue, SSH
channel writes, the remote echo, SSH channel reads, the replay ring, and binary
Socket.IO output. The mock echoes synchronously and is not representative of a
real PTY's line discipline; the relative difference comes mostly from moving
off Paramiko's thread pool and the per-chunk `bytearray` copy.

## Per-session budget

| Structure | Bound |
|---|---|
| Replay ring | 64 KiB (`TORRUS_REPLAY_BYTES`) |
| Input queue | 1 MiB (`TORRUS_INPUT_QUEUE_BYTES`), 32 KiB chunks |
| SSH channel message buffer | 128 messages × up to 64 KiB, drained by the reader |
| Socket.IO outbound buffer | 128 packets; a slow client is disconnected and resumes from its offset |
| SFTP tab | one subsystem channel, request multiplexing |
| Upload session | one staging file handle, byte ranges, 32 MiB advertised window |

An idle shell retains the replay ring and empty queues, not a thread stack. The
heaviest steady-state cost is the SSH channel buffer while output is being
drained; it is bounded and the reader applies backpressure to the SSH transport.

## Micro-benchmarks

```bash
cargo bench -p torrus --bench buffers
```

| Operation | Result |
|---|---:|
| `OutputRing::append` (16-byte chunk, 10 KiB ring) | 28.1 ns/op |
| `RangeTracker::add` (random 2 KiB windows) | 11.2 ns/op |

The replay append cost is a retained-byte counter and a bounded trim check,
not copying: the chunk is kept as a `Bytes` reference and only sliced when it
falls out of the 64 KiB window.

## Why the shape is different

- **No blocking channel reads.** Paramiko needs a worker parked on each idle
  session read; the Rust reader is an async future.
- **Zero-copy output.** `bytes::Bytes` chunks are stored and sliced by
  reference. Replay and live emission share the same allocation.
- **Bounded everywhere.** Input, replay, socket output, sessions and uploads
  have explicit ceilings. A slow browser cannot grow server memory without
  bound; it is disconnected and resumes from its last drawn offset.
- **One SSH transport, many channels.** SFTP and upload traffic do not create
  another SSH connection; they open multiplexed channels on the tab's existing
  transport.
- **HTTP streaming.** Downloads, bulk ZIPs and uploads stream; the only full
  file in memory is the inline-download path, capped at 5 MiB by default.

## Comparison with local terminals (Ghostty / Rex)

These are **not the same layer**. Ghostty is a local GPU terminal: its number
includes terminal parsing and rendering. Rex is a local multiplexer server plus
an optional GUI client; the server number below has no GUI client attached.
Torrus is a remote SSH gateway; its number is the SSH → server → WebSocket path
with a Node Socket.IO client draining bytes, **not** xterm.js rendering in a
browser. Read this as an output-ingestion and footprint comparison, not a
rendered-frames score.

Environment: macOS 27.2.1 arm64, 256 MiB cached text payload (80-column lines),
three runs. Ghostty 1.4.0, Rex 1.0.1, Torrus release build with the mock SSH
server.

| Metric | Torrus | Ghostty 1.4.0 | Rex 1.0.1 |
|---|---:|---:|---:|
| Idle RSS | **4.9 MiB** (server) | 130.5 MiB (120.7 app + 9.8 login child) | 226.3 MiB (171.5 app + 54.8 server) |
| Peak RSS while streaming 256 MiB | **10.2 MiB** (server) | 172.9 MiB (app) | 358.6 MiB (238.2 app + 120.4 server) |
| 256 MiB output ingestion | **316–322 MiB/s** (server/WebSocket drain, no xterm) | 211–215 MiB/s (app, full render) | 247.8 MiB/s (app + server, full client) |
| Startup to ready/command | **11 ms** (`/healthz`) | 228–237 ms warm; 554 ms cold | 57 ms (server listening) |
| Install footprint | **11 MB binary** | 67 MB app (43 MB binary) | 114 MB app (35 MB binary) |

How each was measured:

- **Torrus**: `TORRUS_MOCK_STREAM_FILE=payload ./mock_ssh 12310`, then
  `node rust/scripts/stream.mjs http://127.0.0.1:18130 12310 268435456`.
  The mock SSH server streams the file on shell open; the Node client uses the
  frontend's Socket.IO client and drains binary events without xterm.js.
- **Ghostty**: `open -na Ghostty.app --args --initial-command=<script>`, where
  the script does `cat payload` and writes high-resolution timestamps around
  it. RSS is sampled from the `ghostty` process while the same script runs.
- **Rex, headless server**: `rex new` for a session, then three
  `rex run -s <id> --shell=none --wait -- /bin/sh -c 'cat payload'` runs.
  RSS is sampled from the Rex server process; the GUI client is closed.
  Throughput: 353–371 MiB/s, peak 116.4 MiB.
- **Rex, app attached**: launch `/Applications/Rex.app`, then run the same
  `rex run --wait` command against its session and sample both the `Rex` app
  and `rex server` processes. Throughput: 247.8 MiB/s; peak app 238.2 MiB plus
  server 120.4 MiB.

Interpretation: Torrus’s server pipeline is the fastest of the three on raw
output ingestion, but it does no terminal emulation; Ghostty and Rex are
rendering their client surfaces. With a GUI attached, Rex is 247.8 MiB/s and
Ghostty 211–215 MiB/s, while Torrus’s server is 316–322 MiB/s with no xterm
client. Torrus uses roughly a tenth of the memory of the headless Rex server
and starts about five times faster; a browser xterm.js client will add its own
rendering CPU and tab memory, which this table does not include. Ghostty remains
the better local rendering experience because it is a native GPU terminal;
that is outside Torrus’s job.
