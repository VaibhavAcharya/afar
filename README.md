# afar

afar is a remote shell that keeps your session when the network drops. It is meant as a successor to [mosh](https://mosh.org) and is written in Rust.

`afar` logs in with ssh and then moves the session to QUIC. The server keeps the terminal screen in memory and sends only the rows that changed. On a slow link it skips old frames and sends the newest screen. When the network drops or the laptop sleeps, the client reconnects to the same session.

Status: early. The tests pass on macOS, against a server on localhost. I have not tested Linux or a connection between two machines.

## Install

You need Rust. Run this on both machines:

```sh
cargo install --git https://github.com/VaibhavAcharya/afar
```

## Usage

```sh
afar user@host
```

The server listens on the first free UDP port between 60000 and 61000. This is the range mosh uses, so a firewall rule made for mosh works here too.

```sh
afar --ssh "ssh -p 2222" user@host                    # how to reach the host
afar --server "~/.cargo/bin/afar server" user@host    # where afar is on the host
afar --server "afar server --port 60001" user@host    # one fixed UDP port
```

`Ctrl-^` then `.` closes the session. `Ctrl-^` twice sends one `Ctrl-^`.

## How it works

```
 client                                     server
 ssh user@host -- afar server  --------->   bind a UDP port, make a certificate and a token
               <---------  AFAR CONNECT <ip> <port> <fingerprint> <token>
                                            detach from ssh, start the login shell in a pty
 QUIC connect, Hello(token, size)  ----->   check the token
 Input, Resize, Ack, Quit          ----->   pty
               <---------  Frame(seq, changed rows)
```

The fingerprint and the token travel over ssh. The client accepts only the certificate with that fingerprint, and the server accepts only that token.

The server sends at most one frame every 16 ms. It stops sending while the client has 2 frames it has not acknowledged. So a slow client gets fewer updates, and each update is larger.

The client reconnects by opening a new connection with the same token. The server gives that connection the session and sends the full screen.

## Not built yet

- Scrollback
- Local echo prediction
- Port and agent forwarding
- Clipboard, window title, hyperlinks, kitty keyboard and graphics
- TCP fallback for networks that block UDP
- A command to attach to a session after the client has exited
- Windows

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Try a session on one machine without ssh:

```sh
AFAR_SESSION="$(cargo run -- server)" cargo run -- connect
```

## License

[MIT](LICENSE)
