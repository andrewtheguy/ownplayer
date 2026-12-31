//! The one dialog the window shows at a time.

use std::cell::RefCell;

use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_client::catalog::{RecentEpisode, Upload};

/// What a dialog is for: what its buttons do.
#[derive(Clone, Debug, PartialEq)]
pub enum Purpose {
    /// Something to read; its one button closes it.
    Alert,
    SignOut,
    /// Take an episode off Continue listening.
    RemoveInProgress(RecentEpisode),
    DeleteUpload(Upload),
    /// Quit the app while it plays or files are being uploaded.
    Quit,
    /// The Status dialog, which has its own content.
    Status,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dialog {
    pub purpose: Purpose,
    pub title: String,
    pub message: String,
    pub primary: Option<String>,
    /// The primary button deletes or ends something.
    pub destructive: bool,
    pub secondary: Option<String>,
    pub close: String,
}

pub struct Dialogs {
    changes: Changes,
    current: RefCell<Option<Dialog>>,
}

impl Dialogs {
    pub fn new(changes: Changes) -> Self {
        Self {
            changes,
            current: RefCell::new(None),
        }
    }

    pub fn current(&self) -> Option<Dialog> {
        self.current.borrow().clone()
    }

    /// Show `dialog`, unless one is open already: then nothing is shown, and
    /// the answer is false.
    pub fn open(&self, dialog: Dialog) -> bool {
        if self.current.borrow().is_some() {
            return false;
        }
        self.changes.replace(&self.current, Some(dialog));
        true
    }

    pub fn alert(&self, title: &str, message: &str) {
        self.open(Dialog {
            purpose: Purpose::Alert,
            title: title.to_owned(),
            message: message.to_owned(),
            primary: None,
            destructive: false,
            secondary: None,
            close: "OK".to_owned(),
        });
    }

    pub fn close(&self) {
        self.changes.replace(&self.current, None);
    }
}
