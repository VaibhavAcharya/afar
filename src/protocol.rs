use anyhow::{Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ALPN: &[u8] = b"afar/1";
pub const TOKEN_LEN: usize = 32;

pub const CLOSE_REJECTED: u32 = 1;
pub const CLOSE_SESSION_ENDED: u32 = 2;
pub const CLOSE_REPLACED: u32 = 3;

const MAX_SERVER_PAYLOAD: usize = 16 * 1024 * 1024;
const MAX_CLIENT_PAYLOAD: usize = 1024 * 1024;
const HELLO_PAYLOAD: usize = TOKEN_LEN + 4;

const TAG_HELLO: u8 = 1;
const TAG_INPUT: u8 = 2;
const TAG_RESIZE: u8 = 3;
const TAG_ACK: u8 = 4;
const TAG_QUIT: u8 = 5;
const TAG_FRAME: u8 = 16;
const TAG_EXIT: u8 = 17;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMessage {
    Hello {
        token: [u8; TOKEN_LEN],
        rows: u16,
        cols: u16,
    },
    Input(Vec<u8>),
    Resize {
        rows: u16,
        cols: u16,
    },
    Ack(u64),
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMessage {
    Frame { seq: u64, data: Vec<u8> },
    Exit,
}

impl ClientMessage {
    pub async fn write<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<()> {
        match self {
            Self::Hello { token, rows, cols } => {
                let mut payload = token.to_vec();
                payload.extend_from_slice(&rows.to_be_bytes());
                payload.extend_from_slice(&cols.to_be_bytes());
                write_packet(writer, TAG_HELLO, &payload).await
            }
            Self::Input(data) => write_packet(writer, TAG_INPUT, data).await,
            Self::Resize { rows, cols } => {
                let mut payload = rows.to_be_bytes().to_vec();
                payload.extend_from_slice(&cols.to_be_bytes());
                write_packet(writer, TAG_RESIZE, &payload).await
            }
            Self::Ack(seq) => write_packet(writer, TAG_ACK, &seq.to_be_bytes()).await,
            Self::Quit => write_packet(writer, TAG_QUIT, &[]).await,
        }
    }

    pub async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self> {
        Self::read_limited(reader, MAX_CLIENT_PAYLOAD).await
    }

    pub async fn read_hello<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self> {
        Self::read_limited(reader, HELLO_PAYLOAD).await
    }

    async fn read_limited<R: AsyncRead + Unpin>(reader: &mut R, limit: usize) -> Result<Self> {
        let (tag, payload) = read_packet(reader, limit).await?;
        match tag {
            TAG_HELLO if payload.len() == HELLO_PAYLOAD => {
                let mut token = [0u8; TOKEN_LEN];
                token.copy_from_slice(&payload[..TOKEN_LEN]);
                Ok(Self::Hello {
                    token,
                    rows: read_u16(&payload[TOKEN_LEN..]),
                    cols: read_u16(&payload[TOKEN_LEN + 2..]),
                })
            }
            TAG_INPUT => Ok(Self::Input(payload)),
            TAG_RESIZE if payload.len() == 4 => Ok(Self::Resize {
                rows: read_u16(&payload),
                cols: read_u16(&payload[2..]),
            }),
            TAG_ACK if payload.len() == 8 => Ok(Self::Ack(read_u64(&payload))),
            TAG_QUIT if payload.is_empty() => Ok(Self::Quit),
            _ => bail!("invalid client message with tag {tag}"),
        }
    }
}

impl ServerMessage {
    pub async fn write<W: AsyncWrite + Unpin>(&self, writer: &mut W) -> Result<()> {
        match self {
            Self::Frame { seq, data } => {
                let mut payload = seq.to_be_bytes().to_vec();
                payload.extend_from_slice(data);
                write_packet(writer, TAG_FRAME, &payload).await
            }
            Self::Exit => write_packet(writer, TAG_EXIT, &[]).await,
        }
    }

    pub async fn read<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Self> {
        let (tag, payload) = read_packet(reader, MAX_SERVER_PAYLOAD).await?;
        match tag {
            TAG_FRAME if payload.len() >= 8 => Ok(Self::Frame {
                seq: read_u64(&payload),
                data: payload[8..].to_vec(),
            }),
            TAG_EXIT if payload.is_empty() => Ok(Self::Exit),
            _ => bail!("invalid server message with tag {tag}"),
        }
    }
}

async fn write_packet<W: AsyncWrite + Unpin>(
    writer: &mut W,
    tag: u8,
    payload: &[u8],
) -> Result<()> {
    let mut packet = Vec::with_capacity(5 + payload.len());
    packet.push(tag);
    packet.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    packet.extend_from_slice(payload);
    writer.write_all(&packet).await?;
    Ok(())
}

async fn read_packet<R: AsyncRead + Unpin>(reader: &mut R, limit: usize) -> Result<(u8, Vec<u8>)> {
    let tag = reader.read_u8().await?;
    let len = reader.read_u32().await? as usize;
    if len > limit {
        bail!("payload of {len} bytes is too large");
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok((tag, payload))
}

fn read_u16(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn read_u64(bytes: &[u8]) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&bytes[..8]);
    u64::from_be_bytes(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn client_messages_round_trip() {
        let messages = [
            ClientMessage::Hello {
                token: [7u8; TOKEN_LEN],
                rows: 24,
                cols: 80,
            },
            ClientMessage::Input(b"ls -la\r".to_vec()),
            ClientMessage::Resize {
                rows: 50,
                cols: 200,
            },
            ClientMessage::Ack(u64::MAX),
            ClientMessage::Quit,
        ];
        let mut wire = Vec::new();
        for message in &messages {
            message.write(&mut wire).await.unwrap();
        }
        let mut reader = wire.as_slice();
        for message in &messages {
            assert_eq!(&ClientMessage::read(&mut reader).await.unwrap(), message);
        }
    }

    #[tokio::test]
    async fn server_messages_round_trip() {
        let messages = [
            ServerMessage::Frame {
                seq: 42,
                data: b"\x1b[2Jhello".to_vec(),
            },
            ServerMessage::Exit,
        ];
        let mut wire = Vec::new();
        for message in &messages {
            message.write(&mut wire).await.unwrap();
        }
        let mut reader = wire.as_slice();
        for message in &messages {
            assert_eq!(&ServerMessage::read(&mut reader).await.unwrap(), message);
        }
    }

    #[tokio::test]
    async fn rejects_oversized_and_unknown_packets() {
        let oversized = [TAG_INPUT, 0xff, 0xff, 0xff, 0xff];
        assert!(
            ClientMessage::read(&mut oversized.as_slice())
                .await
                .is_err()
        );

        let mut input_as_hello = Vec::new();
        ClientMessage::Input(vec![0u8; HELLO_PAYLOAD + 1])
            .write(&mut input_as_hello)
            .await
            .unwrap();
        assert!(
            ClientMessage::read_hello(&mut input_as_hello.as_slice())
                .await
                .is_err()
        );

        let unknown = [99u8, 0, 0, 0, 0];
        assert!(ClientMessage::read(&mut unknown.as_slice()).await.is_err());
        assert!(ServerMessage::read(&mut unknown.as_slice()).await.is_err());
    }
}
