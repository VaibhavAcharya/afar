use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::{Instant, sleep_until, timeout};

use crate::bootstrap::Advertisement;
use crate::protocol::{
    CLOSE_REJECTED, CLOSE_REPLACED, CLOSE_SESSION_ENDED, ClientMessage, ServerMessage, TOKEN_LEN,
};
use crate::sync::FrameSync;
use crate::terminal::{DEFAULT_COLS, DEFAULT_ROWS, Terminal, clamp_size};
use crate::tls::{self, Identity};

pub const DEFAULT_PORT_RANGE: RangeInclusive<u16> = 60000..=61000;

const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const FIRST_CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
const EXIT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const PTY_READ_SIZE: usize = 8192;
const EVENT_QUEUE: usize = 64;
const MAX_UNAUTHENTICATED_CONNECTIONS: usize = 16;

pub struct Listener {
    socket: UdpSocket,
    identity: Identity,
    token: [u8; TOKEN_LEN],
}

impl Listener {
    pub fn bind(advertised_ip: Option<IpAddr>, ports: RangeInclusive<u16>) -> Result<Self> {
        let unspecified: IpAddr = match advertised_ip {
            Some(IpAddr::V6(_)) => Ipv6Addr::UNSPECIFIED.into(),
            _ => Ipv4Addr::UNSPECIFIED.into(),
        };
        let socket = ports
            .clone()
            .find_map(|port| UdpSocket::bind(SocketAddr::new(unspecified, port)).ok())
            .ok_or_else(|| {
                anyhow!(
                    "no free UDP port between {} and {}",
                    ports.start(),
                    ports.end()
                )
            })?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            identity: tls::generate_identity()?,
            token: tls::random_token()?,
        })
    }

    pub fn advertisement(&self, ip: Option<IpAddr>) -> Result<Advertisement> {
        Ok(Advertisement {
            ip,
            port: self.socket.local_addr()?.port(),
            fingerprint: self.identity.fingerprint,
            token: self.token,
        })
    }
}

pub fn parse_port_range(text: &str) -> Result<RangeInclusive<u16>> {
    let (low, high) = text.split_once(':').unwrap_or((text, text));
    let low: u16 = low.parse().context("invalid port")?;
    let high: u16 = high.parse().context("invalid port")?;
    if low > high {
        bail!("port range {low}:{high} is empty");
    }
    Ok(low..=high)
}

pub fn login_shell() -> CommandBuilder {
    let mut command = CommandBuilder::new_default_prog();
    command.env("TERM", "xterm-256color");
    command
}

enum Event {
    Output(Vec<u8>),
    Exited,
    Attached {
        id: u64,
        outbox: mpsc::UnboundedSender<ServerMessage>,
        rows: u16,
        cols: u16,
    },
    Client {
        id: u64,
        message: ClientMessage,
    },
    Detached {
        id: u64,
    },
}

pub async fn serve(listener: Listener, command: CommandBuilder) -> Result<()> {
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(tls::server_config(&listener.identity)?),
        listener.socket,
        Arc::new(quinn::TokioRuntime),
    )?;
    let (events_tx, events) = mpsc::channel(EVENT_QUEUE);
    let pty = Pty::spawn(command, events_tx.clone())?;

    tokio::spawn(accept_connections(
        endpoint.clone(),
        listener.token,
        events_tx,
    ));

    run_session(pty, events).await;

    let _ = timeout(EXIT_FLUSH_TIMEOUT, endpoint.wait_idle()).await;
    endpoint.close(CLOSE_SESSION_ENDED.into(), b"session ended");
    Ok(())
}

struct Pty {
    master: Box<dyn MasterPty + Send>,
    input: std::sync::mpsc::Sender<Vec<u8>>,
}

impl Pty {
    fn spawn(command: CommandBuilder, events: mpsc::Sender<Event>) -> Result<Self> {
        let pair = native_pty_system()
            .openpty(pty_size(DEFAULT_ROWS, DEFAULT_COLS))
            .map_err(|error| anyhow!("cannot open a pty: {error}"))?;
        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| anyhow!("cannot start the shell: {error}"))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| anyhow!("cannot read from the pty: {error}"))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|error| anyhow!("cannot write to the pty: {error}"))?;

        let output_events = events.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; PTY_READ_SIZE];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(len) => {
                        if output_events
                            .blocking_send(Event::Output(buffer[..len].to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = events.blocking_send(Event::Exited);
        });

        let (input, input_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for bytes in input_rx {
                if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            master: pair.master,
            input,
        })
    }

    fn write(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self.input.send(bytes);
        }
    }

    fn resize(&self, rows: u16, cols: u16) {
        let _ = self.master.resize(pty_size(rows, cols));
    }
}

