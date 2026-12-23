use std::fmt;
use tokio::sync::mpsc;

use crate::protocol::ServerFrame;

/// A validated peer identifier.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PeerId(String);

impl PeerId {
    pub fn parse(value: impl Into<String>) -> Result<Self, &'static str> {
        let value = value.into();
        if value.is_empty() || value.len() > 64 {
            return Err("peer id must contain 1 to 64 characters");
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("peer id may contain only ASCII letters, digits, '-' and '_'");
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Per-connection outbound channel and generation number.
#[derive(Clone)]
pub(crate) struct PeerHandle {
    pub connection_id: u64,
    pub outbound: mpsc::Sender<ServerFrame>,
}
