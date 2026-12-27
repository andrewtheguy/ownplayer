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
//!
//! A connection that is up sends a packet every few seconds for as long as it
//! is, and so does an endpoint without one, which keeps a phone's radio
//! awake. So an app that expects to ask for little for a while says so
//! ([`Session::set_quiet`]): once the bridge has then carried nothing for
//! [`ClientConfig::quiet_idle`], the connection and the endpoint are let go,
//! and the next request makes both again. The listener stays, so the address
//! the app sends to does not change.

use std::io;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::Context;
use iroh::endpoint::{Connection, VarInt};
use iroh::{Endpoint, EndpointAddr, SecretKey};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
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
    /// While the session is quiet ([`Session::set_quiet`]): how long the
    /// bridge carries nothing before the connection and the endpoint are let
    /// go.
    pub quiet_idle: Duration,
}

/// Where the connection to the server stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not connected yet, or reconnecting.
    Connecting,
    Connected,
    /// The last attempt to reach the server failed.
    Unreachable,
    /// A quiet session let its connection go; the next request connects.
    Idle,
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

pub struct Session {
    inner: Arc<Inner>,
    port: u16,
    accept_task: JoinHandle<()>,
    quiet_task: JoinHandle<()>,
}

struct Inner {
    config: ClientConfig,
    /// `None` once a quiet session let it go, until the next dial. Set and
    /// taken only under `link`'s lock, and kept outside it so that reading
    /// it does not wait for a dial.
    endpoint: Mutex<Option<Endpoint>>,
    link: tokio::sync::Mutex<Link>,
    status: Mutex<Status>,
    /// See [`Session::set_quiet`].
    quiet: watch::Sender<bool>,
    activity: Mutex<Activity>,
    /// Told when an endpoint is bound again after one was let go.
    bound: Notify,
}

/// What the bridge is carrying, which is what keeps a quiet session's
/// connection.
struct Activity {
    /// When a byte last crossed the bridge, or the connection was made.
    last: Instant,
    /// Local connections that have sent something the server has not begun
    /// to answer.
    awaiting: usize,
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
    pub async fn start(config: ClientConfig) -> anyhow::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .context("failed to bind the loopback listener")?;
        let port = listener.local_addr()?.port();
        // Bound now, although the first dial would do it, so that a device
        // that cannot bind one fails the start and not every request.
        let endpoint = bind_endpoint(config.endpoint()).await?;
        let (quiet, quiet_changes) = watch::channel(false);
        let inner = Arc::new(Inner {
            config,
            endpoint: Mutex::new(Some(endpoint)),
            link: Default::default(),
            status: Mutex::new(Status {
                state: State::Connecting,
                conn: None,
                previous: None,
            }),
            quiet,
            activity: Mutex::new(Activity {
                last: Instant::now(),
                awaiting: 0,
            }),
            bound: Notify::new(),
        });
        let accept_task = tokio::spawn(accept_loop(listener, inner.clone()));
        let quiet_task = tokio::spawn(quiet_loop(inner.clone(), quiet_changes));
        Ok(Self {
            inner,
            port,
            accept_task,
            quiet_task,
        })
    }

    /// The loopback port the bridge listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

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
    /// An endpoint that was let go has nothing to look at: the next one
    /// starts from the network as it is then.
    pub async fn network_changed(&self) {
        if let Some(endpoint) = self.inner.endpoint() {
            endpoint.network_change().await;
        }
    }

    /// Whether the session is quiet: the app expects to ask for little for a
    /// while (playing in the background, say), so a connection nothing is
    /// using is let go after [`ClientConfig::quiet_idle`], and the endpoint
    /// with it, instead of being kept alive. Requests work as before, each
    /// one after such a pause waiting for a dial. Not quiet, which a session
    /// starts as, the connection is kept for as long as it lasts.
    ///
    /// Ending the quiet connects nothing by itself: see
    /// [`Session::wait_connected`].
    pub fn set_quiet(&self, quiet: bool) {
        if quiet {
            // The idle time runs from now, not from a request made long
            // before the quiet began.
            self.inner.touch();
        }
        self.inner.quiet.send_replace(quiet);
    }

    pub async fn stop(self) {
        self.accept_task.abort();
        self.quiet_task.abort();
        // Closed, not just dropped: the server hears about it, and iroh's
        // background tasks end in order.
        let endpoint = self.inner.endpoint.lock().expect("endpoint lock").take();
        if let Some(endpoint) = endpoint {
            endpoint.close().await;
        }
    }
}

