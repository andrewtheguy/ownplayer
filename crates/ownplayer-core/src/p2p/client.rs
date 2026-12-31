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

use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::paths::{ConnPath, connection_paths};
use super::{ALPN, BindEndpointError, EndpointConfig, Mdns, Role, bind_endpoint};

/// Dialing the server.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// After a failed dial, local connections fail at once for this long instead
/// of each waiting out a dial of its own.
const REDIAL_PAUSE: Duration = Duration::from_secs(2);

/// What [`Session::start`] makes a session from.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// The server's endpoint ID, with addresses only in tests: a real client
    /// finds the server through n0's address lookup, and mDNS when `mdns`
    /// is set.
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
    /// How long the connection has been up; `None` unless `state` is
    /// `Connected`.
    pub connected_for: Option<Duration>,
    /// How long the last connection that ended was up, from the dial that
    /// made it to the moment it closed; `None` when none has ended in this
    /// session.
    pub previous_connected_for: Option<Duration>,
}

/// Why [`Session::start`] started no session. That the server cannot be
/// reached is not among them: see [`State::Unreachable`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum StartError {
    /// The loopback listener the app sends its requests to.
    #[error("failed to bind the loopback listener")]
    Listener(#[source] std::io::Error),
    /// The iroh endpoint.
    #[error(transparent)]
    Endpoint(#[from] BindEndpointError),
}

/// A running bridge to one server. [`Session::stop`] ends it; dropping it
/// does not.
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
    /// The connection of `State::Connected`, and when it was made.
    conn: Option<(Connection, Instant)>,
    /// How long the last connection that ended was up.
    previous: Option<Duration>,
}

impl Status {
    /// The connection is over: the time it was up becomes the previous
    /// connection's.
    fn end(&mut self) {
        if let Some((_, since)) = self.conn.take() {
            self.previous = Some(since.elapsed());
            self.state = State::Connecting;
        }
    }
}

/// The connection to the server, behind the lock that makes dialing it
/// one-at-a-time.
#[derive(Default)]
struct Link {
    conn: Option<Connection>,
    failed_at: Option<Instant>,
}

impl Session {
    /// Bind the loopback listener and the iroh endpoint. The server is not
    /// contacted yet: requests connect on demand, and
    /// [`Self::wait_connected`] does it now.
    pub async fn start(config: ClientConfig) -> Result<Self, StartError> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(StartError::Listener)?;
        let port = listener.local_addr().map_err(StartError::Listener)?.port();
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
                previous: None,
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

    /// Where the connection stands, without waiting.
    pub fn state(&self) -> State {
        self.inner.state()
    }

    /// The state, the connection's paths and the time it has been up, as
    /// they are now. It neither connects nor waits for a connection being
    /// made.
    pub fn snapshot(&self) -> Snapshot {
        let mut status = self.inner.status.lock().expect("status lock");
        // A connection that died is only replaced by the next request, and
        // the task that watches for its end may not have run yet.
        if matches!(&status.conn, Some((conn, _)) if conn.close_reason().is_some()) {
            status.end();
        }
        let conn = status.conn.as_ref();
        Snapshot {
            state: status.state,
            paths: conn.map_or_else(Vec::new, |(conn, _)| connection_paths(conn)),
            connected_for: conn.map(|(_, since)| since.elapsed()),
            previous_connected_for: status.previous,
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

    /// Stop the bridge and close the endpoint. By reference, so that a holder
    /// that shares the session can stop it while another call on it waits.
    pub async fn stop(&self) {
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

    /// `conn` is over, which ends the status's connection if that is still
    /// the one. Whoever sees it first says so: the task that watches for it,
    /// or a request that found it closed.
    fn ended(&self, conn: &Connection) {
        let mut status = self.status.lock().expect("status lock");
        if matches!(&status.conn, Some((current, _)) if current.stable_id() == conn.stable_id()) {
            status.end();
        }
    }

    /// The live connection to the server, dialing if there is none. `fresh`
    /// dials even right after a failure.
    async fn connection(self: &Arc<Self>, fresh: bool) -> Option<Connection> {
        let mut link = self.link.lock().await;
        if let Some(conn) = link.conn.take_if(|conn| conn.close_reason().is_some()) {
            self.ended(&conn);
        }
        if let Some(conn) = &link.conn {
            return Some(conn.clone());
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
                {
                    let mut status = self.status.lock().expect("status lock");
                    status.state = State::Connected;
                    status.conn = Some((conn.clone(), Instant::now()));
                }
                // The time a connection was up ends when it closes, which
                // may be long before a request or a status call finds out.
                tokio::spawn({
                    let inner = self.clone();
                    let conn = conn.clone();
                    async move {
                        let reason = conn.closed().await;
                        log::info!("p2p: the connection to the server ended: {reason}");
                        inner.ended(&conn);
                    }
                });
                return Some(conn);
            }
            Ok(Err(e)) => format!("{e:#}"),
            Err(_) => "timed out".to_owned(),
        };
        log::warn!("p2p: could not connect to the server: {failure}");
        link.failed_at = Some(Instant::now());
        // No connection to end: one that closed was ended above.
        self.status.lock().expect("status lock").state = State::Unreachable;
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
            self.ended(conn);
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