fn pty_size(rows: u16, cols: u16) -> PtySize {
    let (rows, cols) = clamp_size(rows, cols);
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

async fn run_session(pty: Pty, mut events: mpsc::Receiver<Event>) {
    let mut terminal = Terminal::new(DEFAULT_ROWS, DEFAULT_COLS);
    let mut sync = FrameSync::new();
    let mut client: Option<(u64, mpsc::UnboundedSender<ServerMessage>)> = None;
    let mut dirty = false;
    let mut next_frame_at = Instant::now();
    let mut waiting_for_first_client = true;
    let first_client_deadline = Instant::now() + FIRST_CLIENT_TIMEOUT;

    loop {
        let frame_ready = dirty && client.is_some() && sync.can_send();
        tokio::select! {
            () = sleep_until(first_client_deadline), if waiting_for_first_client => break,
            event = events.recv() => match event {
                None | Some(Event::Exited) => break,
                Some(Event::Output(output)) => {
                    pty.write(terminal.process(&output));
                    dirty = true;
                }
                Some(Event::Attached { id, outbox, rows, cols }) => {
                    client = Some((id, outbox));
                    waiting_for_first_client = false;
                    terminal.resize(rows, cols);
                    pty.resize(rows, cols);
                    sync.reset();
                    dirty = true;
                }
                Some(Event::Detached { id }) => {
                    if client.as_ref().is_some_and(|(current, _)| *current == id) {
                        client = None;
                    }
                }
                Some(Event::Client { id, message }) => {
                    if client.as_ref().is_none_or(|(current, _)| *current != id) {
                        continue;
                    }
                    match message {
                        ClientMessage::Input(bytes) => pty.write(bytes),
                        ClientMessage::Resize { rows, cols } => {
                            terminal.resize(rows, cols);
                            pty.resize(rows, cols);
                            sync.reset();
                            dirty = true;
                        }
                        ClientMessage::Ack(seq) => sync.ack(seq),
                        ClientMessage::Quit => break,
                        ClientMessage::Hello { .. } => {}
                    }
                }
            },
            () = sleep_until(next_frame_at), if frame_ready => {
                dirty = false;
                if let Some((seq, data)) = sync.next_frame(terminal.screen()) {
                    next_frame_at = Instant::now() + FRAME_INTERVAL;
                    let delivered = client
                        .as_ref()
                        .is_some_and(|(_, outbox)| outbox.send(ServerMessage::Frame { seq, data }).is_ok());
                    if !delivered {
                        client = None;
                    }
                }
            }
        }
    }

    if let Some((_, outbox)) = client {
        let _ = outbox.send(ServerMessage::Exit);
    }
}

async fn accept_connections(
    endpoint: quinn::Endpoint,
    token: [u8; TOKEN_LEN],
    events: mpsc::Sender<Event>,
) {
    let unauthenticated = Arc::new(Semaphore::new(MAX_UNAUTHENTICATED_CONNECTIONS));
    let mut next_id = 0u64;
    while let Some(incoming) = endpoint.accept().await {
        let Ok(permit) = unauthenticated.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        next_id += 1;
        tokio::spawn(handle_connection(
            incoming,
            token,
            events.clone(),
            next_id,
            permit,
        ));
    }
}

async fn handle_connection(
    incoming: quinn::Incoming,
    token: [u8; TOKEN_LEN],
    events: mpsc::Sender<Event>,
    id: u64,
    unauthenticated: OwnedSemaphorePermit,
) {
    let Ok(Ok(connection)) = timeout(HELLO_TIMEOUT, incoming).await else {
        return;
    };
    let Ok(Ok((send, mut recv))) = timeout(HELLO_TIMEOUT, connection.accept_bi()).await else {
        connection.close(CLOSE_REJECTED.into(), b"no session stream");
        return;
    };
    let hello = timeout(HELLO_TIMEOUT, ClientMessage::read_hello(&mut recv)).await;
    let (rows, cols) = match hello {
        Ok(Ok(ClientMessage::Hello {
            token: offered,
            rows,
            cols,
        })) if tls::tokens_match(&offered, &token) => (rows, cols),
        _ => {
            connection.close(CLOSE_REJECTED.into(), b"authentication failed");
            return;
        }
    };
    drop(unauthenticated);

    let (outbox, outbox_rx) = mpsc::unbounded_channel();
    let attached = Event::Attached {
        id,
        outbox,
        rows,
        cols,
    };
    if events.send(attached).await.is_err() {
        return;
    }
    tokio::spawn(write_messages(connection, send, outbox_rx));

    while let Ok(message) = ClientMessage::read(&mut recv).await {
        if events.send(Event::Client { id, message }).await.is_err() {
            return;
        }
    }
    let _ = events.send(Event::Detached { id }).await;
}

async fn write_messages(
    connection: quinn::Connection,
    mut send: quinn::SendStream,
    mut outbox: mpsc::UnboundedReceiver<ServerMessage>,
) {
    let mut close_code = CLOSE_REPLACED;
    while let Some(message) = outbox.recv().await {
        if message.write(&mut send).await.is_err() {
            break;
        }
        if message == ServerMessage::Exit {
            close_code = CLOSE_SESSION_ENDED;
            let _ = send.finish();
            let _ = timeout(EXIT_FLUSH_TIMEOUT, send.stopped()).await;
            break;
        }
    }
    connection.close(close_code.into(), b"closed");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_port_ranges() {
        assert_eq!(parse_port_range("60000:61000").unwrap(), 60000..=61000);
        assert_eq!(parse_port_range("2222").unwrap(), 2222..=2222);
        assert!(parse_port_range("61000:60000").is_err());
        assert!(parse_port_range("abc").is_err());
    }
}
