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
