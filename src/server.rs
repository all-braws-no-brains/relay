use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, BufReader},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use ring::digest::{digest, SHA256};
use rustls::{pki_types::PrivateKeyDer, ServerConfig};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader as TokioBufReader},
    net::TcpListener,
    sync::{mpsc, oneshot, watch, RwLock},
    task::JoinSet,
};
use tokio_rustls::TlsAcceptor;

use crate::{
    peer::{PeerHandle, PeerId},
    protocol::{write_server_frame, ClientFrame, RoomPresence, ServerFrame},
};

const OUTBOUND_CAPACITY: usize = 64;
const MAX_FRAME_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct TlsConfig {
    pub certificate_path: PathBuf,
    pub private_key_path: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct RelayConfig {
    pub max_connections: Option<usize>,
    pub tls: Option<TlsConfig>,
    pub auth_token: Option<String>,
}

#[derive(Clone)]
struct Shared {
    peers: Arc<RwLock<HashMap<PeerId, PeerHandle>>>,
    rooms: Arc<RwLock<HashMap<String, HashSet<PeerId>>>>,
    next_connection: Arc<AtomicU64>,
    max_connections: usize,
    auth_token_digest: Option<[u8; 32]>,
}

type BoxStream = Box<dyn AsyncReadWrite + Send + Unpin>;
trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T: AsyncRead + AsyncWrite> AsyncReadWrite for T {}

/// A bound relay listener. TLS and token authentication are opt-in.
pub struct RelayServer {
    listener: TcpListener,
    shared: Shared,
    tls_acceptor: Option<TlsAcceptor>,
}

impl RelayServer {
    pub async fn bind(addr: impl tokio::net::ToSocketAddrs) -> io::Result<Self> {
        Self::bind_with_limit(addr, 256).await
    }

    pub async fn bind_with_limit(
        addr: impl tokio::net::ToSocketAddrs,
        max_connections: usize,
    ) -> io::Result<Self> {
        Self::bind_with_config(
            addr,
            RelayConfig {
                max_connections: Some(max_connections),
                ..RelayConfig::default()
            },
        )
        .await
    }

    pub async fn bind_with_config(
        addr: impl tokio::net::ToSocketAddrs,
        config: RelayConfig,
    ) -> io::Result<Self> {
        let max_connections = config.max_connections.unwrap_or(256);
        if max_connections == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_connections must be greater than zero",
            ));
        }
        let tls_acceptor = config.tls.as_ref().map(load_tls_acceptor).transpose()?;
        if config
            .auth_token
            .as_ref()
            .is_some_and(|token| token.is_empty())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "auth token must not be empty",
            ));
        }
        let auth_token_digest = config.auth_token.as_deref().map(token_digest);
        let listener = TcpListener::bind(addr).await?;
        Ok(Self {
            listener,
            tls_acceptor,
            shared: Shared {
                peers: Arc::new(RwLock::new(HashMap::new())),
                rooms: Arc::new(RwLock::new(HashMap::new())),
                next_connection: Arc::new(AtomicU64::new(1)),
                max_connections,
                auth_token_digest,
            },
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Run until the supplied one-shot shutdown signal is received.
    pub async fn serve(self, shutdown: oneshot::Receiver<()>) -> io::Result<()> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut tasks = JoinSet::new();
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = self.listener.accept() => {
                    let (stream, addr) = accepted?;
                    if tasks.len() >= self.shared.max_connections {
                        let mut stream = stream;
                        let _ = write_server_frame(&mut stream, &ServerFrame::Error { message: "relay is at connection capacity".into() }).await;
                        continue;
                    }
                    let shared = self.shared.clone();
                    let rx = shutdown_rx.clone();
                    let tls = self.tls_acceptor.clone();
                    tasks.spawn(async move {
                        let boxed: BoxStream = if let Some(acceptor) = tls {
                            match acceptor.accept(stream).await {
                                Ok(tls_stream) => Box::new(tls_stream),
                                Err(err) => return Err(io::Error::other(format!("TLS handshake failed: {err}"))),
                            }
                        } else {
                            Box::new(stream)
                        };
                        handle_connection(boxed, addr, shared, rx).await
                    });
                }
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    match result {
                        Err(err) => eprintln!("connection task failed: {err}"),
                        Ok(Err(err)) => eprintln!("peer connection ended: {err}"),
                        Ok(Ok(())) => {}
                    }
                }
            }
        }
        let _ = shutdown_tx.send(true);
        while tasks.join_next().await.is_some() {}
        Ok(())
    }

    pub async fn peer_count(&self) -> usize {
        self.shared.peers.read().await.len()
    }
}

