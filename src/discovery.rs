use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
};

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

/// UDP multicast announcement used for optional peer discovery.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct DiscoveryAnnouncement {
    pub peer_id: String,
    pub relay_addr: SocketAddr,
}

/// Optional multicast discovery transport. Discovery is separate from message
/// routing: clients still connect to the announced relay over TCP.
pub struct DiscoveryService {
    socket: UdpSocket,
    multicast_addr: SocketAddr,
}

impl DiscoveryService {
    /// Bind to the multicast group port and join the group on the given
    /// interface. Use Ipv4Addr::UNSPECIFIED to let the OS choose an interface.
    pub async fn bind(multicast_addr: SocketAddrV4, interface: Ipv4Addr) -> io::Result<Self> {
        if !multicast_addr.ip().is_multicast() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "discovery address must be an IPv4 multicast address",
            ));
        }
        let socket = UdpSocket::bind(SocketAddrV4::new(
            Ipv4Addr::UNSPECIFIED,
            multicast_addr.port(),
        ))
        .await?;
        socket.join_multicast_v4(*multicast_addr.ip(), interface)?;
        Ok(Self {
            socket,
            multicast_addr: SocketAddr::V4(multicast_addr),
        })
    }

    pub async fn announce(&self, announcement: &DiscoveryAnnouncement) -> io::Result<usize> {
        let payload = serde_json::to_vec(announcement)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        self.socket.send_to(&payload, self.multicast_addr).await
    }

    pub async fn receive(&self) -> io::Result<DiscoveryAnnouncement> {
        let mut buffer = [0_u8; 2048];
        let (length, _) = self.socket.recv_from(&mut buffer).await?;
        serde_json::from_slice(&buffer[..length])
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}
