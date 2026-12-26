//! How a connection reaches its peer right now: its paths, direct or through
//! a relay, for a status view.
//!
//! A snapshot taken when it is asked for. Nothing watches the connection, so
//! showing it costs nothing while nobody looks.

use iroh::TransportAddr;
use iroh::endpoint::Connection;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnPathKind {
    /// Peer to peer, over UDP.
    Direct,
    /// Through an iroh relay.
    Relay,
    /// A transport iroh has that this crate does not know.
    Other,
}

impl ConnPathKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Relay => "relay",
            Self::Other => "other",
        }
    }
}

/// One path of a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnPath {
    pub kind: ConnPathKind,
    /// A line to show: `Direct 192.0.2.7:52186 (rtt 12ms)` or
    /// `Relay https://… (rtt 42ms)`.
    pub display: String,
    /// Whether traffic goes over this path now.
    pub selected: bool,
}

/// Every open path of `conn`, not only the selected one: a direct path iroh
/// has found but not moved to yet is worth seeing. Empty for a connection
/// that is closed.
pub fn connection_paths(conn: &Connection) -> Vec<ConnPath> {
    conn.paths()
        .iter()
        .map(|path| {
            let rtt = path.rtt();
            let (kind, display) = match path.remote_addr() {
                TransportAddr::Ip(addr) => (
                    ConnPathKind::Direct,
                    format!("Direct {addr} (rtt {rtt:.0?})"),
                ),
                TransportAddr::Relay(url) => {
                    (ConnPathKind::Relay, format!("Relay {url} (rtt {rtt:.0?})"))
                }
                other => (ConnPathKind::Other, format!("{other:?} (rtt {rtt:.0?})")),
            };
            ConnPath {
                kind,
                display,
                selected: path.is_selected(),
            }
        })
        .collect()
}
