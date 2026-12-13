use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use crate::bootstrap::SessionInfo;
use crate::escape::EscapeFilter;
use crate::protocol::{
    CLOSE_REJECTED, CLOSE_REPLACED, CLOSE_SESSION_ENDED, ClientMessage, ServerMessage,
};
use crate::terminal::{DEFAULT_COLS, DEFAULT_ROWS, RESET_INPUT_MODES};
use crate::tls::{self, SERVER_NAME};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const STDIN_READ_SIZE: usize = 4096;
const STDIN_QUEUE: usize = 64;

const ENTER_SCREEN: &[u8] = b"\x1b[?1049h\x1b[H\x1b[2J";
const LEAVE_SCREEN: &[u8] = b"\x1b[?2004l\x1b[?1l\x1b>\x1b[?25h\x1b[m\x1b[?1049l";
const BEGIN_SYNCHRONIZED_UPDATE: &[u8] = b"\x1b[?2026h";
const END_SYNCHRONIZED_UPDATE: &[u8] = b"\x1b[?2026l";
const RECONNECTING_NOTICE: &[u8] =
    b"\x1b7\x1b[H\x1b[m\x1b[7m afar: connection lost, reconnecting. Press Ctrl-^ then . to quit. \x1b[m\x1b8";

#[derive(Debug, PartialEq, Eq)]
pub enum Ending {
    SessionEnded,
    Quit,
    QuitWhileOffline,
    Replaced,
}

enum Outcome {
    Ended(Ending),
    Rejected,
    ConnectionLost,
}

pub async fn run(mut info: SessionInfo) -> Result<Ending> {
    let _screen = ScreenGuard::enter()?;
    let mut link = Link::connect(&info).await.with_context(|| {
        format!(
            "cannot reach the afar server over UDP at {}, check that a firewall allows this port",
            list(&info.addresses)
        )
    })?;
    info.addresses = vec![link.address];

    let mut stdin = spawn_stdin_reader();
    let mut resized = signal(SignalKind::window_change())?;
    let mut escape = EscapeFilter::default();

    loop {
        match link.run(&mut stdin, &mut resized, &mut escape).await {
            Outcome::Ended(ending) => return Ok(ending),
            Outcome::Rejected => bail!("the server rejected this client"),
            Outcome::ConnectionLost => {}
        }
        link = loop {
            write_stdout(RECONNECTING_NOTICE)?;
            if quit_requested_within(RETRY_INTERVAL, &mut stdin, &mut escape).await {
                return Ok(Ending::QuitWhileOffline);
            }
            if let Ok(link) = Link::connect(&info).await {
                break link;
            }
        };
    }
}

struct Link {
    _endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    address: SocketAddr,
    send: quinn::SendStream,
    messages: mpsc::Receiver<ServerMessage>,
}

