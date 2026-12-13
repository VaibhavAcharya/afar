# afar

Read [README.md](README.md) first. It says what afar is, how the protocol works, what is not built yet, and which checks to run.

## Layout

| File | What it holds |
|---|---|
| `src/main.rs` | CLI and server daemonizing |
| `src/bootstrap.rs` | Runs ssh, parses the `AFAR CONNECT` line, picks the addresses to try |
| `src/tls.rs` | Certificate, fingerprint pinning, session token, QUIC settings |
| `src/protocol.rs` | Messages, wire format, close codes |
| `src/terminal.rs` | `vt100` emulator wrapper, frame rendering, replies to terminal queries |
| `src/sync.rs` | `FrameSync`: which frame to send next |
| `src/server.rs` | pty, session loop, connections |
| `src/client.rs` | Local terminal and reconnect loop |
| `src/escape.rs` | The `Ctrl-^` key |
| `tests/session.rs` | End-to-end tests against a server on localhost |
| `tests/containers/` | Scenarios against Linux containers with real ssh and `tc netem`, run with `run.sh` |

## Rules

- One binary runs on both sides. `afar server` is the remote side.
- Only `src/terminal.rs` calls the terminal emulator, so the emulator can be replaced.
- A protocol change that old clients or servers cannot read needs a new ALPN value. It is `afar/1` now.
- The server forks in `detach_from_parent`. Do not start a thread before that call.
