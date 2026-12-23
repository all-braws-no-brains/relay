# Relay

Relay is a small Tokio-based TCP message relay written in Rust. It replaces the previous C++/Go/cgo prototype with a single async Rust implementation.

## Architecture

- Tokio TCP listener accepts peer connections.
- Each connection registers one unique peer ID (1-64 ASCII letters, digits, underscore or hyphen).
- The server keeps an in-memory peer registry and routes direct messages to the named recipient.
- A bounded per-peer outbound channel (64 messages) provides backpressure.
- A peer can also broadcast a message to all other registered peers.
- Disconnects remove the peer from the registry. Shutdown is signalled through a one-shot channel and the CLI handles Ctrl-C.

This is a relay, not a decentralized transport: peers communicate through the server. Discovery is intentionally omitted in this version; clients need the server address and recipient peer ID.

## Wire protocol

The protocol is newline-delimited JSON, UTF-8. Each line is one frame.

Client frames:

~~~json
{"type":"register","peer_id":"alice"}
{"type":"send","to":"bob","payload":"hello"}
{"type":"broadcast","payload":"hello everyone"}
{"type":"ping"}
~~~

Server frames:

~~~json
{"type":"registered","peer_id":"alice"}
{"type":"message","from":"alice","payload":"hello"}
{"type":"error","message":"unknown peer 'bob'"}
{"type":"pong"}
~~~

Frames are limited to 64 KiB. The server rejects duplicate peer IDs, invalid IDs and commands issued before registration.

## Run

Requires a current stable Rust toolchain.

Start the server:

~~~sh
cargo run -- server 127.0.0.1:8082
~~~

Start two clients in separate terminals:

~~~sh
cargo run -- client 127.0.0.1:8082 alice
cargo run -- client 127.0.0.1:8082 bob
~~~

In Alice's terminal, enter:

~~~text
bob hello from alice
~~~

Bob receives the message. Use /broadcast hello everyone to send to all other connected peers. Press Ctrl-C to stop the server or client.

## Verify

~~~sh
cargo fmt --all -- --check
cargo build --locked
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
~~~

The integration tests start a local relay on an ephemeral port, register two peers, verify direct message delivery, check unknown-peer and invalid-frame errors, and exercise shutdown.

## Security and limitations

- No TLS or authentication is implemented. Run only on a trusted network or behind a secure transport/reverse proxy.
- Peer IDs are names, not identities. The first connected client can claim an unused ID.
- State is in memory; there is no persistence, reconnection history or decentralized discovery.
- Slow recipients are isolated by bounded outbound channels; full channels may cause a sender to wait.
- The server is a single-process relay and is not designed as a production public messaging service.

## License

See LICENSE.

## Optional UDP discovery

The library also exposes DiscoveryService for IPv4 multicast announcements.
A client can announce its peer ID and relay TCP address, while other clients
listen for announcements and then connect to the advertised relay. Discovery
is intentionally separate from routing and is not enabled by the server CLI.

~~~rust
let group = "239.255.0.1:5000".parse()?;
let discovery = DiscoveryService::bind(group, Ipv4Addr::UNSPECIFIED).await?;
discovery.announce(&DiscoveryAnnouncement {
    peer_id: "alice".into(),
    relay_addr: "192.0.2.10:8082".parse()?,
}).await?;
~~~

Multicast availability depends on the host network and interface. Announcements
are unauthenticated and should be treated as hints, not trusted identity.
