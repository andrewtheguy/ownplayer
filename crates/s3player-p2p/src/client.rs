//! The app's side: a loopback HTTP listener bridged onto iroh streams.
//!
//! [`Session::start`] binds `127.0.0.1` on a random port. Every TCP connection
//! made to it becomes one bi-directional stream on the connection to the
//! server, so the app speaks plain HTTP to `http://127.0.0.1:<port>` and
//! needs to know nothing about iroh. The bridge copies bytes and nothing
//! more: requests are authenticated by the server, exactly as over a URL.
//!
//! The connection to the server is made on demand and replaced when it is
//! gone. While the server cannot be reached, local connections are closed
//! without an answer, which the app's HTTP stack reports as a transport
//! error, the same as an unreachable host.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::paths::{ConnPath, connection_paths};
use crate::{ALPN, EndpointConfig, Mdns, Role, bind_endpoint};

/// Dialing the server.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// After a failed dial, local connections fail at once for this long instead
/// of each waiting out a dial of its own.
const REDIAL_PAUSE: Duration = Duration::from_secs(2);

pub struct ClientConfig {
    /// The server's endpoint ID, with addresses only in tests: a real client
    /// finds the server through n0's address lookup, and mDNS on a Mac.
    pub server: EndpointAddr,
    /// This client's identity. The app makes one when it signs in and uses
    /// it for every session of that sign-in, so there is nothing to set up
    /// and nothing made again at each start. It authenticates nothing.
    pub secret_key: SecretKey,
    /// Look the server up on the local network too. Ignored on iOS.
    pub mdns: bool,
    /// See [`EndpointConfig::relay`].
    pub relay: bool,
}

/// Where the connection to the server stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not connected yet, or reconnecting.
    Connecting,
    Connected,
    /// The last attempt to reach the server failed.
    Unreachable,
}

/// Where the connection stands and how it reaches the server, at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub state: State,
    /// The connection's paths; empty unless `state` is `Connected`.
    pub paths: Vec<ConnPath>,
}

pub struct Session {
    inner: Arc<Inner>,
    port: u16,
    accept_task: JoinHandle<()>,
}

struct Inner {
    endpoint: Endpoint,
    server: EndpointAddr,
    link: tokio::sync::Mutex<Link>,
    status: Mutex<Status>,
}

/// What a status call reads. Kept outside `link`, whose lock is held for as
/// long as a dial takes.
struct Status {
    state: State,
    /// The connection of `State::Connected`.
    conn: Option<Connection>,
}

/// The connection to the server, behind the lock that makes dialing it
/// one-at-a-time.
#[derive(Default)]
struct Link {
    conn: Option<Connection>,
    failed_at: Option<Instant>,
}

impl Session {
    pub async fn start(config: ClientConfig) -> anyhow::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .context("failed to bind the loopback listener")?;
        let port = listener.local_addr()?.port();
        let endpoint = bind_endpoint(EndpointConfig {
            role: Role::Client,
            secret_key: config.secret_key,
            mdns: if config.mdns { Mdns::Lookup } else { Mdns::Off },
            relay: config.relay,
            bind_port: None,
        })
        .await?;
        let inner = Arc::new(Inner {
            endpoint,
            server: config.server,
            link: Default::default(),
            status: Mutex::new(Status {
                state: State::Connecting,
                conn: None,
            }),
        });
        let accept_task = tokio::spawn(accept_loop(listener, inner.clone()));
        Ok(Self {
            inner,
            port,
            accept_task,
        })
    }

    /// The loopback port the bridge listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn state(&self) -> State {
        self.inner.state()
    }

    /// The state and the connection's paths as they are now. It neither
    /// connects nor waits for a connection being made.
    pub fn snapshot(&self) -> Snapshot {
        let status = self.inner.status.lock().expect("status lock");
        match &status.conn {
            // A connection that died is only replaced by the next request.
            Some(conn) if conn.close_reason().is_some() => Snapshot {
                state: State::Connecting,
                paths: Vec::new(),
            },
            Some(conn) => Snapshot {
                state: status.state,
                paths: connection_paths(conn),
            },
            None => Snapshot {
                state: status.state,
                paths: Vec::new(),
            },
        }
    }

    /// Connect to the server now instead of on the first request, and report
    /// where that stands when it settles or `timeout` passes.
    pub async fn wait_connected(&self, timeout: Duration) -> State {
        let _ = tokio::time::timeout(timeout, self.inner.connection(true)).await;
        self.state()
    }

    /// Tell iroh the device's network changed (a new interface, back from
    /// sleep), so it looks at its paths again instead of waiting to notice.
    pub async fn network_changed(&self) {
        self.inner.endpoint.network_change().await;
    }

    pub async fn stop(self) {
        self.accept_task.abort();
        // Closed, not just dropped: the server hears about it, and iroh's
        // background tasks end in order.
        self.inner.endpoint.close().await;
    }
}

