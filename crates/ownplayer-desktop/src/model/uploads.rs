//! The files on their way to the server: picked by the user, sent one after
//! another whatever page is open, each shown until it is there or taken off.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_base::{start, unless_cancelled};
use ownplayer_desktop_client::api::ApiErrorKind;
use ownplayer_desktop_client::auth::Auth;
use ownplayer_desktop_window::SendingState;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The file types that can be uploaded: those the server takes, which are
/// those this app plays.
pub const EXTENSIONS: [&str; 3] = ["m4a", "ogg", "mp3"];
/// The largest file S3 takes in one piece.
const MAX_BYTES: u64 = 5 << 30;
/// How often what was sent is looked at.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
/// How long an upload may stand still. The server gives one up after 60
/// seconds, so past this there is nobody left to tell us.
const STALL_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the answer may take once all is sent. A proxy may pass the file on
/// only now, and the storage has to take it in.
const FINISH_TIMEOUT: Duration = Duration::from_secs(30 * 60);

enum State {
    Waiting,
    /// The percentage sent.
    Sending(u64),
    Failed(String),
}

struct Item {
    number: i32,
    path: PathBuf,
    state: State,
    cancel: CancellationToken,
}

pub struct UploadQueue {
    me: Weak<UploadQueue>,
    auth: Rc<Auth>,
    changes: Changes,
    items: RefCell<Vec<Item>>,
    next_number: Cell<i32>,
    /// A task is sending the files that wait.
    running: Cell<bool>,
    finished: Cell<u32>,
}