impl ClientConfig {
    fn endpoint(&self) -> EndpointConfig {
        EndpointConfig {
            role: Role::Client,
            secret_key: self.secret_key.clone(),
            mdns: if self.mdns { Mdns::Lookup } else { Mdns::Off },
            relay: self.relay,
            bind_port: None,
        }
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

    fn endpoint(&self) -> Option<Endpoint> {
        self.endpoint.lock().expect("endpoint lock").clone()
    }

    /// Something used the bridge just now.
    fn touch(&self) {
        self.activity.lock().expect("activity lock").last = Instant::now();
    }

    /// How long until a quiet session may let go, as things are now; `None`
    /// when it may.
    fn busy_for(&self) -> Option<Duration> {
        let activity = self.activity.lock().expect("activity lock");
        if activity.awaiting > 0 {
            // No telling when the answer comes: asked again after this long.
            return Some(self.config.quiet_idle);
        }
        let left = self
            .config
            .quiet_idle
            .saturating_sub(activity.last.elapsed());
        (!left.is_zero()).then_some(left)
    }

    /// Close the connection and the endpoint of a quiet session that is
    /// carrying nothing.
    async fn let_go(&self) {
        let mut link = self.link.lock().await;
        // Asked again under the lock, which a dial may have held until now:
        // the request it was made for is about to be sent.
        if !*self.quiet.borrow() || self.busy_for().is_some() {
            return;
        }
        let Some(endpoint) = self.endpoint.lock().expect("endpoint lock").take() else {
            return;
        };
        if let Some(conn) = link.conn.take() {
            conn.close(VarInt::from_u32(0), b"idle");
        }
        {
            let mut status = self.status.lock().expect("status lock");
            status.end();
            status.state = State::Idle;
        }
        log::info!("p2p: quiet and idle, so the connection is let go");
        // Under the lock: a request that comes now waits for the old
        // endpoint to be gone before it binds a new one.
        endpoint.close().await;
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
        let failed = |link: &mut Link, failure: String| {
            log::warn!("p2p: could not connect to the server: {failure}");
            link.failed_at = Some(Instant::now());
            // No connection to end: one that closed was ended above.
            self.status.lock().expect("status lock").state = State::Unreachable;
        };
        let endpoint = match self.endpoint() {
            Some(endpoint) => endpoint,
            // A quiet session let the last one go.
            None => match bind_endpoint(self.config.endpoint()).await {
                Ok(endpoint) => {
                    *self.endpoint.lock().expect("endpoint lock") = Some(endpoint.clone());
                    self.bound.notify_one();
                    endpoint
                }
                Err(e) => {
                    failed(&mut link, format!("{e:#}"));
                    return None;
                }
            },
        };
        {
            let mut status = self.status.lock().expect("status lock");
            if status.state == State::Idle {
                status.state = State::Connecting;
            }
        }
        let dial = endpoint.connect(self.config.server.clone(), ALPN);
        let failure = match tokio::time::timeout(CONNECT_TIMEOUT, dial).await {
            Ok(Ok(conn)) => {
                log::info!("p2p: connected to the server");
                link.conn = Some(conn.clone());
                link.failed_at = None;
                // A quiet session keeps it for the request it was made for.
                self.touch();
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
        failed(&mut link, failure);
        // An endpoint that came up before the network did can keep a stale
        // view of it; this makes the next dial look again.
        endpoint.network_change().await;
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

/// Lets a quiet session go of what it holds once nothing uses it.
async fn quiet_loop(inner: Arc<Inner>, mut quiet: watch::Receiver<bool>) {
    // The sender is in `inner`, held here: these never fail.
    loop {
        if quiet.wait_for(|quiet| *quiet).await.is_err() {
            return;
        }
        if inner.endpoint().is_none() {
            // All is let go already: nothing to do until a request dials.
            tokio::select! {
                () = inner.bound.notified() => {}
                _ = quiet.changed() => {}
            }
            continue;
        }
        match inner.busy_for() {
            None => inner.let_go().await,
            Some(wait) => {
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    _ = quiet.changed() => {}
                }
            }
        }
    }
}

/// A local connection whose traffic is the bridge's activity: what crosses
/// it keeps a quiet session's connection.
struct Watched {
    tcp: TcpStream,
    inner: Arc<Inner>,
    /// Sent something the server has not begun to answer.
    awaiting: bool,
}

impl Watched {
    /// Bytes crossed: towards the server (`up`), or from it.
    fn crossed(&mut self, up: bool) {
        let mut activity = self.inner.activity.lock().expect("activity lock");
        activity.last = Instant::now();
        if up && !self.awaiting {
            activity.awaiting += 1;
        } else if !up && self.awaiting {
            activity.awaiting -= 1;
        }
        self.awaiting = up;
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        if self.awaiting {
            self.inner.activity.lock().expect("activity lock").awaiting -= 1;
        }
    }
}

impl AsyncRead for Watched {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.tcp).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.crossed(true);
        }
        poll
    }
}

impl AsyncWrite for Watched {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.tcp).poll_write(cx, buf);
        if matches!(poll, Poll::Ready(Ok(written)) if written > 0) {
            self.crossed(false);
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// One local TCP connection, copied to and from a stream of its own.
async fn serve_local(inner: Arc<Inner>, tcp: TcpStream) {
    let mut local = Watched {
        tcp,
        inner: inner.clone(),
        awaiting: false,
    };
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
        let _ = tokio::io::copy_bidirectional(&mut local, &mut stream).await;
        return;
    }
}
