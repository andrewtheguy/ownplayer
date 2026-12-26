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
        role: Role::Server(config.secret_key),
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
    // A client's ID is made up for each of its sessions: it tells log lines
    // apart and nothing more.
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

    use reqwest::StatusCode;
    use s3player_p2p::client::{ClientConfig, Session, State};
    use s3player_p2p::iroh::EndpointAddr;
    use serde_json::{Value, json};

    use super::*;
    use crate::server::router;
    use crate::test_support::{PASSWORD, test_state};

    /// A P2P server on loopback, without relays: the address a client
    /// reaches it at.
    async fn start_server() -> (Endpoint, EndpointAddr) {
        let (endpoint, listener) = bind(P2pConfig {
            secret_key: SecretKey::generate(),
            port: None,
            relay: false,
        })
        .await
        .unwrap();
        tokio::spawn(axum::serve(listener, router(test_state())).into_future());
        let port = endpoint
            .bound_sockets()
            .into_iter()
            .find(SocketAddr::is_ipv4)
            .expect("an IPv4 socket")
            .port();
        let addr =
            EndpointAddr::new(endpoint.id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into());
        (endpoint, addr)
    }

    async fn start_client(server: EndpointAddr) -> Session {
        Session::start(ClientConfig {
            server,
            mdns: false,
            relay: false,
        })
        .await
        .unwrap()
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
        assert_ne!(session.state(), State::Connected);
        session.stop().await;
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
