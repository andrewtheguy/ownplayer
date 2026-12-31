//! The Status dialog: versions, when progress was last saved, and how the
//! server is reached. What it shows is read when it opens and when asked to;
//! nothing in it moves by itself.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use chrono::{DateTime, Local, Utc};
use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_base::start;
use ownplayer_desktop_client::api::ApiErrorKind;
use ownplayer_desktop_client::auth::{Auth, ConnectionMode};
use ownplayer_desktop_client::p2p::{P2pConnection, P2pPathKind, P2pState, duration_text};
use ownplayer_desktop_client::playback::Playback;
use ownplayer_desktop_window::PathState;
use ownplayer_desktop_window::view::ViewState;

use crate::VERSION;

const NOT_READ_YET: &str = "…";

pub struct Status {
    me: Weak<Status>,
    auth: Rc<Auth>,
    playback: Rc<Playback>,
    changes: Changes,
    server_version: RefCell<String>,
    server_error: RefCell<String>,
    asking: Cell<bool>,
    last_synced: Cell<Option<DateTime<Utc>>>,
    pending: Cell<usize>,
    /// `None` until it is first read; then the connection, if there is one.
    connection: RefCell<Option<Option<P2pConnection>>>,
    taken_at: RefCell<String>,
}

impl Status {
    pub fn new(auth: Rc<Auth>, playback: Rc<Playback>, changes: Changes) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            auth,
            playback,
            changes,
            server_version: RefCell::new(NOT_READ_YET.to_owned()),
            server_error: RefCell::new(String::new()),
            asking: Cell::new(false),
            last_synced: Cell::new(None),
            pending: Cell::new(0),
            connection: RefCell::new(None),
            taken_at: RefCell::new(String::new()),
        })
    }

    /// Read everything: the progress, then the server, which then has a
    /// connection to read.
    pub fn refresh(&self) {
        self.read_progress();
        let status = self.me.upgrade().expect("alive");
        start(async move {
            status.clone().ask_server_now().await;
            status.read_connection();
        });
    }

    pub fn ask_server(&self) {
        start(self.me.upgrade().expect("alive").ask_server_now());
    }

    async fn ask_server_now(self: Rc<Self>) {
        if self.asking.replace(true) {
            return;
        }
        self.changes
            .replace(&self.server_version, NOT_READ_YET.to_owned());
        let answer = match self.auth.create_client() {
            None => Some(Err("Not signed in.".to_owned())),
            Some(client) => match client.status().await {
                Ok(status) => Some(Ok(status.version)),
                Err(error) if error.kind == ApiErrorKind::Unauthorized => {
                    self.auth.logout();
                    None
                }
                Err(error) => Some(Err(error.to_string())),
            },
        };
        self.asking.set(false);
        let (version, error) = match answer {
            Some(Ok(version)) => (version, String::new()),
            Some(Err(error)) => ("Unavailable".to_owned(), error),
            None => return,
        };
        self.changes.replace(&self.server_version, version);
        self.changes.replace(&self.server_error, error);
    }

    pub fn read_progress(&self) {
        self.changes
            .set(&self.last_synced, self.playback.last_progress_synced_at());
        self.changes
            .set(&self.pending, self.playback.pending_progress_count());
    }

    pub fn read_connection(&self) {
        *self.connection.borrow_mut() = Some(self.auth.p2p_connection());
        *self.taken_at.borrow_mut() = Local::now().format("%H:%M:%S").to_string();
        self.changes.touch();
    }

    pub fn view(&self, view: &mut ViewState) {
        let status = &mut view.status;
        status.app_version = VERSION.into();
        status.server_version = self.server_version.borrow().as_str().into();
        status.server_error = self.server_error.borrow().as_str().into();
        status.last_synced = self
            .last_synced
            .get()
            .map_or_else(
                || "Not yet".to_owned(),
                |at| {
                    at.with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                },
            )
            .into();
        status.pending = match self.pending.get() {
            0 => "".into(),
            count => count.to_string().into(),
        };
        if self.auth.mode() == ConnectionMode::Url {
            status.p2p = false;
            status.connection_label = "API URL".into();
            status.connection_value = self
                .auth
                .host()
                .map_or_else(|| "None".to_owned(), |host| host.to_string())
                .into();
            return;
        }
        status.p2p = true;
        status.connection_label = "Server endpoint ID".into();
        status.connection_value = self
            .auth
            .p2p_server_id()
            .unwrap_or_else(|| "None".to_owned())
            .into();
        status.taken_at = self.taken_at.borrow().as_str().into();
        let connection = self.connection.borrow();
        let Some(connection) = &*connection else {
            status.p2p_state = NOT_READ_YET.into();
            return;
        };
        let Some(connection) = connection else {
            status.p2p_state = "Not started".into();
            return;
        };
        status.p2p_state = match connection.state {
            P2pState::Connected => "Connected",
            P2pState::Connecting => "Connecting",
            P2pState::Unreachable => "Unreachable",
        }
        .into();
        status.connected_for = connection
            .connected_for
            .map(duration_text)
            .unwrap_or_default()
            .into();
        // The one before is of interest only while there is none now.
        status.previous_connection = connection
            .previous_connected_for
            .filter(|_| connection.connected_for.is_none())
            .map(duration_text)
            .unwrap_or_default()
            .into();
        status.no_path = connection.paths.is_empty();
        view.status_paths = connection
            .paths
            .iter()
            .enumerate()
            .map(|(index, path)| PathState {
                id: format!("StatusPath_{index}").into(),
                active_id: format!("StatusPathActive_{index}").into(),
                kind: match path.kind {
                    P2pPathKind::Direct => 0,
                    P2pPathKind::Relay => 1,
                    P2pPathKind::Other => 2,
                },
                display: path.display.as_str().into(),
                active: path.selected,
            })
            .collect();
    }
}
