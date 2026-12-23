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
{"type":"register","peer_id":"alice","token":"<bearer-token>"}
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

- TLS and bearer authentication are optional; plaintext and unauthenticated registration remain the defaults for local development.
- Peer IDs are names, not identities. The first authenticated client can claim an unused ID.
- Peer and room state are in memory; there is no persistence, reconnection history or decentralized discovery.
- Room membership is not an authorization system; every member can publish and read room messages.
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


## Optional TLS and authentication

Plain TCP remains the default for local development. To enable TLS, set both certificate and private-key paths. PEM certificates and private keys are loaded at startup. Do not commit private keys.

~~~sh
RELAY_TLS_CERT=/etc/relay/server-cert.pem \
RELAY_TLS_KEY=/etc/relay/server-key.pem \
RELAY_AUTH_TOKEN="$RELAY_SHARED_BEARER_TOKEN" \
cargo run -- server 0.0.0.0:8082
~~~

When RELAY_AUTH_TOKEN is set, registration must include the same bearer token. The client CLI reads that variable too. To use TLS from the CLI, set RELAY_TLS_CA_CERT to a PEM CA/server certificate trusted by the client and optionally set RELAY_TLS_SERVER_NAME (default localhost). The server hashes supplied and configured tokens with SHA-256 and compares fixed-size digests using a constant-time equality operation. Keep the token in a secret manager or protected environment, use TLS on untrusted networks, and rotate the token if it is exposed.

## Rooms and channels

After registration, peers can join and leave named rooms, publish to a room, and request room presence. Room names are 1 to 64 ASCII letters, digits, hyphens or underscores. A publisher must be a current room member. Messages are delivered only to current members, including the publisher. Disconnect removes the peer from every room and empty rooms disappear.

Wire examples:

~~~json
{"type":"join_room","room":"engineering"}
{"type":"publish_room","room":"engineering","payload":"build green"}
{"type":"leave_room","room":"engineering"}
{"type":"list_rooms"}
~~~

The CLI accepts /join engineering, /room engineering build green, /leave engineering, and /rooms.

## Security and operational notes

- TLS is optional; plaintext is still the default. Set both TLS paths to enable encrypted transport.
- Bearer authentication is optional and is enforced during registration when RELAY_AUTH_TOKEN is configured.
- Room membership and peer presence are in-memory and disappear on server restart.
- This relay does not provide per-room ACLs, token expiry, identity federation, message persistence, or end-to-end encryption. All members of a room can read its messages.
- Use a strong randomly generated token and a trusted certificate chain in production. The test suite generates its own ephemeral self-signed certificate and does not store credentials in the repository.