impl Inner {
    fn state(&self) -> State {
        self.status.lock().expect("status lock").state
    }

    /// `conn` is the connection of `State::Connected`, and `None` otherwise.
    fn set_status(&self, state: State, conn: Option<Connection>) {
        *self.status.lock().expect("status lock") = Status { state, conn };
    }

    /// The live connection to the server, dialing if there is none. `fresh`
    /// dials even right after a failure.
    async fn connection(&self, fresh: bool) -> Option<Connection> {
        let mut link = self.link.lock().await;
        if let Some(conn) = &link.conn {
            if conn.close_reason().is_none() {
                return Some(conn.clone());
            }
            link.conn = None;
            self.set_status(State::Connecting, None);
        }
        if !fresh && link.failed_at.is_some_and(|at| at.elapsed() < REDIAL_PAUSE) {
            return None;
        }
        let dial = self.endpoint.connect(self.server.clone(), ALPN);
        let failure = match tokio::time::timeout(CONNECT_TIMEOUT, dial).await {
            Ok(Ok(conn)) => {
                log::info!("p2p: connected to the server");
                link.conn = Some(conn.clone());
                link.failed_at = None;
                self.set_status(State::Connected, Some(conn.clone()));
                return Some(conn);
            }
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => "timed out".to_owned(),
        };
        log::warn!("p2p: could not connect to the server: {failure}");
        link.failed_at = Some(Instant::now());
        self.set_status(State::Unreachable, None);
        // An endpoint that came up before the network did can keep a stale
        // view of it; this makes the next dial look again.
        self.endpoint.network_change().await;
        None
    }

    /// Drop `conn` as the current connection, if it still is.
    async fn forget(&self, conn: &Connection) {
        let mut link = self.link.lock().await;
        if link
            .conn
            .as_ref()
            .is_some_and(|current| current.stable_id() == conn.stable_id())
        {
            link.conn = None;
            self.set_status(State::Connecting, None);
        }
    }
}

async fn accept_loop(listener: TcpListener, inner: Arc<Inner>) {
    loop {
        match listener.accept().await {
            Ok((tcp, _)) => {
                let _ = tcp.set_nodelay(true);
                tokio::spawn(serve_local(inner.clone(), tcp));
            }
            Err(e) => {
                log::warn!("p2p: loopback accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// One local TCP connection, copied to and from a stream of its own.
async fn serve_local(inner: Arc<Inner>, mut tcp: TcpStream) {
    // A connection that died since its last use only shows when a stream is
    // opened on it, so that gets one more try on a new connection.
    for _ in 0..2 {
        let Some(conn) = inner.connection(false).await else {
            return;
        };
        let Ok((send, recv)) = conn.open_bi().await else {
            inner.forget(&conn).await;
            continue;
        };
        let mut stream = tokio::io::join(recv, send);
        // Either side ending its half ends that direction only; an error on
        // either ends both, and the local connection with them. The server
        // first sees the stream when the request's first bytes are written.
        let _ = tokio::io::copy_bidirectional(&mut tcp, &mut stream).await;
        return;
    }
}