/// The name a file is uploaded under.
fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn is_supported(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// The supported types, as the window lists them.
pub fn types_text() -> String {
    EXTENSIONS
        .map(|extension| format!(".{extension}"))
        .join(", ")
}

impl UploadQueue {
    pub fn new(auth: Rc<Auth>, changes: Changes) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            auth,
            changes,
            items: RefCell::new(Vec::new()),
            next_number: Cell::new(0),
            running: Cell::new(false),
            finished: Cell::new(0),
        })
    }

    /// Bumped each time a file has reached the server.
    pub fn finished(&self) -> u32 {
        self.finished.get()
    }

    /// Files are being sent or wait for it: closing the app would lose them.
    pub fn is_busy(&self) -> bool {
        self.items
            .borrow()
            .iter()
            .any(|item| !matches!(item.state, State::Failed(_)))
    }

    pub fn add(&self, paths: Vec<PathBuf>) {
        for path in paths {
            let number = self.next_number.get();
            self.next_number.set(number + 1);
            let state = if is_supported(&path) {
                State::Waiting
            } else {
                State::Failed(format!("Not a supported type ({}).", types_text()))
            };
            self.items.borrow_mut().push(Item {
                number,
                path,
                state,
                cancel: CancellationToken::new(),
            });
        }
        self.changes.touch();
        if !self.running.replace(true) {
            start(self.me.upgrade().expect("alive").run());
        }
    }

    /// Take a file off: one being sent is stopped, and leaves nothing on the
    /// server. Not one that is all sent: the server may have stored it.
    pub fn dismiss(&self, number: i32) {
        self.items.borrow_mut().retain(|item| {
            if item.number != number || matches!(item.state, State::Sending(100)) {
                return true;
            }
            item.cancel.cancel();
            false
        });
        self.changes.touch();
    }

    /// Stop and forget everything: the user signed out.
    pub fn clear(&self) {
        let items = self.items.take();
        if !items.is_empty() {
            items.iter().for_each(|item| item.cancel.cancel());
            self.changes.touch();
        }
    }

    fn set_state(&self, number: i32, state: State) {
        if let Some(item) = self
            .items
            .borrow_mut()
            .iter_mut()
            .find(|item| item.number == number)
        {
            item.state = state;
        }
        self.changes.touch();
    }

    /// The file to send next, marked as being sent.
    fn next(&self) -> Option<(i32, PathBuf, CancellationToken)> {
        let mut items = self.items.borrow_mut();
        let item = items
            .iter_mut()
            .find(|item| matches!(item.state, State::Waiting))?;
        item.state = State::Sending(0);
        self.changes.touch();
        Some((item.number, item.path.clone(), item.cancel.clone()))
    }

    async fn run(self: Rc<Self>) {
        while let Some((number, path, cancel)) = self.next() {
            // Taken off meanwhile: it is not in the list any more.
            let Some(result) = unless_cancelled(&cancel, self.send(number, &path)).await else {
                continue;
            };
            match result {
                Ok(()) => {
                    self.items.borrow_mut().retain(|item| item.number != number);
                    self.changes.set(&self.finished, self.finished.get() + 1);
                }
                Err(message) => self.set_state(number, State::Failed(message)),
            }
        }
        self.running.set(false);
    }

    /// Send one file. The error is for the user.
    async fn send(&self, number: i32, path: &Path) -> Result<(), String> {
        let Some(client) = self.auth.create_client() else {
            return Err("Not signed in.".to_owned());
        };
        let cannot_read = |error: std::io::Error| format!("Cannot read the file: {error}");
        let file = tokio::fs::File::open(path).await.map_err(cannot_read)?;
        let metadata = file.metadata().await.map_err(cannot_read)?;
        let length = metadata.len();
        if !metadata.is_file() {
            return Err("Not a file.".to_owned());
        }
        if length == 0 {
            return Err("The file is empty.".to_owned());
        }
        if length > MAX_BYTES {
            return Err("Larger than 5 GB.".to_owned());
        }

        let sent = Arc::new(AtomicU64::new(0));
        let name = file_name(path);
        let mut upload = std::pin::pin!(client.upload(&name, file, length, sent.clone()));
        let mut seen = 0;
        let mut moved_at = Instant::now();
        let result = loop {
            tokio::select! {
                result = &mut upload => break result,
                () = tokio::time::sleep(PROGRESS_INTERVAL) => {}
            }
            let now = sent.load(Ordering::Relaxed);
            let limit = if now < length {
                STALL_TIMEOUT
            } else {
                FINISH_TIMEOUT
            };
            if now != seen {
                seen = now;
                moved_at = Instant::now();
                self.set_state(number, State::Sending(now * 100 / length));
            } else if moved_at.elapsed() >= limit {
                return Err("The upload stopped moving. Try again.".to_owned());
            }
        };
        match result {
            Ok(_) => Ok(()),
            Err(error) => {
                if error.kind == ApiErrorKind::Unauthorized {
                    self.auth.logout();
                }
                Err(error.to_string())
            }
        }
    }

    pub fn view(&self) -> Vec<SendingState> {
        self.items
            .borrow()
            .iter()
            .map(|item| {
                let name = file_name(&item.path);
                let (text, fraction, action) = match &item.state {
                    State::Waiting => ("Waiting…".to_owned(), 0.0, "Cancel"),
                    // All of it is out, and the server is storing it.
                    State::Sending(100) => ("Finishing…".to_owned(), 1.0, "Cancel"),
                    State::Sending(percent) => (
                        format!("Uploading {percent}%"),
                        *percent as f32 / 100.0,
                        "Cancel",
                    ),
                    State::Failed(message) => (message.clone(), -1.0, "Dismiss"),
                };
                SendingState {
                    number: item.number,
                    id: format!("Sending_{}", item.number).into(),
                    status_id: format!("SendingStatus_{}", item.number).into(),
                    dismiss_id: if matches!(item.state, State::Sending(100)) {
                        "".into()
                    } else {
                        format!("SendingDismiss_{}", item.number).into()
                    },
                    dismiss_label: format!("{action} {name}").into(),
                    name: name.into(),
                    text: text.into(),
                    failed: matches!(item.state, State::Failed(_)),
                    fraction,
                }
            })
            .collect()
    }
}
