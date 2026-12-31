//! The P2P transport (experimental): reaches the server by its iroh endpoint
//! ID instead of a URL.
//!
//! A started session is a loopback HTTP bridge: every request the app sends to
//! `http://127.0.0.1:<port>` travels to the server over iroh, and is otherwise
//! the request it would send to a URL, with the same sign-in and the same
//! bearer token. So nothing else in the app knows which transport is in use:
//! it is given the bridge's address as the host.
//!
//! A session runs under an iroh key the caller gives it. The server does not
//! tell clients apart by it, so it is nothing to set up or to guard: the app
//! makes one for a sign-in and starts every session of that sign-in with it.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use ownplayer_core::p2p::client::{ClientConfig, Session};
use ownplayer_core::p2p::iroh::SecretKey;
use ownplayer_core::p2p::{parse_endpoint_id, parse_secret_key, secret_key_to_string};
use ownplayer_desktop_base::LocalFuture;
use reqwest::Url;

/// Where the session's connection stands, how long it has been up and how it
/// reaches the server, at one moment.
pub use ownplayer_core::p2p::client::{Snapshot as P2pConnection, State as P2pState};
pub use ownplayer_core::p2p::paths::{ConnPath as P2pPath, ConnPathKind as P2pPathKind};

#[derive(Clone, Debug, thiserror::Error)]
#[error("Could not start P2P: {0}")]
pub struct P2pStartError(pub String);

pub trait P2pTransport {
    /// Whether `text` has the form of an endpoint ID: 64 hex characters.
    fn is_endpoint_id(&self, text: &str) -> bool;

    /// A new key to start sessions with: 64 hex characters.
    fn generate_secret_key(&self) -> String;

    /// Start a session towards `server_id`, replacing any running one, and
    /// return the address its bridge listens at. The server is not contacted
    /// yet: requests connect on demand, and [`Self::wait_connected`] does it
    /// now.
    fn start<'a>(
        &'a self,
        server_id: &'a str,
        secret_key: &'a str,
    ) -> LocalFuture<'a, Result<Url, P2pStartError>>;

    /// Connect to the server now and say whether that worked in time.
    fn wait_connected(&self, timeout: Duration) -> LocalFuture<'_, bool>;

    /// A snapshot of the connection; `None` without a session. It neither
    /// connects nor waits.
    fn connection(&self) -> Option<P2pConnection>;

    fn stop(&self) -> LocalFuture<'_, ()>;
}

/// [`P2pTransport`] over the P2P core's client. iroh watches the machine's
/// network itself on the desktop systems, so nothing here tells it of changes.
#[derive(Default)]
pub struct P2pCore {
    session: RefCell<Option<Rc<Session>>>,
}

impl P2pCore {
    pub fn new() -> Self {
        Self::default()
    }

    async fn start_session(&self, server_id: &str, secret_key: &str) -> anyhow::Result<Url> {
        let server = parse_endpoint_id(server_id)?;
        let secret_key = parse_secret_key(secret_key)?;
        self.stop_session().await;
        let session = Session::start(ClientConfig {
            server: server.into(),
            secret_key,
            // The server may be looked up on the local network too.
            mdns: true,
            relay: true,
        })
        .await?;
        let url = Url::parse(&format!("http://127.0.0.1:{}", session.port()))?;
        // Another start may have finished while this one was binding.
        let replaced = self.session.replace(Some(Rc::new(session)));
        if let Some(replaced) = replaced {
            replaced.stop().await;
        }
        Ok(url)
    }

    async fn stop_session(&self) {
        let session = self.session.take();
        if let Some(session) = session {
            session.stop().await;
        }
    }
}

impl P2pTransport for P2pCore {
    fn is_endpoint_id(&self, text: &str) -> bool {
        parse_endpoint_id(text).is_ok()
    }

    fn generate_secret_key(&self) -> String {
        secret_key_to_string(&SecretKey::generate())
    }

    fn start<'a>(
        &'a self,
        server_id: &'a str,
        secret_key: &'a str,
    ) -> LocalFuture<'a, Result<Url, P2pStartError>> {
        Box::pin(async move {
            self.start_session(server_id, secret_key)
                .await
                .map_err(|error| P2pStartError(format!("{error:#}")))
        })
    }

    fn wait_connected(&self, timeout: Duration) -> LocalFuture<'_, bool> {
        Box::pin(async move {
            let session = self.session.borrow().clone();
            match session {
                Some(session) => session.wait_connected(timeout).await == P2pState::Connected,
                None => false,
            }
        })
    }

    fn connection(&self) -> Option<P2pConnection> {
        let session = self.session.borrow().clone();
        session.map(|session| session.snapshot())
    }

    fn stop(&self) -> LocalFuture<'_, ()> {
        Box::pin(self.stop_session())
    }
}

/// "2h 5m 9s": how long a connection was up, to the second, without the units
/// that are zero.
pub fn duration_text(time: Duration) -> String {
    let total = time.as_secs();
    let (days, hours, minutes, seconds) = (
        total / 86_400,
        total % 86_400 / 3600,
        total % 3600 / 60,
        total % 60,
    );
    let mut parts = Vec::with_capacity(4);
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_time_is_shown_to_the_second_without_its_zero_units() {
        for (milliseconds, text) in [
            (0, "0s"),
            (999, "0s"),
            (83_400, "1m 23s"),
            (3_600_000, "1h"),
            (7_509_000, "2h 5m 9s"),
            (3_609_000, "1h 9s"),
            (93_784_000, "1d 2h 3m 4s"),
        ] {
            assert_eq!(duration_text(Duration::from_millis(milliseconds)), text);
        }
    }

    #[test]
    fn endpoint_ids_and_keys_have_the_cores_form() {
        let core = P2pCore::new();
        let key = core.generate_secret_key();

        assert_eq!(key.len(), 64);
        assert!(parse_secret_key(&key).is_ok());
        assert!(!core.is_endpoint_id("not an id"));
        assert!(core.connection().is_none());
    }
}
