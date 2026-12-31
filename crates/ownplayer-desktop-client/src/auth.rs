//! Owns the sign-in: the connection mode, the host, the bearer token and the
//! player session token (all kept in settings, except the P2P host, which is
//! the bridge's address and new at every launch), and the iroh key of a P2P
//! sign-in (made for the sign-in attempt, kept from when it succeeds until
//! sign-out, so that the session is the same endpoint each time it starts).
//! Starts the P2P session at launch; runs sign-in, the launch-time validation
//! of a stored player session with its timeout and retry/clear choice, and
//! the 30s heartbeat; ends the session on sign-out, on a 401 and on an API
//! version mismatch.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_base::{start, unless_cancelled};
use reqwest::Url;
use reqwest::header::ACCEPT;
use serde::Deserialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::api::{
    Api, ApiError, ApiErrorKind, UNSUPPORTED_API_VERSION_MESSAGE, api_url, transport_message,
};
use crate::p2p::{P2pConnection, P2pTransport};
use crate::settings::SettingsStore;

/// The settings the sign-in is kept under.
pub mod keys {
    pub const MODE: &str = "auth.mode";
    pub const HOST: &str = "auth.host";
    pub const P2P_SERVER_ID: &str = "auth.p2p.serverID";
    pub const P2P_SECRET_KEY: &str = "auth.p2p.secretKey";
    pub const TOKEN: &str = "auth.token";
    pub const PLAYER_SESSION_TOKEN: &str = "auth.playerSessionToken";

    /// The values a protector hides on disk.
    pub const SECRETS: &[&str] = &[TOKEN, PLAYER_SESSION_TOKEN, P2P_SECRET_KEY];
}

/// How long sign-in waits for the server over P2P. A first connection goes
/// through address lookup and a relay, which takes a few seconds.
pub const P2P_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// What the server said when asked whether this app still holds the player
/// session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerSessionCheck {
    /// This app holds it.
    Held,
    /// Another device claimed it. The token is gone by the time this is
    /// returned.
    Displaced,
    /// Nothing was learned: there is no token to ask about, the server gave
    /// no answer in time, or the launch validation is asking already.
    Unknown,
}

/// How the app reaches the server: by URL, or over P2P (experimental) by the
/// server's iroh endpoint ID. Sign-in is the same either way, with the site
/// password; only the address differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionMode {
    Url,
    P2p,
}

/// What [`Auth`] tells its listeners, from inside the call that causes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthEvent {
    PlayerSessionTokenChanged,
    /// The sign-in ended: sign-out, a 401, a version mismatch.
    SignedOut,
}

pub type AuthListener = Rc<dyn Fn(AuthEvent)>;

#[derive(Clone, Copy, Debug)]
pub struct AuthTimings {
    pub heartbeat_interval: Duration,
    pub launch_validate_timeout: Duration,
    /// How long [`Auth::check_player_session`] waits for the server's answer.
    /// Playback waits for that check, and starts anyway when it learns
    /// nothing, so this is short.
    pub session_check_timeout: Duration,
    /// Over P2P the request may have to connect first, which takes a few
    /// seconds through a relay, so it gets longer.
    pub p2p_session_check_timeout: Duration,
}

impl Default for AuthTimings {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(30),
            launch_validate_timeout: Duration::from_secs(8),
            session_check_timeout: Duration::from_secs(5),
            p2p_session_check_timeout: Duration::from_secs(10),
        }
    }
}

enum ValidateError {
    Cancelled,
    TimedOut,
    Api(ApiError),
}

pub struct Auth {
    me: Weak<Auth>,
    settings: Rc<dyn SettingsStore>,
    http: reqwest::Client,
    p2p: Rc<dyn P2pTransport>,
    timings: AuthTimings,
    changes: Changes,
    listeners: RefCell<Vec<AuthListener>>,

