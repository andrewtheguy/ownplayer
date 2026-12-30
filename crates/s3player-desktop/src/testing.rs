//! What the tests put in place of the server, the P2P core, the audio player
//! and the settings file.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use reqwest::Url;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::LocalFuture;
use crate::audio_player::{AudioPlayer, PlayerEvent, PlayerListener};
use crate::p2p::{P2pConnection, P2pStartError, P2pState, P2pTransport};
use crate::settings::SettingsStore;

/// Run a test on a core thread of its own.
pub fn run(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, test);
}

/// Poll until `condition` holds; fail after five seconds.
pub async fn wait_until(condition: impl Fn() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// One request the fake server was sent.
#[derive(Clone, Debug)]
pub struct Call {
    pub method: String,
    /// The path with its query.
    pub path: String,
    pub authorization: Option<String>,
    pub player_session: Option<String>,
    pub body: String,
}

/// What the fake server answers a call with.
pub enum Reply {
    Json(String),
    Status(u16),
    /// 422, with the reason the server gives.
    Refused(&'static str),
    Audio(Vec<u8>, &'static str),
    /// No answer: the connection is closed, as for a server out of reach.
    Drop,
}

impl Reply {
    pub fn json(json: &str) -> Self {
        Self::Json(json.to_owned())
    }

    pub fn ok() -> Self {
        Self::json(r#"{"status":"ok"}"#)
    }
}

type Hold = Rc<dyn Fn(&Call) -> LocalFuture<'static, ()>>;

struct Shared {
    respond: Box<dyn Fn(&Call) -> Reply>,
    calls: RefCell<Vec<Call>>,
    hold: RefCell<Option<Hold>>,
    unread: Cell<Option<&'static str>>,
}

/// An HTTP server on a loopback port, answered by a function, which records
/// what it was asked.
pub struct FakeServer {
    shared: Rc<Shared>,
    port: u16,
    accepting: JoinHandle<()>,
}

impl FakeServer {
    pub fn new(respond: impl Fn(&Call) -> Reply + 'static) -> Self {
        let shared = Rc::new(Shared {
            respond: Box::new(respond),
            calls: RefCell::new(Vec::new()),
            hold: RefCell::new(None),
            unread: Cell::new(None),
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let serving = shared.clone();
        let accepting = tokio::task::spawn_local(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let shared = serving.clone();
                tokio::task::spawn_local(async move {
                    let service = service_fn(move |request| answer(shared.clone(), request));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            shared,
            port,
            accepting,
        }
    }

    pub fn url(&self) -> Url {
        Url::parse(&format!("http://127.0.0.1:{}/", self.port)).unwrap()
    }

    /// A client that makes a connection per request, so that each call
    /// arrives once.
    pub fn client(&self) -> reqwest::Client {
        crate::api::http_client()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap()
    }

    pub fn calls(&self) -> Vec<Call> {
        self.shared.calls.borrow().clone()
    }

    pub fn calls_to(&self, method: &str, path_suffix: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == method && call.path.ends_with(path_suffix))
            .collect()
    }

    /// Awaited before a call is answered: a server that takes its time, or
    /// never answers.
    pub fn hold(&self, hold: impl Fn(&Call) -> LocalFuture<'static, ()> + 'static) {
        *self.shared.hold.borrow_mut() = Some(Rc::new(hold));
    }

    /// Take nothing of the body of a call whose path ends with `path_suffix`,
    /// and never answer it.
    pub fn leave_unread(&self, path_suffix: &'static str) {
        self.shared.unread.set(Some(path_suffix));
    }

    pub fn hold_nothing(&self) {
        *self.shared.hold.borrow_mut() = None;
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

async fn answer(
    shared: Rc<Shared>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, std::io::Error> {
    let header = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let mut call = Call {
        method: request.method().to_string(),
        path: request
            .uri()
            .path_and_query()
            .map(|path| path.to_string())
            .unwrap_or_default(),
        authorization: header("authorization"),
        player_session: header("x-player-session"),
        body: String::new(),
    };
    if shared
        .unread
        .get()
        .is_some_and(|suffix| call.path.ends_with(suffix))
    {
        std::future::pending::<()>().await;
    }
    let body = request
        .into_body()
        .collect()
        .await
        .map_err(std::io::Error::other)?;
    call.body = String::from_utf8_lossy(&body.to_bytes()).into_owned();
    shared.calls.borrow_mut().push(call.clone());

    let hold = shared.hold.borrow().clone();
    if let Some(hold) = hold {
        hold(&call).await;
    }
    let response = |status: u16, content_type: Option<&str>, body: Vec<u8>| {
        let mut response = Response::builder().status(status);
        if let Some(content_type) = content_type {
            response = response.header("content-type", content_type);
        }
        Ok(response.body(Full::new(Bytes::from(body))).unwrap())
    };
    match (shared.respond)(&call) {
        Reply::Json(json) => response(200, Some("application/json"), json.into_bytes()),
        Reply::Status(status) => response(status, None, Vec::new()),
        Reply::Refused(detail) => {
            let body = serde_json::json!({ "detail": detail }).to_string();
            response(422, Some("application/json"), body.into_bytes())
        }
        Reply::Audio(bytes, media_type) => response(200, Some(media_type), bytes),
        Reply::Drop => Err(std::io::Error::other("offline")),
    }
}

/// Something a test opens later, for a [`FakeServer::hold`] to wait on.
#[derive(Clone)]
pub struct Gate(watch::Sender<bool>);

impl Gate {
    pub fn new() -> Self {
        Self(watch::Sender::new(false))
    }

    pub fn open(&self) {
        self.0.send_replace(true);
    }

    /// Resolves once the gate is open.
    pub fn passed(&self) -> LocalFuture<'static, ()> {
        let mut open = self.0.subscribe();
        Box::pin(async move {
            let _ = open.wait_for(|open| *open).await;
        })
    }
}

#[derive(Default)]
pub struct MemorySettings {
    values: RefCell<HashMap<String, String>>,
}

impl SettingsStore for MemorySettings {
    fn get(&self, key: &str) -> Option<String> {
        self.values.borrow().get(key).cloned()
    }

    fn set(&self, key: &str, value: Option<&str>) {
        let mut values = self.values.borrow_mut();
        match value {
            Some(value) => values.insert(key.to_owned(), value.to_owned()),
            None => values.remove(key),
        };
    }
}

pub struct FakeP2p {
    pub bridge: Url,
    pub reachable: Cell<bool>,
    pub start_error: RefCell<Option<String>>,
    /// The server ID and secret key of each start.
    pub starts: RefCell<Vec<(String, String)>>,
    pub stops: Cell<u32>,
    keys: Cell<u8>,
}

impl Default for FakeP2p {
    fn default() -> Self {
        Self {
            bridge: Url::parse("http://127.0.0.1:45000").unwrap(),
            reachable: Cell::new(true),
            start_error: RefCell::new(None),
            starts: RefCell::new(Vec::new()),
            stops: Cell::new(0),
            keys: Cell::new(0),
        }
    }
}

impl FakeP2p {
    /// A transport whose bridge is the fake server.
    pub fn bridged_to(server: &FakeServer) -> Self {
        Self {
            bridge: server.url(),
            ..Self::default()
        }
    }
}

impl P2pTransport for FakeP2p {
    fn is_endpoint_id(&self, text: &str) -> bool {
        text.len() == 64 && text.chars().all(|c| c.is_ascii_hexdigit())
    }

    fn generate_secret_key(&self) -> String {
        let key = self.keys.get();
        self.keys.set(key + 1);
        char::from(b'a' + key).to_string().repeat(64)
    }

    fn start<'a>(
        &'a self,
        server_id: &'a str,
        secret_key: &'a str,
    ) -> LocalFuture<'a, Result<Url, P2pStartError>> {
        Box::pin(async move {
            if let Some(error) = self.start_error.borrow().clone() {
                return Err(P2pStartError(error));
            }
            self.starts
                .borrow_mut()
                .push((server_id.to_owned(), secret_key.to_owned()));
            Ok(self.bridge.clone())
        })
    }

    fn wait_connected(&self, _timeout: Duration) -> LocalFuture<'_, bool> {
        Box::pin(async move { self.reachable.get() })
    }

    fn connection(&self) -> Option<P2pConnection> {
        Some(P2pConnection {
            state: P2pState::Connected,
            paths: Vec::new(),
            connected_for: Some(Duration::from_secs(83)),
            previous_connected_for: None,
        })
    }

    fn stop(&self) -> LocalFuture<'_, ()> {
        Box::pin(async move { self.stops.set(self.stops.get() + 1) })
    }
}

/// A player that plays nothing: its clock is whatever the test sets.
pub struct FakePlayer {
    playing: Cell<bool>,
    pub elapsed: Cell<f64>,
    pub duration: Cell<f64>,
    finished: Cell<bool>,
    /// Set for a file it cannot play.
    pub unsupported_reason: RefCell<Option<String>>,
    loaded: Cell<bool>,
    remote_play_enabled: Cell<bool>,
    prepared_path: RefCell<Option<PathBuf>>,
    listener: RefCell<Option<PlayerListener>>,
}

impl Default for FakePlayer {
    fn default() -> Self {
        Self {
            playing: Cell::new(false),
            elapsed: Cell::new(0.0),
            duration: Cell::new(120.0),
            finished: Cell::new(false),
            unsupported_reason: RefCell::new(None),
            loaded: Cell::new(false),
            remote_play_enabled: Cell::new(false),
            prepared_path: RefCell::new(None),
            listener: RefCell::new(None),
        }
    }
}

impl FakePlayer {
    pub fn remote_play_enabled(&self) -> bool {
        self.remote_play_enabled.get()
    }

    pub fn prepared_file_name(&self) -> Option<String> {
        let path = self.prepared_path.borrow();
        Some(path.as_ref()?.file_name()?.to_str()?.to_owned())
    }

    /// Playback ran to the end, as the real player reports it: the pause
    /// first, then the end.
    pub fn finish_playback(&self) {
        self.elapsed.set(self.duration.get());
        self.finished.set(true);
        self.playing.set(false);
        self.raise(PlayerEvent::PlayingChanged);
        self.raise(PlayerEvent::FinishedChanged);
    }

    /// The sound device went away, and no other could be opened.
    pub fn lose_output(&self) {
        self.playing.set(false);
        self.raise(PlayerEvent::PlayingChanged);
        self.raise(PlayerEvent::OutputUnavailable);
    }

    fn raise(&self, event: PlayerEvent) {
        let listener = self.listener.borrow().clone();
        if let Some(listener) = listener {
            listener(event);
        }
    }
}

impl AudioPlayer for FakePlayer {
    fn remote_play(&self) {
        if self.loaded.get() && !self.playing.get() {
            self.raise(PlayerEvent::StartRequested);
        }
    }

    fn remote_pause(&self) {
        if !self.loaded.get() {
            return;
        }
        if self.playing.get() {
            self.toggle_playback();
        } else {
            self.raise(PlayerEvent::PauseWhilePaused);
        }
    }

    fn is_playing(&self) -> bool {
        self.playing.get()
    }

    fn elapsed_seconds(&self) -> f64 {
        self.elapsed.get()
    }

    fn duration_seconds(&self) -> f64 {
        self.duration.get()
    }

    fn has_finished_playback(&self) -> bool {
        self.finished.get()
    }

    fn playback_unsupported(&self) -> bool {
        self.unsupported_reason.borrow().is_some()
    }

    fn unsupported_reason(&self) -> Option<String> {
        self.unsupported_reason.borrow().clone()
    }

    fn has_loaded_audio(&self) -> bool {
        self.loaded.get()
    }

    fn set_listener(&self, listener: Option<PlayerListener>) {
        *self.listener.borrow_mut() = listener;
    }

    fn prepare(&self, path: &Path, resume_at_seconds: f64, _title: &str, _artist: &str) {
        self.stop();
        *self.prepared_path.borrow_mut() = Some(path.to_owned());
        self.loaded.set(true);
        self.elapsed.set(resume_at_seconds);
    }

    fn toggle_playback(&self) {
        if !self.loaded.get() {
            return;
        }
        if !self.playing.get() && self.finished.get() {
            self.seek_to_seconds(0.0);
        }
        self.playing.set(!self.playing.get());
        self.raise(PlayerEvent::PlayingChanged);
    }

    fn stop(&self) {
        self.loaded.set(false);
        *self.prepared_path.borrow_mut() = None;
        self.elapsed.set(0.0);
        self.finished.set(false);
        if self.playing.get() {
            self.playing.set(false);
            self.raise(PlayerEvent::PlayingChanged);
        }
    }

    fn seek_to_progress(&self, progress: f64) {
        self.seek_to_seconds(progress * self.duration.get());
    }

    fn seek_to_seconds(&self, seconds: f64) {
        let target = seconds.clamp(0.0, self.duration.get());
        self.elapsed.set(target);
        if target < self.duration.get() && self.finished.replace(false) {
            self.raise(PlayerEvent::FinishedChanged);
        }
    }

    fn skip(&self, seconds: f64) {
        self.seek_to_seconds(self.elapsed.get() + seconds);
    }

    fn set_resume_position(&self, seconds: f64) {
        self.seek_to_seconds(seconds);
    }

    fn set_remote_play_command_enabled(&self, enabled: bool) {
        self.remote_play_enabled.set(enabled);
    }
}