#[allow(deprecated)]
fn load_tls_acceptor(config: &TlsConfig) -> io::Result<TlsAcceptor> {
    let cert_file = File::open(&config.certificate_path)?;
    let certs =
        rustls_pemfile::certs(&mut BufReader::new(cert_file)).collect::<Result<Vec<_>, _>>()?;
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TLS certificate file contains no certificates",
        ));
    }
    let key_file = File::open(&config.private_key_path)?;
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut BufReader::new(key_file))?
        .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "TLS private-key file contains no key",
        )
    })?;
    let server_config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    Ok(TlsAcceptor::from(Arc::new(server_config)))
}

fn token_digest(token: &str) -> [u8; 32] {
    let hash = digest(&SHA256, token.as_bytes());
    let mut output = [0u8; 32];
    output.copy_from_slice(hash.as_ref());
    output
}

fn token_matches(expected: &[u8; 32], supplied: &str) -> bool {
    let actual = token_digest(supplied);
    expected.ct_eq(&actual).unwrap_u8() == 1
}

fn valid_room_name(room: &str) -> bool {
    !room.is_empty()
        && room.len() <= 64
        && room
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

async fn handle_connection(
    stream: BoxStream,
    addr: SocketAddr,
    shared: Shared,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = TokioBufReader::new(read_half);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<ServerFrame>(OUTBOUND_CAPACITY);
    let (writer_done_tx, mut writer_done_rx) = oneshot::channel();
    let writer_task = tokio::spawn(async move {
        let result = async {
            while let Some(frame) = outbound_rx.recv().await {
                write_server_frame(&mut write_half, &frame).await?;
            }
            Ok::<(), io::Error>(())
        }
        .await;
        let _ = writer_done_tx.send(result);
    });

    let mut registered: Option<(PeerId, u64)> = None;
    let result = loop {
        let line = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { break Ok(()); }
                continue;
            }
            read = read_bounded_line(&mut reader, MAX_FRAME_BYTES) => {
                match read? { Some(line) => line, None => break Ok(()) }
            }
            writer_result = &mut writer_done_rx => {
                break match writer_result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(io::Error::other("peer writer task stopped")),
                };
            }
        };

        let frame: ClientFrame = match serde_json::from_str(&line) {
            Ok(frame) => frame,
            Err(err) => {
                let _ = outbound_tx
                    .send(ServerFrame::Error {
                        message: format!("invalid frame: {err}"),
                    })
                    .await;
                break Ok(());
            }
        };

        match (registered.as_ref(), frame) {
            (None, ClientFrame::Register { peer_id, token }) => {
                if let Some(expected) = shared.auth_token_digest.as_ref() {
                    let Some(supplied) = token.as_deref() else {
                        let _ = outbound_tx.send(ServerFrame::Error { message: "authentication required: provide a bearer token at registration".into() }).await;
                        break Ok(());
                    };
                    if !token_matches(expected, supplied) {
                        let _ = outbound_tx
                            .send(ServerFrame::Error {
                                message: "authentication failed: invalid bearer token".into(),
                            })
                            .await;
                        break Ok(());
                    }
                }
                let id = match PeerId::parse(peer_id) {
                    Ok(id) => id,
                    Err(message) => {
                        let _ = outbound_tx
                            .send(ServerFrame::Error {
                                message: message.into(),
                            })
                            .await;
                        break Ok(());
                    }
                };
                let connection_id = shared.next_connection.fetch_add(1, Ordering::Relaxed);
                let mut peers = shared.peers.write().await;
                if peers.len() >= shared.max_connections {
                    drop(peers);
                    let _ = outbound_tx
                        .send(ServerFrame::Error {
                            message: "relay is at connection capacity".into(),
                        })
                        .await;
                    break Ok(());
                }
                if peers.contains_key(&id) {
                    drop(peers);
                    let _ = outbound_tx
                        .send(ServerFrame::Error {
                            message: format!("peer id '{id}' is already registered"),
                        })
                        .await;
                    break Ok(());
                }
                peers.insert(
                    id.clone(),
                    PeerHandle {
                        connection_id,
                        outbound: outbound_tx.clone(),
                    },
                );
                drop(peers);
                registered = Some((id.clone(), connection_id));
                let _ = outbound_tx
                    .send(ServerFrame::Registered {
                        peer_id: id.to_string(),
                    })
                    .await;
                eprintln!("peer {id} connected from {addr}");
            }
            (None, _) => {
                let _ = outbound_tx
                    .send(ServerFrame::Error {
                        message: "first frame must register a peer id".into(),
                    })
                    .await;
                break Ok(());
            }
            (Some((from, _)), ClientFrame::Send { to, payload }) => {
                let target_id = PeerId::parse(to.clone()).ok();
                let target = if let Some(id) = target_id {
                    shared.peers.read().await.get(&id).cloned()
                } else {
                    None
                };
                match target {
                    Some(peer) => {
                        if peer
                            .outbound
                            .send(ServerFrame::Message {
                                from: from.to_string(),
                                payload,
                            })
                            .await
                            .is_err()
                        {
                            let _ = outbound_tx
                                .send(ServerFrame::Error {
                                    message: "target peer is unavailable".into(),
                                })
                                .await;
                        }
                    }
                    None => {
                        let _ = outbound_tx
                            .send(ServerFrame::Error {
                                message: format!("unknown peer '{to}'"),
                            })
                            .await;
                    }
                }
            }
            (Some((from, _)), ClientFrame::Broadcast { payload }) => {
                let targets: Vec<_> = {
                    let peers = shared.peers.read().await;
                    peers
                        .iter()
                        .filter(|(id, _)| *id != from)
                        .map(|(_, peer)| peer.outbound.clone())
                        .collect()
                };
                for target in targets {
                    let _ = target
                        .send(ServerFrame::Message {
                            from: from.to_string(),
                            payload: payload.clone(),
                        })
                        .await;
                }
            }
            (Some((from, _)), ClientFrame::JoinRoom { room }) => {
                if !valid_room_name(&room) {
                    let _ = outbound_tx
                        .send(ServerFrame::Error {
                            message:
                                "room name must contain 1 to 64 ASCII letters, digits, '-' or '_'"
                                    .into(),
                        })
                        .await;
                    continue;
                }
                shared
                    .rooms
                    .write()
                    .await
                    .entry(room.clone())
                    .or_default()
                    .insert(from.clone());
                let _ = outbound_tx.send(ServerFrame::RoomJoined { room }).await;
            }
            (Some((from, _)), ClientFrame::LeaveRoom { room }) => {
                if !valid_room_name(&room) {
                    let _ = outbound_tx
                        .send(ServerFrame::Error {
                            message: "invalid room name".into(),
                        })
                        .await;
                    continue;
                }
                let mut rooms = shared.rooms.write().await;
                if let Some(members) = rooms.get_mut(&room) {
                    members.remove(from);
                    if members.is_empty() {
                        rooms.remove(&room);
                    }
                }
                drop(rooms);
                let _ = outbound_tx.send(ServerFrame::RoomLeft { room }).await;
            }
            (Some((from, _)), ClientFrame::PublishRoom { room, payload }) => {
                if !valid_room_name(&room) {
                    let _ = outbound_tx
                        .send(ServerFrame::Error {
                            message: "invalid room name".into(),
                        })
                        .await;
                    continue;
                }
                let member_ids = {
                    let rooms = shared.rooms.read().await;
                    rooms
                        .get(&room)
                        .filter(|members| members.contains(from))
                        .cloned()
                };
                let Some(member_ids) = member_ids else {
                    let _ = outbound_tx
                        .send(ServerFrame::Error {
                            message: format!("not a member of room '{room}'"),
                        })
                        .await;
                    continue;
                };
                let targets: Vec<_> = {
                    let peers = shared.peers.read().await;
                    member_ids
                        .iter()
                        .filter_map(|id| peers.get(id).map(|peer| peer.outbound.clone()))
                        .collect()
                };
                for target in targets {
                    let _ = target
                        .send(ServerFrame::RoomMessage {
                            room: room.clone(),
                            from: from.to_string(),
                            payload: payload.clone(),
                        })
                        .await;
                }
            }
            (Some(_), ClientFrame::ListRooms) => {
                let rooms = shared.rooms.read().await;
                let mut presence: Vec<_> = rooms
                    .iter()
                    .map(|(name, members)| {
                        let mut members: Vec<_> = members.iter().map(ToString::to_string).collect();
                        members.sort();
                        RoomPresence {
                            name: name.clone(),
                            members,
                        }
                    })
                    .collect();
                presence.sort_by(|a, b| a.name.cmp(&b.name));
                drop(rooms);
                let _ = outbound_tx
                    .send(ServerFrame::Rooms { rooms: presence })
                    .await;
            }
            (Some(_), ClientFrame::Ping) => {
                let _ = outbound_tx.send(ServerFrame::Pong).await;
            }
            (Some(_), ClientFrame::Register { .. }) => {
                let _ = outbound_tx
                    .send(ServerFrame::Error {
                        message: "peer is already registered".into(),
                    })
                    .await;
            }
        }
    };

    if let Some((peer_id, connection_id)) = registered {
        let mut peers = shared.peers.write().await;
        if peers
            .get(&peer_id)
            .is_some_and(|peer| peer.connection_id == connection_id)
        {
            peers.remove(&peer_id);
        }
        drop(peers);
        let mut rooms = shared.rooms.write().await;
        rooms.retain(|_, members| {
            members.remove(&peer_id);
            !members.is_empty()
        });
        eprintln!("peer {peer_id} disconnected");
    }
    drop(outbound_tx);
    let _ = writer_task.await;
    result
}

async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
{
    let mut bytes = Vec::with_capacity(256);
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unterminated protocol frame",
            ));
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let consumed = newline.map_or(available.len(), |position| position + 1);
        if bytes.len() + consumed > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "protocol frame exceeds 64 KiB",
            ));
        }
        bytes.extend_from_slice(&available[..consumed]);
        reader.consume(consumed);
        if newline.is_some() {
            break;
        }
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}