impl Link {
    async fn connect(info: &SessionInfo) -> Result<Self> {
        let mut last_error = anyhow!("no server address");
        for &address in &info.addresses {
            match Self::connect_to(address, info).await {
                Ok(link) => return Ok(link),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    async fn connect_to(address: SocketAddr, info: &SessionInfo) -> Result<Self> {
        let local: SocketAddr = if address.is_ipv6() {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        };
        let mut endpoint = quinn::Endpoint::client(local)?;
        endpoint.set_default_client_config(tls::client_config(info.fingerprint)?);

        let connection =
            timeout(CONNECT_TIMEOUT, endpoint.connect(address, SERVER_NAME)?).await??;
        let (mut send, mut recv) = connection.open_bi().await?;
        let (rows, cols) = terminal_size();
        ClientMessage::Hello {
            token: info.token,
            rows,
            cols,
        }
        .write(&mut send)
        .await?;

        let (messages_tx, messages) = mpsc::channel(1);
        tokio::spawn(async move {
            while let Ok(message) = ServerMessage::read(&mut recv).await {
                if messages_tx.send(message).await.is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            _endpoint: endpoint,
            connection,
            address,
            send,
            messages,
        })
    }

    async fn run(
        mut self,
        stdin: &mut mpsc::Receiver<Vec<u8>>,
        resized: &mut Signal,
        escape: &mut EscapeFilter,
    ) -> Outcome {
        loop {
            let sent = tokio::select! {
                message = self.messages.recv() => match message {
                    None => return self.closed_outcome().await,
                    Some(ServerMessage::Exit) => return Outcome::Ended(Ending::SessionEnded),
                    Some(ServerMessage::Frame { seq, data }) => {
                        if draw_frame(&data).is_err() {
                            return self.quit().await;
                        }
                        ClientMessage::Ack(seq).write(&mut self.send).await
                    }
                },
                bytes = stdin.recv() => {
                    let Some(bytes) = bytes else {
                        return self.quit().await;
                    };
                    let filtered = escape.feed(&bytes);
                    let sent = if filtered.input.is_empty() {
                        Ok(())
                    } else {
                        ClientMessage::Input(filtered.input).write(&mut self.send).await
                    };
                    if filtered.quit {
                        return self.quit().await;
                    }
                    sent
                }
                _ = resized.recv() => {
                    let (rows, cols) = terminal_size();
                    ClientMessage::Resize { rows, cols }.write(&mut self.send).await
                }
            };
            if sent.is_err() {
                return self.closed_outcome().await;
            }
        }
    }

    async fn quit(mut self) -> Outcome {
        let told_server = ClientMessage::Quit.write(&mut self.send).await.is_ok()
            && self.send.finish().is_ok()
            && timeout(CLOSE_TIMEOUT, self.connection.closed())
                .await
                .is_ok();
        Outcome::Ended(if told_server {
            Ending::Quit
        } else {
            Ending::QuitWhileOffline
        })
    }

    async fn closed_outcome(self) -> Outcome {
        let Ok(quinn::ConnectionError::ApplicationClosed(close)) =
            timeout(CLOSE_TIMEOUT, self.connection.closed()).await
        else {
            return Outcome::ConnectionLost;
        };
        let code = close.error_code;
        if code == quinn::VarInt::from_u32(CLOSE_SESSION_ENDED) {
            Outcome::Ended(Ending::SessionEnded)
        } else if code == quinn::VarInt::from_u32(CLOSE_REPLACED) {
            Outcome::Ended(Ending::Replaced)
        } else if code == quinn::VarInt::from_u32(CLOSE_REJECTED) {
            Outcome::Rejected
        } else {
            Outcome::ConnectionLost
        }
    }
}

async fn quit_requested_within(
    duration: Duration,
    stdin: &mut mpsc::Receiver<Vec<u8>>,
    escape: &mut EscapeFilter,
) -> bool {
    let wait = sleep(duration);
    tokio::pin!(wait);
    loop {
        tokio::select! {
            () = &mut wait => return false,
            bytes = stdin.recv() => match bytes {
                None => return true,
                Some(bytes) => {
                    if escape.feed(&bytes).quit {
                        return true;
                    }
                }
            }
        }
    }
}

fn spawn_stdin_reader() -> mpsc::Receiver<Vec<u8>> {
    let (bytes_tx, bytes) = mpsc::channel(STDIN_QUEUE);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = [0u8; STDIN_READ_SIZE];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(len) => {
                    if bytes_tx.blocking_send(buffer[..len].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    bytes
}

fn list(addresses: &[SocketAddr]) -> String {
    addresses
        .iter()
        .map(SocketAddr::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn terminal_size() -> (u16, u16) {
    match crossterm::terminal::size() {
        Ok((cols, rows)) if cols > 0 && rows > 0 => (rows, cols),
        _ => (DEFAULT_ROWS, DEFAULT_COLS),
    }
}

fn draw_frame(data: &[u8]) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(BEGIN_SYNCHRONIZED_UPDATE)?;
    stdout.write_all(data)?;
    stdout.write_all(END_SYNCHRONIZED_UPDATE)?;
    stdout.flush()
}

fn write_stdout(bytes: &[u8]) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()
}

struct ScreenGuard;

impl ScreenGuard {
    fn enter() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        let guard = Self;
        write_stdout(ENTER_SCREEN)?;
        Ok(guard)
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let _ = write_stdout(RESET_INPUT_MODES.as_bytes());
        let _ = write_stdout(LEAVE_SCREEN);
        let _ = crossterm::terminal::disable_raw_mode();
    }
}
