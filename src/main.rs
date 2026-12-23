use std::{
    error::Error, fs::File, io::BufReader as StdBufReader, net::SocketAddr, path::PathBuf,
    sync::Arc,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader},
    net::TcpStream,
    sync::oneshot,
};

use rustls::{pki_types::ServerName, ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

use relay::{
    protocol::{read_server_frame, write_client_frame, ClientFrame, ServerFrame},
    RelayConfig, RelayServer, TlsConfig,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("server") => {
            let addr = args.get(2).map(String::as_str).unwrap_or("127.0.0.1:8082");
            let cert = std::env::var_os("RELAY_TLS_CERT").map(PathBuf::from);
            let key = std::env::var_os("RELAY_TLS_KEY").map(PathBuf::from);
            let tls = match (cert, key) {
                (Some(certificate_path), Some(private_key_path)) => Some(TlsConfig {
                    certificate_path,
                    private_key_path,
                }),
                (None, None) => None,
                _ => return Err("RELAY_TLS_CERT and RELAY_TLS_KEY must be set together".into()),
            };
            let config = RelayConfig {
                tls,
                auth_token: std::env::var("RELAY_AUTH_TOKEN")
                    .ok()
                    .filter(|token| !token.is_empty()),
                ..RelayConfig::default()
            };
            let server = RelayServer::bind_with_config(addr, config).await?;
            println!("Relay listening on {}", server.local_addr()?);
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let mut server_task = tokio::spawn(server.serve(shutdown_rx));
            tokio::select! {
                result = &mut server_task => result??,
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    let _ = shutdown_tx.send(());
                    server_task.await??;
                }
            }
        }
        Some("client") if args.len() >= 4 => {
            let addr: SocketAddr = args[2].parse()?;
            run_client(addr, &args[3]).await?;
        }
        _ => {
            eprintln!("Usage:");
            eprintln!("  relay server [127.0.0.1:8082]");
            eprintln!("  relay client <address> <peer-id>");
            eprintln!("Server options: RELAY_AUTH_TOKEN, RELAY_TLS_CERT and RELAY_TLS_KEY");
            eprintln!("Client options: RELAY_AUTH_TOKEN, RELAY_TLS_CA_CERT, RELAY_TLS_SERVER_NAME");
            eprintln!("Client stdin: <target-peer-id> <message>, /broadcast <message>, /join <room>, /leave <room>, /room <room> <message>, /rooms");
            std::process::exit(2);
        }
    }
    Ok(())
}

trait ClientStream: AsyncRead + AsyncWrite {}
impl<T: AsyncRead + AsyncWrite> ClientStream for T {}

#[allow(deprecated)]
async fn run_client(addr: SocketAddr, peer_id: &str) -> Result<(), Box<dyn Error>> {
    let stream: Box<dyn ClientStream + Send + Unpin> = if let Ok(ca_path) =
        std::env::var("RELAY_TLS_CA_CERT")
    {
        let cert_file = File::open(ca_path)?;
        let certs = rustls_pemfile::certs(&mut StdBufReader::new(cert_file))
            .collect::<Result<Vec<_>, _>>()?;
        if certs.is_empty() {
            return Err("RELAY_TLS_CA_CERT contains no certificates".into());
        }
        let mut roots = RootCertStore::empty();
        for cert in certs {
            roots.add(cert)?;
        }
        let client_config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
        let server_name =
            std::env::var("RELAY_TLS_SERVER_NAME").unwrap_or_else(|_| "localhost".into());
        let server_name = ServerName::try_from(server_name)?;
        let tcp = TcpStream::connect(addr).await?;
        Box::new(
            TlsConnector::from(Arc::new(client_config))
                .connect(server_name, tcp)
                .await?,
        )
    } else {
        Box::new(TcpStream::connect(addr).await?)
    };
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let token = std::env::var("RELAY_AUTH_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    write_client_frame(
        &mut write_half,
        &ClientFrame::Register {
            peer_id: peer_id.to_owned(),
            token,
        },
    )
    .await?;
    match read_server_frame(&mut reader).await? {
        Some(ServerFrame::Registered { peer_id }) => println!("Registered as {peer_id}"),
        Some(ServerFrame::Error { message }) => return Err(message.into()),
        other => return Err(format!("unexpected registration response: {other:?}").into()),
    }

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    println!("Enter '<peer-id> <message>', /broadcast <message>, /join <room>, /leave <room>, /room <room> <message>, or /rooms. Ctrl-C to quit.");

    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let frame = if let Some(payload) = line.strip_prefix("/broadcast ") {
                    ClientFrame::Broadcast { payload: payload.to_owned() }
                } else if let Some(room) = line.strip_prefix("/join ") {
                    ClientFrame::JoinRoom { room: room.trim().to_owned() }
                } else if let Some(room) = line.strip_prefix("/leave ") {
                    ClientFrame::LeaveRoom { room: room.trim().to_owned() }
                } else if let Some(rest) = line.strip_prefix("/room ") {
                    let (room, payload) = rest.split_once(' ').unwrap_or((rest, ""));
                    ClientFrame::PublishRoom { room: room.to_owned(), payload: payload.to_owned() }
                } else if line == "/rooms" {
                    ClientFrame::ListRooms
                } else {
                    let (to, payload) = line.split_once(' ').unwrap_or((&line, ""));
                    ClientFrame::Send { to: to.to_owned(), payload: payload.to_owned() }
                };
                write_client_frame(&mut write_half, &frame).await?;
            }
            frame = read_server_frame(&mut reader) => {
                match frame? {
                    Some(ServerFrame::Message { from, payload }) => println!("[{from}] {payload}"),
                    Some(ServerFrame::RoomMessage { room, from, payload }) => println!("[#{room} {from}] {payload}"),
                    Some(ServerFrame::RoomJoined { room }) => println!("Joined #{room}"),
                    Some(ServerFrame::RoomLeft { room }) => println!("Left #{room}"),
                    Some(ServerFrame::Rooms { rooms }) => println!("Rooms: {rooms:?}"),
                    Some(ServerFrame::Error { message }) => eprintln!("relay error: {message}"),
                    Some(ServerFrame::Pong) => println!("pong"),
                    Some(ServerFrame::Registered { .. }) => {}
                    None => break,
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal?;
                break;
            }
        }
    }
    Ok(())
}
