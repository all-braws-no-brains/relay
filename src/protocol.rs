use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Newline-delimited JSON client commands. The optional registration token is
/// omitted by legacy clients when server-side authentication is disabled.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientFrame {
    Register {
        peer_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    Send {
        to: String,
        payload: String,
    },
    Broadcast {
        payload: String,
    },
    JoinRoom {
        room: String,
    },
    LeaveRoom {
        room: String,
    },
    PublishRoom {
        room: String,
        payload: String,
    },
    ListRooms,
    Ping,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct RoomPresence {
    pub name: String,
    pub members: Vec<String>,
}

/// Newline-delimited JSON server responses.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    Registered {
        peer_id: String,
    },
    Message {
        from: String,
        payload: String,
    },
    RoomJoined {
        room: String,
    },
    RoomLeft {
        room: String,
    },
    RoomMessage {
        room: String,
        from: String,
        payload: String,
    },
    Rooms {
        rooms: Vec<RoomPresence>,
    },
    Error {
        message: String,
    },
    Pong,
}

pub async fn read_client_frame<R>(reader: &mut R) -> std::io::Result<Option<ClientFrame>>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

pub async fn read_server_frame<R>(reader: &mut R) -> std::io::Result<Option<ServerFrame>>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

pub async fn write_client_frame<W>(writer: &mut W, frame: &ClientFrame) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_json_line(writer, frame).await
}

pub(crate) async fn write_server_frame<W>(
    writer: &mut W,
    frame: &ServerFrame,
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_json_line(writer, frame).await
}

async fn write_json_line<W, T>(writer: &mut W, value: &T) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut encoded = serde_json::to_vec(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    encoded.push(b'\n');
    writer.write_all(&encoded).await?;
    writer.flush().await
}
