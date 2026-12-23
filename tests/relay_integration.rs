use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        TcpStream,
    },
    sync::oneshot,
    time::{timeout, Duration},
};

use relay::{
    protocol::{read_server_frame, write_client_frame, ClientFrame, ServerFrame},
    RelayServer,
};

async fn connect_peer(
    addr: std::net::SocketAddr,
    peer_id: &str,
) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_client_frame(
        &mut write_half,
        &ClientFrame::Register {
            peer_id: peer_id.to_owned(),
            token: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read_server_frame(&mut reader).await.unwrap(),
        Some(ServerFrame::Registered {
            peer_id: peer_id.to_owned()
        })
    );
    (reader, write_half)
}

#[tokio::test]
async fn two_peers_exchange_messages_through_relay_and_shutdown() {
    let server = RelayServer::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_task = tokio::spawn(server.serve(shutdown_rx));

    let (mut alice_reader, mut alice_writer) = connect_peer(addr, "alice").await;
    let (mut bob_reader, bob_writer) = connect_peer(addr, "bob").await;

    write_client_frame(
        &mut alice_writer,
        &ClientFrame::Send {
            to: "bob".into(),
            payload: "hello from alice".into(),
        },
    )
    .await
    .unwrap();

    assert_eq!(
        timeout(Duration::from_secs(2), read_server_frame(&mut bob_reader))
            .await
            .unwrap()
            .unwrap(),
        Some(ServerFrame::Message {
            from: "alice".into(),
            payload: "hello from alice".into(),
        })
    );

    write_client_frame(
        &mut alice_writer,
        &ClientFrame::Send {
            to: "nobody".into(),
            payload: "not delivered".into(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_server_frame(&mut alice_reader).await.unwrap(),
        Some(ServerFrame::Error { message }) if message.contains("unknown peer")
    ));

    drop(bob_reader);
    drop(bob_writer);
    write_client_frame(
        &mut alice_writer,
        &ClientFrame::Send {
            to: "bob".into(),
            payload: "after disconnect".into(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), read_server_frame(&mut alice_reader))
            .await
            .unwrap()
            .unwrap(),
        Some(ServerFrame::Error { message }) if message.contains("unknown peer")
    ));

    shutdown_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn invalid_peer_id_is_rejected() {
    let server = RelayServer::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_task = tokio::spawn(server.serve(shutdown_rx));

    let stream = TcpStream::connect(addr).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_client_frame(
        &mut write_half,
        &ClientFrame::Register {
            peer_id: "bad id!".into(),
            token: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_server_frame(&mut reader).await.unwrap(),
        Some(ServerFrame::Error { message }) if message.contains("peer id")
    ));

    shutdown_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn malformed_json_is_rejected() {
    let server = RelayServer::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_task = tokio::spawn(server.serve(shutdown_rx));

    let stream = TcpStream::connect(addr).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_half.write_all(b"{not-json}\n").await.unwrap();
    assert!(matches!(
        read_server_frame(&mut reader).await.unwrap(),
        Some(ServerFrame::Error { message }) if message.contains("invalid frame")
    ));

    shutdown_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn discovery_announcement_round_trips() {
    let announcement = relay::discovery::DiscoveryAnnouncement {
        peer_id: "alice".into(),
        relay_addr: "127.0.0.1:8082".parse().unwrap(),
    };
    let encoded = serde_json::to_vec(&announcement).unwrap();
    let decoded: relay::discovery::DiscoveryAnnouncement =
        serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded, announcement);
}

#[tokio::test]
async fn token_auth_accepts_valid_and_rejects_missing_or_invalid_tokens() {
    use relay::RelayConfig;

    let server = RelayServer::bind_with_config(
        "127.0.0.1:0",
        RelayConfig {
            auth_token: Some("test-only-secret".into()),
            ..RelayConfig::default()
        },
    )
    .await
    .unwrap();
    let addr = server.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_task = tokio::spawn(server.serve(shutdown_rx));

    for token in [None, Some("wrong-token".to_owned())] {
        let stream = TcpStream::connect(addr).await.unwrap();
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        write_client_frame(
            &mut write_half,
            &ClientFrame::Register {
                peer_id: format!("bad-{}", token.is_some()),
                token,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            read_server_frame(&mut reader).await.unwrap(),
            Some(ServerFrame::Error { message }) if message.contains("authentication")
        ));
    }

    let stream = TcpStream::connect(addr).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_client_frame(
        &mut write_half,
        &ClientFrame::Register {
            peer_id: "authenticated".into(),
            token: Some("test-only-secret".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read_server_frame(&mut reader).await.unwrap(),
        Some(ServerFrame::Registered {
            peer_id: "authenticated".into()
        })
    );

    drop(reader);
    drop(write_half);
    shutdown_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn rooms_deliver_only_to_members_and_cleanup_disconnects() {
    let server = RelayServer::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_task = tokio::spawn(server.serve(shutdown_rx));

    let (mut alice_reader, mut alice_writer) = connect_peer(addr, "alice").await;
    let (mut bob_reader, mut bob_writer) = connect_peer(addr, "bob").await;
    let (mut carol_reader, mut carol_writer) = connect_peer(addr, "carol").await;

    write_client_frame(
        &mut alice_writer,
        &ClientFrame::JoinRoom {
            room: "engineering".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read_server_frame(&mut alice_reader).await.unwrap(),
        Some(ServerFrame::RoomJoined {
            room: "engineering".into()
        })
    );
    write_client_frame(
        &mut bob_writer,
        &ClientFrame::JoinRoom {
            room: "engineering".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read_server_frame(&mut bob_reader).await.unwrap(),
        Some(ServerFrame::RoomJoined {
            room: "engineering".into()
        })
    );

    write_client_frame(
        &mut alice_writer,
        &ClientFrame::PublishRoom {
            room: "engineering".into(),
            payload: "build green".into(),
        },
    )
    .await
    .unwrap();
    let expected = Some(ServerFrame::RoomMessage {
        room: "engineering".into(),
        from: "alice".into(),
        payload: "build green".into(),
    });
    assert_eq!(
        timeout(Duration::from_secs(2), read_server_frame(&mut alice_reader))
            .await
            .unwrap()
            .unwrap(),
        expected
    );
    assert_eq!(
        timeout(Duration::from_secs(2), read_server_frame(&mut bob_reader))
            .await
            .unwrap()
            .unwrap(),
        expected
    );

    write_client_frame(&mut carol_writer, &ClientFrame::Ping)
        .await
        .unwrap();
    assert_eq!(
        read_server_frame(&mut carol_reader).await.unwrap(),
        Some(ServerFrame::Pong)
    );

    drop(bob_reader);
    drop(bob_writer);
    let mut cleaned = false;
    for _ in 0..30 {
        write_client_frame(&mut alice_writer, &ClientFrame::ListRooms)
            .await
            .unwrap();
        if let Some(ServerFrame::Rooms { rooms }) =
            read_server_frame(&mut alice_reader).await.unwrap()
        {
            if rooms.len() == 1
                && rooms[0].name == "engineering"
                && rooms[0].members == vec!["alice".to_owned()]
            {
                cleaned = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(cleaned, "disconnected peer remained in room presence");

    drop(alice_reader);
    drop(alice_writer);
    drop(carol_reader);
    drop(carol_writer);
    shutdown_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
#[allow(deprecated)]
async fn tls_handshake_and_message_round_trip() {
    use relay::{RelayConfig, TlsConfig};
    use rustls::{pki_types::ServerName, ClientConfig, RootCertStore};
    use std::{fs, io::BufReader as StdBufReader, sync::Arc, time::SystemTime};
    use tokio_rustls::TlsConnector;

    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_pem = generated.cert.pem();
    let key_pem = generated.signing_key.serialize_pem();
    let dir = std::env::temp_dir().join(format!(
        "relay-tls-test-{}-{:?}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    fs::write(&cert_path, cert_pem.as_bytes()).unwrap();
    fs::write(&key_path, key_pem.as_bytes()).unwrap();

    let server = RelayServer::bind_with_config(
        "127.0.0.1:0",
        RelayConfig {
            tls: Some(TlsConfig {
                certificate_path: cert_path,
                private_key_path: key_path,
            }),
            ..RelayConfig::default()
        },
    )
    .await
    .unwrap();
    let addr = server.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server_task = tokio::spawn(server.serve(shutdown_rx));

    let mut cert_reader = StdBufReader::new(cert_pem.as_bytes());
    let certs = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(certs[0].clone()).unwrap();
    let client_config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_config));
    let server_name = ServerName::try_from("localhost").unwrap().to_owned();
    let tls_stream = connector
        .connect(server_name, TcpStream::connect(addr).await.unwrap())
        .await
        .unwrap();
    let (read_half, mut write_half) = tokio::io::split(tls_stream);
    let mut reader = BufReader::new(read_half);
    write_client_frame(
        &mut write_half,
        &ClientFrame::Register {
            peer_id: "secure".into(),
            token: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read_server_frame(&mut reader).await.unwrap(),
        Some(ServerFrame::Registered {
            peer_id: "secure".into()
        })
    );
    write_client_frame(
        &mut write_half,
        &ClientFrame::Send {
            to: "secure".into(),
            payload: "over tls".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), read_server_frame(&mut reader))
            .await
            .unwrap()
            .unwrap(),
        Some(ServerFrame::Message {
            from: "secure".into(),
            payload: "over tls".into()
        })
    );

    drop(reader);
    drop(write_half);
    shutdown_tx.send(()).unwrap();
    timeout(Duration::from_secs(2), server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_register_without_token_remains_compatible() {
    let frame: ClientFrame =
        serde_json::from_str(r#"{"type":"register","peer_id":"legacy"}"#).unwrap();
    assert_eq!(
        frame,
        ClientFrame::Register {
            peer_id: "legacy".into(),
            token: None
        }
    );
}
