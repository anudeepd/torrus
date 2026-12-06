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
| Replay ring | 10 KiB (`TORRUS_REPLAY_BYTES`) |
| Input queue | 1 MiB (`TORRUS_INPUT_QUEUE_BYTES`), 32 KiB chunks |
| SSH channel message buffer | 128 messages × up to 32 KiB, drained by the reader |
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
| `OutputRing::append` (16-byte chunk, 10 KiB ring) | 45.3 ns/op |
| `RangeTracker::add` (random 2 KiB windows) | 12.2 ns/op |

The replay append cost is dominated by the bounded trim check, not copying:
the chunk is retained as a `Bytes` reference and only sliced when it falls out
of the 10 KiB window.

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
