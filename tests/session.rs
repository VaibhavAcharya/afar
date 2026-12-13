use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use afar::bootstrap::SessionInfo;
use afar::protocol::{CLOSE_REJECTED, CLOSE_REPLACED, ClientMessage, ServerMessage};
use afar::server::{self, Listener};
use afar::terminal::Terminal;
use afar::tls::{self, SERVER_NAME};
use portable_pty::CommandBuilder;
use tokio::time::timeout;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

struct TestClient {
    _endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    screen: Terminal,
}

impl TestClient {
    async fn connect(info: &SessionInfo, rows: u16, cols: u16) -> anyhow::Result<Self> {
        let local: SocketAddr = (Ipv4Addr::UNSPECIFIED, 0).into();
        let mut endpoint = quinn::Endpoint::client(local)?;
        endpoint.set_default_client_config(tls::client_config(info.fingerprint)?);
        let connection = endpoint.connect(info.addresses[0], SERVER_NAME)?.await?;
        let (mut send, recv) = connection.open_bi().await?;
        ClientMessage::Hello {
            token: info.token,
            rows,
            cols,
        }
        .write(&mut send)
        .await?;
        Ok(Self {
            _endpoint: endpoint,
            connection,
            send,
            recv,
            screen: Terminal::new(rows, cols),
        })
    }

    async fn next_message(&mut self) -> anyhow::Result<ServerMessage> {
        let message = timeout(STEP_TIMEOUT, ServerMessage::read(&mut self.recv)).await??;
        if let ServerMessage::Frame { seq, data } = &message {
            self.screen.process(data);
            ClientMessage::Ack(*seq).write(&mut self.send).await?;
        }
        Ok(message)
    }

    async fn close_code(&self) -> u32 {
        match timeout(STEP_TIMEOUT, self.connection.closed())
            .await
            .unwrap()
        {
            quinn::ConnectionError::ApplicationClosed(close) => {
                u32::try_from(close.error_code.into_inner()).unwrap()
            }
            other => panic!("expected the server to close the connection, got {other}"),
        }
    }

    async fn wait_for_text(&mut self, text: &str) {
        while !self.screen.screen().contents().contains(text) {
            self.next_message()
                .await
                .unwrap_or_else(|error| panic!("never saw {text:?} on screen: {error}"));
        }
    }

    async fn type_keys(&mut self, keys: &str) {
        ClientMessage::Input(keys.as_bytes().to_vec())
            .write(&mut self.send)
            .await
            .unwrap();
    }
}

fn start_server(script: &str) -> (SessionInfo, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let listener = Listener::bind(None, 0..=0).unwrap();
    let info = listener
        .advertisement(Some(Ipv4Addr::LOCALHOST.into()))
        .unwrap()
        .into_session("127.0.0.1")
        .unwrap();
    let mut command = CommandBuilder::new("/bin/sh");
    command.args(["-c", script]);
    command.env("TERM", "xterm-256color");
    (info, tokio::spawn(server::serve(listener, command)))
}

#[tokio::test(flavor = "multi_thread")]
async fn shows_output_forwards_input_and_ends_with_the_shell() {
    let (info, server) = start_server("echo ready; read line; echo \"got $line\"; read line");
    let mut client = TestClient::connect(&info, 24, 80).await.unwrap();

    client.wait_for_text("ready").await;
    client.type_keys("hello\r").await;
    client.wait_for_text("got hello").await;

    client.type_keys("\r").await;
    loop {
        if client.next_message().await.unwrap() == ServerMessage::Exit {
            break;
        }
    }
    timeout(STEP_TIMEOUT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnecting_client_gets_the_current_screen() {
    let (info, _server) = start_server("echo first; read line; echo second; read line");
    let mut first = TestClient::connect(&info, 24, 80).await.unwrap();
    first.wait_for_text("first").await;
    first.type_keys("\r").await;
    first.wait_for_text("second").await;
    drop(first);

    let mut second = TestClient::connect(&info, 24, 80).await.unwrap();
    second.wait_for_text("second").await;
    assert!(second.screen.screen().contents().contains("first"));
}

#[tokio::test(flavor = "multi_thread")]
async fn resize_reaches_the_shell() {
    let (info, _server) = start_server("read line; stty size; read line");
    let mut client = TestClient::connect(&info, 24, 80).await.unwrap();
    ClientMessage::Resize {
        rows: 40,
        cols: 120,
    }
    .write(&mut client.send)
    .await
    .unwrap();
    client.screen.resize(40, 120);
    client.type_keys("\r").await;
    client.wait_for_text("40 120").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn flood_of_output_ends_on_the_final_screen() {
    let (info, _server) = start_server(
        "i=0; while [ $i -lt 20000 ]; do echo line $i; i=$((i+1)); done; echo finished; read line",
    );
    let mut client = TestClient::connect(&info, 24, 80).await.unwrap();
    let mut frames = 0;
    while !client.screen.screen().contents().contains("finished") {
        client.next_message().await.unwrap();
        frames += 1;
    }
    assert!(frames < 2000, "expected frames to be skipped, got {frames}");
    assert!(client.screen.screen().contents().contains("line 19999"));
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_token_is_rejected() {
    let (mut info, _server) = start_server("echo secret; read line");
    info.token[0] ^= 1;
    let client = TestClient::connect(&info, 24, 80).await.unwrap();
    assert_eq!(client.close_code().await, CLOSE_REJECTED);
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_certificate_fingerprint_is_rejected() {
    let (mut info, _server) = start_server("echo secret; read line");
    info.fingerprint[0] ^= 1;
    assert!(TestClient::connect(&info, 24, 80).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn second_client_replaces_the_first() {
    let (info, _server) = start_server("echo shared; read line");
    let mut first = TestClient::connect(&info, 24, 80).await.unwrap();
    first.wait_for_text("shared").await;
    let mut second = TestClient::connect(&info, 24, 80).await.unwrap();
    second.wait_for_text("shared").await;
    assert_eq!(first.close_code().await, CLOSE_REPLACED);
}

#[tokio::test(flavor = "multi_thread")]
async fn quit_ends_the_session_on_the_server() {
    let (info, server) = start_server("echo waiting; read line");
    let mut client = TestClient::connect(&info, 24, 80).await.unwrap();
    client.wait_for_text("waiting").await;
    ClientMessage::Quit.write(&mut client.send).await.unwrap();
    timeout(STEP_TIMEOUT, server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_terminal_size_is_clamped() {
    let (info, _server) = start_server("read line; stty size; read line");
    let mut client = TestClient::connect(&info, u16::MAX, u16::MAX)
        .await
        .unwrap();
    client.type_keys("\r").await;
    client.wait_for_text("500 1000").await;
}