    launch_validation: RefCell<Option<CancellationToken>>,
    p2p_start: RefCell<Option<CancellationToken>>,
    /// Turns true when the latest start of the P2P session has ended.
    p2p_started: RefCell<Option<watch::Receiver<bool>>>,
    heartbeat: CancellationToken,

    mode: Cell<ConnectionMode>,
    host_text: RefCell<String>,
    server_id_text: RefCell<String>,
    password_text: RefCell<String>,
    token: RefCell<Option<String>>,
    host: RefCell<Option<Url>>,
    is_logging_in: Cell<bool>,
    error_message: RefCell<Option<String>>,
    is_validating_player_session: Cell<bool>,
    player_session_validation_error: RefCell<Option<String>>,
    player_session_token: RefCell<Option<String>>,
    is_starting_p2p: Cell<bool>,
    p2p_start_error: RefCell<Option<String>>,
    p2p_server_id: RefCell<Option<String>>,
}

impl Auth {
    /// Reads the stored sign-in and, on the core thread it is called on,
    /// starts what a launch needs: the P2P session, the validation of a
    /// stored player session, the heartbeat.
    pub fn new(
        settings: Rc<dyn SettingsStore>,
        http: reqwest::Client,
        p2p: Rc<dyn P2pTransport>,
        timings: AuthTimings,
        changes: Changes,
    ) -> Rc<Self> {
        let stored_mode = if settings.get(keys::MODE).as_deref() == Some("p2p") {
            ConnectionMode::P2p
        } else {
            ConnectionMode::Url
        };
        let host_text = settings.get(keys::HOST).unwrap_or_default();
        let stored_host = parsed_host(&host_text);
        let stored_server_id = settings.get(keys::P2P_SERVER_ID);
        let stored_token = settings.get(keys::TOKEN);
        let stored_player_token = settings.get(keys::PLAYER_SESSION_TOKEN);
        let is_p2p = stored_mode == ConnectionMode::P2p;

        let auth = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            settings,
            http,
            p2p,
            timings,
            changes,
            listeners: RefCell::new(Vec::new()),
            launch_validation: RefCell::new(None),
            p2p_start: RefCell::new(None),
            p2p_started: RefCell::new(None),
            heartbeat: CancellationToken::new(),
            mode: Cell::new(stored_mode),
            host_text: RefCell::new(host_text),
            server_id_text: RefCell::new(stored_server_id.clone().unwrap_or_default()),
            password_text: RefCell::new(String::new()),
            token: RefCell::new(stored_token),
            // Over P2P the host is the bridge's address, which is new with
            // every start: nothing can be sent, the launch validation
            // included, before `start_p2p` has set it.
            host: RefCell::new(if is_p2p { None } else { stored_host }),
            is_logging_in: Cell::new(false),
            error_message: RefCell::new(None),
            is_validating_player_session: Cell::new(false),
            player_session_validation_error: RefCell::new(None),
            player_session_token: RefCell::new(stored_player_token),
            is_starting_p2p: Cell::new(false),
            p2p_start_error: RefCell::new(None),
            p2p_server_id: RefCell::new(if is_p2p { stored_server_id } else { None }),
        });

        if is_p2p {
            auth.start_p2p();
        } else if auth.host.borrow().is_some()
            && auth.token.borrow().is_some()
            && auth.player_session_token.borrow().is_some()
        {
            // The window waits for this, so that a stale stored player
            // session is settled before anything browses or plays.
            auth.start_launch_validation();
        }

        let weak = Rc::downgrade(&auth);
        let stop = auth.heartbeat.clone();
        let interval = auth.timings.heartbeat_interval;
        start(async move {
            while unless_cancelled(&stop, tokio::time::sleep(interval))
                .await
                .is_some()
            {
                let Some(auth) = weak.upgrade() else {
                    return;
                };
                auth.check_player_session().await;
            }
        });
        auth
    }

    fn rc(&self) -> Rc<Self> {
        self.me.upgrade().expect("in use, so alive")
    }

    /// Hear of [`AuthEvent`]s.
    pub fn on_event(&self, listener: AuthListener) {
        self.listeners.borrow_mut().push(listener);
    }

    fn emit(&self, event: AuthEvent) {
        let listeners = self.listeners.borrow().clone();
        for listener in listeners {
            listener(event);
        }
    }

    /// The mode the sign-in screen shows, and the one a session was made in.
    pub fn mode(&self) -> ConnectionMode {
        self.mode.get()
    }

    pub fn set_mode(&self, mode: ConnectionMode) {
        self.changes.set(&self.mode, mode);
    }

    pub fn host_text(&self) -> String {
        self.host_text.borrow().clone()
    }

    pub fn set_host_text(&self, text: &str) {
        self.changes.replace(&self.host_text, text.to_owned());
    }

    /// The server's endpoint ID, for P2P.
    pub fn server_id_text(&self) -> String {
        self.server_id_text.borrow().clone()
    }

    pub fn set_server_id_text(&self, text: &str) {
        self.changes.replace(&self.server_id_text, text.to_owned());
    }

    pub fn password_text(&self) -> String {
        self.password_text.borrow().clone()
    }

    pub fn set_password_text(&self, text: &str) {
        self.changes.replace(&self.password_text, text.to_owned());
    }

    pub fn token(&self) -> Option<String> {
        self.token.borrow().clone()
    }

    pub fn host(&self) -> Option<Url> {
        self.host.borrow().clone()
    }

    pub fn is_logging_in(&self) -> bool {
        self.is_logging_in.get()
    }

    pub fn error_message(&self) -> Option<String> {
        self.error_message.borrow().clone()
    }

    pub fn is_validating_player_session(&self) -> bool {
        self.is_validating_player_session.get()
    }

    pub fn player_session_validation_error(&self) -> Option<String> {
        self.player_session_validation_error.borrow().clone()
    }

    pub fn player_session_token(&self) -> Option<String> {
        self.player_session_token.borrow().clone()
    }

    /// P2P only: the bridge of a signed-in session is being started. Until
    /// it is up there is no host to send a request to.
    pub fn is_starting_p2p(&self) -> bool {
        self.is_starting_p2p.get()
    }

    /// P2P only: why the bridge of a signed-in session could not be started.
    pub fn p2p_start_error(&self) -> Option<String> {
        self.p2p_start_error.borrow().clone()
    }

    /// The endpoint ID of the signed-in P2P session.
    pub fn p2p_server_id(&self) -> Option<String> {
        self.p2p_server_id.borrow().clone()
    }

    /// Signed in. Over P2P that is so before there is a host: see
    /// [`Self::is_starting_p2p`].
    pub fn is_authenticated(&self) -> bool {
        self.token.borrow().is_some()
            && match self.mode.get() {
                ConnectionMode::Url => self.host.borrow().is_some(),
                ConnectionMode::P2p => self.p2p_server_id.borrow().is_some(),
            }
    }

    /// A client for the signed-in session, or `None` when there is no host or
    /// token yet.
    pub fn create_client(&self) -> Option<Api> {
        let host = self.host()?;
        let token = self.token()?;
        let me = self.me.clone();
        Some(Api::new(
            self.http.clone(),
            host,
            token,
            Rc::new(move || {
                if let Some(auth) = me.upgrade() {
                    auth.end_session_for_unsupported_api_version();
                }
            }),
        ))
    }

    pub fn set_player_session_token(&self, value: Option<&str>) {
        let changed = self
            .changes
            .replace(&self.player_session_token, value.map(str::to_owned));
        self.settings.set(keys::PLAYER_SESSION_TOKEN, value);
        if changed {
            self.emit(AuthEvent::PlayerSessionTokenChanged);
        }
    }

    pub fn retry_player_session_validation(&self) {
        if self.player_session_token.borrow().is_none() {
            self.changes
                .replace(&self.player_session_validation_error, None);
            return;
        }
        self.start_launch_validation();
    }

    pub fn clear_and_continue_player_session(&self) {
        self.cancel_launch_validation();
        self.set_player_session_token(None);
        self.changes.set(&self.is_validating_player_session, false);
        self.changes
            .replace(&self.player_session_validation_error, None);
    }

    fn cancel_launch_validation(&self) {
        if let Some(validation) = self.launch_validation.take() {
            validation.cancel();
        }
    }

    fn start_launch_validation(&self) {
        self.cancel_launch_validation();
        let cancel = CancellationToken::new();
        *self.launch_validation.borrow_mut() = Some(cancel.clone());
        self.changes.set(&self.is_validating_player_session, true);
        self.changes
            .replace(&self.player_session_validation_error, None);
        let auth = self.rc();
        start(async move { auth.validate_stored_player_session(cancel).await });
    }

    async fn validate_stored_player_session(&self, cancel: CancellationToken) {
        if self.mode.get() == ConnectionMode::P2p {
            // Connecting over P2P can take longer than the validation's own
            // timeout allows, which is for the server's answer. So it is done
            // first; when it fails, the request below fails at once and says
            // so.
            self.p2p.wait_connected(P2P_CONNECT_TIMEOUT).await;
        }
        if cancel.is_cancelled() {
            return;
        }
        let mut error = None;
        if let (Some(client), Some(player_token)) =
            (self.create_client(), self.player_session_token())
        {
            let timeout = self.timings.launch_validate_timeout;
            match validate(&client, &player_token, timeout, Some(&cancel)).await {
                Ok(()) => {}
                Err(ValidateError::Cancelled) => return,
                Err(ValidateError::TimedOut) => {
                    error = Some("The server didn't respond in time.".to_owned());
                }
                Err(ValidateError::Api(api)) => match api.kind {
                    // The server's own word that the token is stale: clear it
                    // and go on.
                    ApiErrorKind::SessionDisplaced => self.set_player_session_token(None),
                    ApiErrorKind::Unauthorized => self.logout(),
                    // The client has already ended the session.
                    ApiErrorKind::UnsupportedApiVersion => {}
                    _ => error = Some(api.to_string()),
                },
            }
        }
        if cancel.is_cancelled() {
            return;
        }
        self.changes
            .replace(&self.player_session_validation_error, error);
        self.changes.set(&self.is_validating_player_session, false);
    }

    /// Ask the server whether this app still holds the player session, and
    /// drop the token when another device has claimed it, which is what the
    /// playback controller watches for.
    ///
    /// The heartbeat asks every 30 seconds. One moment cannot wait for it,
    /// because the token may have gone stale between two of them: audio about
    /// to start. Without the check playback would start on a session another
    /// device holds, and stop a few seconds in, at the first progress write.
    pub async fn check_player_session(&self) -> PlayerSessionCheck {
        if self.player_session_token.borrow().is_none() {
            return PlayerSessionCheck::Unknown;
        }
        // A P2P session that is being started has no address to ask at yet,
        // or one that is about to change.
        let starting = self.p2p_started.borrow().clone();
        if let Some(mut started) = starting {
            let _ = started.wait_for(|started| *started).await;
        }
        // The launch validation asks the same question, and holds the window
        // back until it has the answer.
        if self.is_validating_player_session.get() {
            return PlayerSessionCheck::Unknown;
        }
        let (Some(client), Some(player_token)) =
            (self.create_client(), self.player_session_token())
        else {
            return PlayerSessionCheck::Unknown;
        };
        // Over P2P the request connects on demand, or waits for a connection
        // that is being made, within the same timeout.
        let timeout = match self.mode.get() {
            ConnectionMode::P2p => self.timings.p2p_session_check_timeout,
            ConnectionMode::Url => self.timings.session_check_timeout,
        };
        match validate(&client, &player_token, timeout, None).await {
            Ok(()) => PlayerSessionCheck::Held,
            Err(ValidateError::Api(api)) if api.kind == ApiErrorKind::SessionDisplaced => {
                // The answer is about the token that was sent. A takeover
                // made here in the meantime holds another one.
                if self.player_session_token().as_deref() != Some(player_token.as_str()) {
                    return PlayerSessionCheck::Unknown;
                }
                self.set_player_session_token(None);
                PlayerSessionCheck::Displaced
            }
            Err(ValidateError::Api(api)) if api.kind == ApiErrorKind::Unauthorized => {
                self.logout();
                PlayerSessionCheck::Unknown
            }
            // Transient, or no answer in time: keep the token; the next check
            // asks again.
            Err(_) => PlayerSessionCheck::Unknown,
        }
    }

    pub async fn login(&self) {
        // Two sign-ins at once would share, and stop, one P2P session.
        if self.is_logging_in.get() {
            return;
        }
        match self.mode.get() {
            ConnectionMode::Url => self.login_with_url().await,
            ConnectionMode::P2p => self.login_with_p2p().await,
        }
    }

    fn set_error(&self, message: &str) {
        self.changes
            .replace(&self.error_message, Some(message.to_owned()));
    }

    async fn login_with_url(&self) {
        let password = self.password_text();
        let Some(base_url) = parsed_host(self.host_text().trim()) else {
            self.set_error("Enter a valid https:// host URL.");
            return;
        };
        if password.is_empty() {
            self.set_error("Enter the site password.");
            return;
        }

        self.changes.set(&self.is_logging_in, true);
        self.changes.replace(&self.error_message, None);
        if let Some(token) = self.request_token(&base_url, &password).await {
            self.p2p.stop().await;
            self.changes.replace(&self.p2p_server_id, None);
            self.settings.set(keys::P2P_SECRET_KEY, None);
            self.settings.set(keys::MODE, Some("url"));
            self.settings.set(keys::HOST, Some(base_url.as_str()));
            self.settings.set(keys::TOKEN, Some(&token));
            self.changes.replace(&self.host, Some(base_url));
            self.changes.replace(&self.token, Some(token));
            self.set_password_text("");
        }
        self.changes.set(&self.is_logging_in, false);
    }

    async fn login_with_p2p(&self) {
        let server_id = self.server_id_text().trim().to_lowercase();
        let password = self.password_text();
        if !self.p2p.is_endpoint_id(&server_id) {
            self.set_error(
                "Enter the server's endpoint ID: 64 letters and digits, as the server prints it.",
            );
            return;
        }
        if password.is_empty() {
            self.set_error("Enter the site password.");
            return;
        }

        self.changes.set(&self.is_logging_in, true);
        self.changes.replace(&self.error_message, None);
        self.sign_in_over_p2p(&server_id, &password).await;
        self.changes.set(&self.is_logging_in, false);
    }

    async fn sign_in_over_p2p(&self, server_id: &str, password: &str) {
        // A key for this attempt, kept only if it signs in: a server that
        // turned the sign-in down, or another one tried next, does not see
        // the same endpoint again.
        let secret_key = self.p2p.generate_secret_key();
        let base_url = match self.p2p.start(server_id, &secret_key).await {
            Ok(base_url) => base_url,
            Err(error) => {
                self.set_error(&error.to_string());
                return;
            }
        };
        // Checked first, so that an unreachable server is reported as that
        // and not as whatever the sign-in request fails with.
        if !self.p2p.wait_connected(P2P_CONNECT_TIMEOUT).await {
            self.p2p.stop().await;
            self.set_error(
                "Could not reach the server. Check the endpoint ID, and that the server is running with P2P enabled.",
            );
            return;
        }
        let Some(token) = self.request_token(&base_url, password).await else {
            self.p2p.stop().await;
            return;
        };
        // The bridge's address is not kept: the next launch starts a new one,
        // under the same key. (The stored host is the URL mode's, and stays
        // for its field.)
        self.settings.set(keys::MODE, Some("p2p"));
        self.settings.set(keys::P2P_SERVER_ID, Some(server_id));
        self.settings.set(keys::P2P_SECRET_KEY, Some(&secret_key));
        self.settings.set(keys::TOKEN, Some(&token));
        self.set_server_id_text(server_id);
        self.changes
            .replace(&self.p2p_server_id, Some(server_id.to_owned()));
        self.changes.replace(&self.p2p_start_error, None);
        self.changes.replace(&self.host, Some(base_url));
        self.changes.replace(&self.token, Some(token));
        self.set_password_text("");
    }

    /// The iroh key the signed-in P2P session runs under, kept until
    /// sign-out, so that every start of the session is the same endpoint
    /// instead of a new one. Signing in stores the key it succeeded with; one
    /// is made here only for a sign-in that came without, which is one given
    /// as launch arguments.
    fn p2p_secret_key(&self) -> String {
        if let Some(stored) = self.settings.get(keys::P2P_SECRET_KEY) {
            return stored;
        }
        let key = self.p2p.generate_secret_key();
        self.settings.set(keys::P2P_SECRET_KEY, Some(&key));
        key
    }

    /// Bring up the bridge of the signed-in P2P session: at launch and on
    /// Retry. The session's address changes, so the host does.
    pub fn start_p2p(&self) {
        let Some(server_id) = self.p2p_server_id() else {
            return;
        };
        if self.token.borrow().is_none() {
            return;
        }
        if let Some(previous) = self.p2p_start.take() {
            previous.cancel();
        }
        let cancel = CancellationToken::new();
        *self.p2p_start.borrow_mut() = Some(cancel.clone());
        // Only a first start holds the window back: a restart has a host
        // already, and the requests made across it fail and are retried as on
        // any network blip.
        let is_first_start = self.host.borrow().is_none();
        self.changes.set(&self.is_starting_p2p, is_first_start);
        self.changes.replace(&self.p2p_start_error, None);
        let (started, has_started) = watch::channel(false);
        *self.p2p_started.borrow_mut() = Some(has_started);
        let auth = self.rc();
        start(async move {
            auth.bring_up_p2p(&server_id, is_first_start, &cancel).await;
            started.send_replace(true);
        });
    }

    async fn bring_up_p2p(
        &self,
        server_id: &str,
        is_first_start: bool,
        cancel: &CancellationToken,
    ) {
        let secret_key = self.p2p_secret_key();
        match self.p2p.start(server_id, &secret_key).await {
            Ok(base_url) => {
                if cancel.is_cancelled() || self.p2p_server_id().as_deref() != Some(server_id) {
                    return;
                }
                self.changes.replace(&self.host, Some(base_url));
                self.changes.set(&self.is_starting_p2p, false);
                if is_first_start && self.player_session_token.borrow().is_some() {
                    // As at a URL-mode launch: a stored player session is
                    // checked before anything browses or plays. It connects
                    // first.
                    self.start_launch_validation();
                } else {
                    // Dial now, so that the first request does not wait for
                    // it. Whether it works is for the requests themselves to
                    // find out.
                    let p2p = self.p2p.clone();
                    start(async move {
                        p2p.wait_connected(P2P_CONNECT_TIMEOUT).await;
                    });
                }
            }
            Err(error) => {
                if cancel.is_cancelled() {
                    return;
                }
                self.changes.set(&self.is_starting_p2p, false);
                // A failed restart leaves no session either: the old one was
                // stopped to make room, so its address is dead. Without a
                // host nothing is sent, and the Retry screen shows.
                self.changes.replace(&self.host, None);
                self.changes
                    .replace(&self.p2p_start_error, Some(error.to_string()));
            }
        }
    }

    /// How the P2P session reaches the server right now, for the status
    /// dialog; `None` without a session, which is always so in URL mode.
    pub fn p2p_connection(&self) -> Option<P2pConnection> {
        match self.mode.get() {
            ConnectionMode::P2p => self.p2p.connection(),
            ConnectionMode::Url => None,
        }
    }

    /// Exchange the site password for the bearer token, the same request over
    /// a URL and over the P2P bridge. `None` with the error message set on
    /// failure.
    async fn request_token(&self, base_url: &Url, password: &str) -> Option<String> {
        #[derive(Deserialize)]
        struct TokenLogin {
            token: String,
        }
        let response = self
            .http
            .post(api_url(base_url, "auth/login"))
            .header(ACCEPT, "application/json")
            .json(&serde_json::json!({ "password": password }))
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                self.set_error(&format!(
                    "Could not reach host: {}",
                    transport_message(&error)
                ));
                return None;
            }
        };
        match response.status().as_u16() {
            200 => match response.json::<TokenLogin>().await {
                Ok(body) if !body.token.is_empty() => return Some(body.token),
                _ => self.set_error("Unexpected response from server."),
            },
            401 => self.set_error("Incorrect password."),
            400 => self.set_error(UNSUPPORTED_API_VERSION_MESSAGE),
            422 => self.set_error("Invalid login request."),
            status => self.set_error(&format!("Login failed (HTTP {status}).")),
        }
        None
    }

    pub fn logout(&self) {
        self.cancel_launch_validation();
        self.changes.set(&self.is_validating_player_session, false);
        self.changes
            .replace(&self.player_session_validation_error, None);
        // The token goes first: what listens for the player session token
        // going away must see a sign-out, not a takeover by another device.
        self.settings.set(keys::TOKEN, None);
        self.changes.replace(&self.token, None);
        self.emit(AuthEvent::SignedOut);
        self.set_player_session_token(None);
        self.set_password_text("");
        self.changes.replace(&self.error_message, None);
        if self.mode.get() == ConnectionMode::P2p {
            // The endpoint ID stays in its field for the next sign-in, like
            // the host does; the session, its address and its key go.
            self.settings.set(keys::P2P_SECRET_KEY, None);
            if let Some(starting) = self.p2p_start.take() {
                starting.cancel();
            }
            self.changes.replace(&self.p2p_server_id, None);
            self.changes.replace(&self.host, None);
            self.changes.set(&self.is_starting_p2p, false);
            self.changes.replace(&self.p2p_start_error, None);
            let p2p = self.p2p.clone();
            start(async move { p2p.stop().await });
        }
    }

    /// The server answered 400: it does not serve the API version this build
    /// speaks. That is not transient. It only changes when the app or the
    /// server is updated, so the session ends here and the sign-in screen
    /// says why. Nothing is kept to resume from.
    pub fn end_session_for_unsupported_api_version(&self) {
        self.logout();
        self.set_error(UNSUPPORTED_API_VERSION_MESSAGE);
    }

    /// Stop the heartbeat and the P2P session: the app is closing.
    pub async fn shutdown(&self) {
        self.heartbeat.cancel();
        self.cancel_launch_validation();
        if let Some(starting) = self.p2p_start.take() {
            starting.cancel();
        }
        self.p2p.stop().await;
    }
}

/// Ask the server about `player_token`, and give up after `timeout`.
async fn validate(
    client: &Api,
    player_token: &str,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<(), ValidateError> {
    let asking = tokio::time::timeout(timeout, client.validate_session(player_token));
    let answer = match cancel {
        Some(cancel) => unless_cancelled(cancel, asking)
            .await
            .ok_or(ValidateError::Cancelled)?,
        None => asking.await,
    };
    answer
        .map_err(|_| ValidateError::TimedOut)?
        .map_err(ValidateError::Api)
}

/// `text` as the URL of a host, when it is an http or https one.
fn parsed_host(text: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    let is_http = matches!(url.scheme(), "http" | "https");
    (is_http && url.host_str().is_some_and(|host| !host.is_empty())).then_some(url)
}

#[cfg(test)]
mod tests;
