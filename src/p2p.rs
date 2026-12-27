//! Serving over iroh (experimental): the server is reached by its endpoint ID
//! and needs no public address.
//!
//! Each bi-directional stream of a connection is one HTTP/1.1 connection,
//! handed to axum through [`P2pListener`], and axum serves it the router it
//! serves over TCP. So nothing here authenticates anybody: a client signs in
//! and sends its bearer token exactly as it does over a URL, and anyone who
//! knows the endpoint ID can connect, as anyone who knows a URL can.

use std::time::Duration;

use log::{debug, info};
use s3player_p2p::iroh::endpoint::{Incoming, RecvStream, SendStream, VarInt};
use s3player_p2p::iroh::{Endpoint, EndpointId, SecretKey};
use s3player_p2p::{EndpointConfig, Mdns, Role, bind_endpoint};
use tokio::io::Join;
use tokio::sync::mpsc;

/// A client that has not finished the handshake by then is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct P2pConfig {
    /// The server's identity: its public half is the endpoint ID clients
    /// dial, so it has to outlast restarts.
    pub secret_key: SecretKey,
    /// A fixed UDP port instead of a random one.
    pub port: Option<u16>,
    /// n0's relays and address lookup; off only in tests.
    pub relay: bool,
}

/// One accepted stream: an HTTP connection from a client.
pub type P2pStream = Join<RecvStream, SendStream>;

/// The accepted streams of every client, as an axum listener.
pub struct P2pListener {
    streams: mpsc::Receiver<(P2pStream, EndpointId)>,
    endpoint_id: EndpointId,
}

impl axum::serve::Listener for P2pListener {
    type Io = P2pStream;
    type Addr = EndpointId;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.streams.recv().await {
            Some(stream) => stream,
            // The endpoint is closed: nothing more will ever arrive.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.endpoint_id)
    }
}

/// Bind the endpoint and start accepting. The endpoint is returned to be
/// closed at shutdown.
pub async fn bind(config: P2pConfig) -> anyhow::Result<(Endpoint, P2pListener)> {
    let endpoint = bind_endpoint(EndpointConfig {
        role: Role::Server,
        secret_key: config.secret_key,
        mdns: Mdns::Advertise,
        relay: config.relay,
        bind_port: config.port,
    })
    .await?;
    info!("p2p: serving as endpoint {}", endpoint.id());
    let (tx, streams) = mpsc::channel(64);
    tokio::spawn(accept_loop(endpoint.clone(), tx));
    let listener = P2pListener {
        streams,
        endpoint_id: endpoint.id(),
    };
    Ok((endpoint, listener))
}

async fn accept_loop(endpoint: Endpoint, tx: mpsc::Sender<(P2pStream, EndpointId)>) {
    // `None` once the endpoint is closed.
    while let Some(incoming) = endpoint.accept().await {
        // Spawned before the handshake, so a slow client holds up no other.
        tokio::spawn(serve_client(incoming, tx.clone()));
    }
}

