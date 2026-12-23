use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, watch, RwLock},
    task::JoinSet,
};

use crate::{
    peer::{PeerHandle, PeerId},
    protocol::{write_server_frame, ClientFrame, ServerFrame},
};

const OUTBOUND_CAPACITY: usize = 64;
const MAX_FRAME_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct Shared {
    peers: Arc<RwLock<HashMap<PeerId, PeerHandle>>>,
    next_connection: Arc<AtomicU64>,
    max_connections: usize,
}

/// A bound relay listener. The server routes named peer messages over TCP.
pub struct RelayServer {
    listener: TcpListener,
    shared: Shared,
}

impl RelayServer {
    pub async fn bind(addr: impl tokio::net::ToSocketAddrs) -> io::Result<Self> {
        Self::bind_with_limit(addr, 256).await
    }

    pub async fn bind_with_limit(
        addr: impl tokio::net::ToSocketAddrs,
        max_connections: usize,
    ) -> io::Result<Self> {
        if max_connections == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_connections must be greater than zero",
            ));
        }
        let listener = TcpListener::bind(addr).await?;
        Ok(Self {
            listener,
            shared: Shared {
                peers: Arc::new(RwLock::new(HashMap::new())),
                next_connection: Arc::new(AtomicU64::new(1)),
                max_connections,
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
                    let (mut stream, addr) = accepted?;
                    if tasks.len() >= self.shared.max_connections {
                        let _ = write_server_frame(
                            &mut stream,
                            &ServerFrame::Error { message: "relay is at connection capacity".into() },
                        ).await;
                        continue;
                    }
                    let shared = self.shared.clone();
                    let rx = shutdown_rx.clone();
                    tasks.spawn(async move {
                        if let Err(err) = handle_connection(stream, addr, shared, rx).await {
                            eprintln!("peer connection {addr} ended: {err}");
                        }
                    });
                }
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Err(err) = result {
                        eprintln!("connection task failed: {err}");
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

async fn handle_connection(
    stream: TcpStream,
    addr: SocketAddr,
    shared: Shared,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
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
                if changed.is_err() || *shutdown.borrow() {
                    break Ok(());
                }
                continue;
            }
            read = read_bounded_line(&mut reader, MAX_FRAME_BYTES) => {
                match read? {
                    Some(line) => line,
                    None => break Ok(()),
                }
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
            (None, ClientFrame::Register { peer_id }) => {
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
                let target = if let Some(target_id) = target_id {
                    shared.peers.read().await.get(&target_id).cloned()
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
