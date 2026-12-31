//! What the window sends to the app's thread.

use std::path::PathBuf;

use ownplayer_desktop_base::now_playing::RemoteCommand;

use crate::Action;

/// What the window, or the system's media controls, ask for.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// A control of the window: what it is, and its row, text or value where
    /// it has one.
    Ui {
        action: Action,
        index: i32,
        text: String,
        value: f32,
    },
    Remote(RemoteCommand),
    /// The files chosen in the system's dialog, to be uploaded.
    Upload(Vec<PathBuf>),
}

impl Command {
    pub fn ui(action: Action) -> Self {
        Self::Ui {
            action,
            index: 0,
            text: String::new(),
            value: 0.0,
        }
    }
}