async fn serve_client(incoming: Incoming, tx: mpsc::Sender<(P2pStream, EndpointId)>) {
    let conn = match tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming).await {
        Ok(Ok(conn)) => conn,
        // Not warnings: nothing here is the operator's to fix. Anything on the
        // network can send a packet that starts a handshake and fails it, and
        // iroh's own probes do: late answers from the relays to its address
        // discovery arrive here as connection attempts every half minute.
        Ok(Err(e)) => {
            debug!("p2p: handshake failed: {e:#}");
            return;
        }
        Err(_) => {
            debug!("p2p: handshake timed out");
            return;
        }
    };
    // A client's ID is the one the app made when it signed in: it tells log
    // lines apart and nothing more.
    let client = conn.remote_id();
    debug!("p2p: client {} connected", client.fmt_short());
    loop {
        match conn.accept_bi().await {
            Ok((send, recv)) => {
                if tx
                    .send((tokio::io::join(recv, send), client))
                    .await
                    .is_err()
                {
                    // The server is shutting down.
                    conn.close(VarInt::from_u32(0), b"shutting down");
                    return;
                }
            }
            Err(e) => {
                debug!("p2p: client {} disconnected: {e}", client.fmt_short());
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Instant;

    use axum::serve::Listener;
    use reqwest::StatusCode;
    use s3player_p2p::client::{ClientConfig, Session, Snapshot, State};
    use s3player_p2p::iroh::EndpointAddr;
    use s3player_p2p::paths::ConnPathKind;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;
    use crate::server::router;
    use crate::test_support::{PASSWORD, test_state};

    /// Short, so that the tests of a quiet session wait for it.
    const QUIET_IDLE: Duration = Duration::from_millis(500);

    /// A P2P endpoint on loopback, without relays, its listener, and the
    /// address a client reaches it at.
    async fn bind_server() -> (Endpoint, P2pListener, EndpointAddr) {
        let (endpoint, listener) = bind(P2pConfig {
            secret_key: SecretKey::generate(),
            port: None,
            relay: false,
        })
        .await
        .unwrap();
        let port = endpoint
            .bound_sockets()
            .into_iter()
            .find(SocketAddr::is_ipv4)
            .expect("an IPv4 socket")
            .port();
        let addr =
            EndpointAddr::new(endpoint.id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into());
        (endpoint, listener, addr)
    }

    /// The same, serving the router.
    async fn start_server() -> (Endpoint, EndpointAddr) {
        let (endpoint, listener, addr) = bind_server().await;
        tokio::spawn(axum::serve(listener, router(test_state())).into_future());
        (endpoint, addr)
    }

    async fn start_client(server: EndpointAddr) -> Session {
        start_client_as(server, SecretKey::generate()).await
    }

    async fn start_client_as(server: EndpointAddr, secret_key: SecretKey) -> Session {
        Session::start(ClientConfig {
            server,
            secret_key,
            mdns: false,
            relay: false,
            quiet_idle: QUIET_IDLE,
        })
        .await
        .unwrap()
    }

    /// Wait for `session` to be in `state`.
    async fn reaches(session: &Session, state: State) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while session.state() != state {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("still {:?}, not {state:?}", session.state()));
    }

    async fn status_and_json(request: reqwest::RequestBuilder) -> (StatusCode, Value) {
        let response = request.send().await.unwrap();
        (response.status(), response.json().await.unwrap())
    }

    #[tokio::test]
    async fn the_api_is_served_over_p2p_behind_the_same_gate() {
        let (server, addr) = start_server().await;
        let session = start_client(addr).await;
        assert_eq!(session.state(), State::Connecting);
        assert_eq!(
            session.wait_connected(Duration::from_secs(20)).await,
            State::Connected
        );
        let http = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{}", session.port());

        // No way in without signing in, or with the wrong password.
        let unauthenticated = (
            StatusCode::UNAUTHORIZED,
            json!({ "detail": "unauthenticated" }),
        );
        let show = format!("{base}/api/v1/shows/0");
        assert_eq!(status_and_json(http.get(&show)).await, unauthenticated);
        assert_eq!(
            status_and_json(http.get(&show).bearer_auth("guess")).await,
            unauthenticated
        );
        let login = |password: &str| {
            http.post(format!("{base}/api/v1/auth/login"))
                .json(&json!({ "password": password }))
        };
        assert_eq!(
            status_and_json(login("wrong")).await,
            (
                StatusCode::UNAUTHORIZED,
                json!({ "detail": "wrong_password" })
            )
        );

        // Signing in is the same request as over a URL, with the same token
        // for an answer.
        let (status, body) = status_and_json(login(PASSWORD)).await;
        assert_eq!(status, StatusCode::OK);
        let token = body["token"].as_str().unwrap();
        assert_eq!(token, crate::auth::expected_token(PASSWORD));

        // Past the gate and into a handler, which rejects the id before any
        // query.
        assert_eq!(
            status_and_json(http.get(&show).bearer_auth(token)).await,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "detail": "id must be >= 1" })
            )
        );
        assert_eq!(
            status_and_json(http.get(format!("{base}/api/v2/shows/0")))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );

        session.stop().await;
        server.close().await;
    }

    #[tokio::test]
    async fn a_snapshot_has_the_paths_and_the_time_of_a_live_connection_only() {
        let (server, addr) = start_server().await;
        let session = start_client(addr).await;
        // Asking does not connect.
        assert_eq!(
            session.snapshot(),
            Snapshot {
                state: State::Connecting,
                paths: Vec::new(),
                connected_for: None,
                previous_connected_for: None,
            }
        );

        let dialed_at = Instant::now();
        session.wait_connected(Duration::from_secs(20)).await;
        let snapshot = session.snapshot();
        assert_eq!(snapshot.state, State::Connected);
        assert_eq!(snapshot.previous_connected_for, None);
        // Without relays there is the one direct path, to loopback.
        let [path] = snapshot.paths.as_slice() else {
            panic!("expected one path, got {:?}", snapshot.paths);
        };
        assert_eq!(path.kind, ConnPathKind::Direct);
        assert!(path.selected);
        assert!(path.display.starts_with("Direct 127.0.0.1:"), "{path:?}");

        // The connection's time runs while it is up.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let later = session.snapshot();
        let connected_for = later.connected_for.expect("a connection's time");
        assert!(connected_for >= Duration::from_millis(50), "{later:?}");
        assert!(connected_for > snapshot.connected_for.unwrap(), "{later:?}");

        // A connection the server closed is over when it closes, with no
        // request and no snapshot to find that out: `state` only reads what
        // is recorded, and a snapshot would end the connection itself.
        server.close().await;
        tokio::time::timeout(Duration::from_secs(20), async {
            while session.state() == State::Connected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the closed connection to end by itself");
        let ended_within = dialed_at.elapsed();

        // The time it was up is the previous connection's, and it ended
        // with the connection, not with the asking.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let closed = session.snapshot();
        assert_eq!(closed.state, State::Connecting);
        assert_eq!(closed.paths, Vec::new());
        assert_eq!(closed.connected_for, None);
        let previous = closed
            .previous_connected_for
            .expect("the closed one's time");
        assert!(previous >= connected_for, "{closed:?}");
        assert!(
            previous <= ended_within,
            "{closed:?} after {ended_within:?}"
        );
        session.stop().await;
    }

    #[tokio::test]
    async fn a_client_is_the_same_endpoint_in_every_session_of_its_key() {
        let (server, mut listener, addr) = bind_server().await;
        let key = SecretKey::generate();
        // As the app does it: the key of one sign-in, and a session started
        // again with it.
        for _ in 0..2 {
            let session = start_client_as(addr.clone(), key.clone()).await;
            let mut local = TcpStream::connect((Ipv4Addr::LOCALHOST, session.port()))
                .await
                .unwrap();
            // The server sees a stream when its first bytes are written.
            local.write_all(b"GET").await.unwrap();
            let (_stream, client) =
                tokio::time::timeout(Duration::from_secs(20), listener.accept())
                    .await
                    .unwrap();
            assert_eq!(client, key.public());
            session.stop().await;
        }
        server.close().await;
    }

    #[tokio::test]
    async fn a_new_connection_replaces_one_the_server_dropped() {
        let (server, addr) = start_server().await;
        let session = start_client(addr.clone()).await;
        let show = format!("http://127.0.0.1:{}/api/v1/shows/0", session.port());
        // A client per request, so each one is a new local connection.
        let get = || async { reqwest::Client::new().get(&show).send().await };
        assert_eq!(get().await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(session.state(), State::Connected);

        // The server goes away: requests fail as a transport error.
        server.close().await;
        assert!(get().await.is_err());
        let gone = session.snapshot();
        assert_ne!(gone.state, State::Connected);
        assert_eq!(gone.connected_for, None);
        assert!(gone.previous_connected_for.is_some(), "{gone:?}");
        session.stop().await;
    }

    #[tokio::test]
    async fn a_quiet_session_lets_go_when_idle_and_dials_again_for_the_next_request() {
        let (server, addr) = start_server().await;
        let session = start_client(addr).await;
        let show = format!("http://127.0.0.1:{}/api/v1/shows/0", session.port());
        // One client throughout: the local connection it keeps open for
        // reuse is closed under it each time the session lets go.
        let http = reqwest::Client::new();
        let get = || async { http.get(&show).send().await.unwrap().status() };
        assert_eq!(get().await, StatusCode::UNAUTHORIZED);

        // Not quiet, a connection nothing uses is kept.
        tokio::time::sleep(QUIET_IDLE * 3).await;
        assert_eq!(session.state(), State::Connected);

        // Quiet, it goes, and the time it was up is the previous one's.
        session.set_quiet(true);
        reaches(&session, State::Idle).await;
        let idle = session.snapshot();
        assert_eq!(idle.paths, Vec::new());
        assert_eq!(idle.connected_for, None);
        assert!(idle.previous_connected_for.is_some(), "{idle:?}");

        // The next request is answered, at the same address, over a new
        // connection, which goes in its turn.
        assert_eq!(get().await, StatusCode::UNAUTHORIZED);
        assert_eq!(session.state(), State::Connected);
        reaches(&session, State::Idle).await;

        // The quiet over, a request connects and the connection stays.
        session.set_quiet(false);
        assert_eq!(session.state(), State::Idle);
        assert_eq!(get().await, StatusCode::UNAUTHORIZED);
        tokio::time::sleep(QUIET_IDLE * 3).await;
        assert_eq!(session.state(), State::Connected);

        session.stop().await;
        server.close().await;
    }

    #[tokio::test]
    async fn a_quiet_session_keeps_the_connection_a_request_is_using() {
        let (server, mut listener, addr) = bind_server().await;
        // A server that takes longer than the idle time to begin its answer,
        // and longer again to finish it, with nothing crossing meanwhile for
        // less than the idle time.
        let body = b"slowly!!";
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await;
            let mut request = [0u8; 1024];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            tokio::time::sleep(QUIET_IDLE * 3).await;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            stream.write_all(head.as_bytes()).await.unwrap();
            for byte in body.chunks(1) {
                tokio::time::sleep(QUIET_IDLE / 4).await;
                stream.write_all(byte).await.unwrap();
            }
            stream.shutdown().await.unwrap();
        });

        let session = start_client(addr).await;
        session.set_quiet(true);
        let response = reqwest::get(format!("http://127.0.0.1:{}/", session.port()))
            .await
            .unwrap();
        assert_eq!(response.bytes().await.unwrap().as_ref(), body);

        // Answered in full, it is idle like any other.
        reaches(&session, State::Idle).await;
        session.stop().await;
        server.close().await;
    }

    #[tokio::test]
    async fn a_server_that_is_not_there_is_unreachable() {
        let (server, addr) = start_server().await;
        server.close().await;
        let session = start_client(addr).await;
        assert_eq!(
            session.wait_connected(Duration::from_secs(30)).await,
            State::Unreachable
        );
        session.stop().await;
    }
}
