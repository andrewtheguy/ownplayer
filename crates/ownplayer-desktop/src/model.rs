//! What the window shows and what its controls do, without the window: the
//! sign-in and waiting screens, the browse pages, the player bar, the Now
//! playing page and the dialogs, over the sign-in and playback state.
//!
//! Lives on the app's thread. The window sends it [`Command`]s and is handed
//! a [`ViewState`] whenever something changed.

pub mod dialogs;
pub mod format;
pub mod library;
pub mod panel;
pub mod status;
pub mod uploads;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use chrono::Utc;
use ownplayer_desktop_base::audio_player::AudioPlayer;
use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_base::now_playing::RemoteCommand;
use ownplayer_desktop_base::start;
use ownplayer_desktop_client::auth::{Auth, ConnectionMode};
use ownplayer_desktop_client::catalog::Track;
use ownplayer_desktop_client::playback::Playback;
use ownplayer_desktop_window::command::Command;
use ownplayer_desktop_window::view::ViewState;
use ownplayer_desktop_window::{Action, DialogKind, Screen, Section};

use self::dialogs::{Dialog, Dialogs, Purpose};
use self::library::{Library, Rail};
use self::panel::Panel;
use self::status::Status;
use self::uploads::UploadQueue;
use crate::VERSION;

/// Closing the window quits the app. Elsewhere it only puts the window away, and
/// quitting is a choice of its own, which needs no question for what plays.
const CLOSING_QUITS: bool = !cfg!(any(target_os = "macos", windows));

/// What the app asks of the system around its window.
pub trait Shell {
    /// Open the system's dialog to choose audio files, which are answered
    /// with [`Command::Upload`].
    fn choose_audio_files(&self);
    fn quit(&self);
}

/// The waiting or failure screen in front of the browse pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    Login,
    P2pFailed,
    P2pStarting,
    Validating,
    ValidationFailed,
    Main,
}

pub struct Model {
    auth: Rc<Auth>,
    playback: Rc<Playback>,
    player: Rc<dyn AudioPlayer>,
    dialogs: Rc<Dialogs>,
    library: Rc<Library>,
    panel: Rc<Panel>,
    status: Rc<Status>,
    uploads: Rc<UploadQueue>,
    shell: Rc<dyn Shell>,
    changes: Changes,
    edits_seen: Cell<u64>,
}

impl Model {
    pub fn new(
        auth: Rc<Auth>,
        playback: Rc<Playback>,
        player: Rc<dyn AudioPlayer>,
        shell: Rc<dyn Shell>,
        changes: Changes,
        refresh_interval: Duration,
    ) -> Self {
        let dialogs = Rc::new(Dialogs::new(changes.clone()));
        let uploads = UploadQueue::new(auth.clone(), changes.clone());
        Self {
            library: Library::new(
                auth.clone(),
                playback.clone(),
                dialogs.clone(),
                uploads.clone(),
                changes.clone(),
                refresh_interval,
            ),
            panel: Panel::new(
                auth.clone(),
                playback.clone(),
                player.clone(),
                changes.clone(),
            ),
            status: Status::new(auth.clone(), playback.clone(), changes.clone()),
            auth,
            playback,
            player,
            dialogs,
            uploads,
            shell,
            changes,
            edits_seen: Cell::new(0),
        }
    }

    fn gate(&self) -> Gate {
        let auth = &self.auth;
        if !auth.is_authenticated() {
            Gate::Login
        } else if auth.mode() == ConnectionMode::P2p && auth.host().is_none() {
            if auth.p2p_start_error().is_some() {
                Gate::P2pFailed
            } else {
                Gate::P2pStarting
            }
        } else if auth.is_validating_player_session() {
            Gate::Validating
        } else if auth.player_session_validation_error().is_some() {
            Gate::ValidationFailed
        } else {
            Gate::Main
        }
    }

    /// Follow what changed since the last time; to be called before
    /// [`Self::view`].
    pub fn sync(&self) {
        let gate = self.gate();
        if gate == Gate::Login {
            // Signed out: nothing of the sign-in stays on screen.
            self.dialogs.close();
            self.uploads.clear();
        }
        self.library.sync(gate == Gate::Main);
        self.panel.sync();
    }

    pub fn handle(&self, command: Command) {
        match command {
            Command::Remote(remote) => self.handle_remote(remote),
            // Chosen before a sign-out, they are nobody's.
            Command::Upload(paths) => {
                if self.auth.is_authenticated() {
                    self.uploads.add(paths);
                }
            }
            Command::Ui {
                action,
                index,
                text,
                value,
            } => self.act(action, usize::try_from(index).unwrap_or(0), &text, value),
        }
        self.changes.touch();
    }

    fn handle_remote(&self, remote: RemoteCommand) {
        match remote {
            RemoteCommand::Play => self.player.remote_play(),
            RemoteCommand::Pause => self.player.remote_pause(),
            RemoteCommand::Toggle => {
                if self.player.is_playing() {
                    self.player.remote_pause();
                } else {
                    self.player.remote_play();
                }
            }
            RemoteCommand::Skip(seconds) => self.playback.skip(seconds),
            RemoteCommand::Seek(position) => self
                .playback
                .seek_to_milliseconds(position.as_millis() as i64),
        }
    }

    fn field_edited(&self) {
        self.edits_seen.set(self.edits_seen.get() + 1);
    }

    fn act(&self, action: Action, index: usize, text: &str, value: f32) {
        let (auth, playback, library, panel) =
            (&self.auth, &self.playback, &self.library, &self.panel);
        match action {
            Action::ModeUrl => auth.set_mode(ConnectionMode::Url),
            Action::ModeP2p => auth.set_mode(ConnectionMode::P2p),
            Action::HostEdited => {
                self.field_edited();
                auth.set_host_text(text);
            }
            Action::ServerIdEdited => {
                self.field_edited();
                auth.set_server_id_text(text);
            }
            Action::PasswordEdited => {
                self.field_edited();
                auth.set_password_text(text);
            }
            Action::Login => {
                let auth = auth.clone();
                start(async move { auth.login().await });
            }
            Action::GateRetry => match self.gate() {
                Gate::P2pFailed => auth.start_p2p(),
                Gate::ValidationFailed => auth.retry_player_session_validation(),
                _ => {}
            },
            Action::GateSecondary => match self.gate() {
                Gate::P2pFailed => auth.logout(),
                Gate::ValidationFailed => auth.clear_and_continue_player_session(),
                _ => {}
            },

            // The Now playing page lies over the browse pages: Back leaves
            // it, and going anywhere else does too.
            Action::Back if playback.is_expanded() => playback.set_is_expanded(false),
            Action::Back => library.back(),
            // The sidebar's: each leaves Now playing for its part of the app.
            Action::Home => {
                playback.set_is_expanded(false);
                library.go_home();
            }
            Action::OpenStations => {
                playback.set_is_expanded(false);
                library.open_stations();
            }
            // The top bar has no crumbs over Now playing.
            Action::OpenCrumb => {
                if !playback.is_expanded() {
                    library.open_crumb(index);
                }
            }
            Action::Refresh if playback.is_expanded() => panel.refresh(),
            Action::Refresh => library.refresh(),
            Action::OpenRow => library.open_row(index),
            Action::ToggleFavorite => library.toggle_favorite(index),
            Action::OpenFavorite => library.open_card(Rail::Favorites, index),
            Action::OpenInProgress => library.open_card(Rail::InProgress, index),
            Action::OpenCompleted => library.open_card(Rail::Completed, index),
            Action::RemoveInProgress => library.ask_remove(index),
            Action::RetryPage => library.retry(),
            Action::RetryRails => library.retry_rails(),
            Action::RetrySummaries => library.retry_summaries(),
            Action::PlayEpisode => library.play_episode(),
            Action::MarkEpisodeCompleted => library.mark_episode_completed(),
            Action::OpenUploads => {
                if library.has_uploads() {
                    playback.set_is_expanded(false);
                    library.open_uploads();
                }
            }
            Action::ChooseUploads => self.shell.choose_audio_files(),
            Action::DismissSending => self.uploads.dismiss(index as i32),
            Action::AskDeleteUpload => library.ask_delete_upload(index),

            // Only what is loaded has a Now playing page.
            Action::Expand => {
                if playback.current_track_id().is_some() {
                    playback.set_is_expanded(true);
                }
            }
            Action::Collapse => playback.set_is_expanded(false),
            Action::TakeOver => panel.claim(),
            Action::CancelDownload => playback.cancel_download(),
            Action::TogglePlayback => panel.toggle_playback(),
            Action::SkipBack => playback.skip(-15.0),
            Action::SkipForward => playback.skip(30.0),
            Action::Replay => playback.confirm_replay(),
            Action::MarkCompleted => playback.mark_completed(),
            Action::ShowTrackDetails => {
                match playback.current_track() {
                    Some(Track::Episode { episode, show }) => {
                        library.open_episode(episode, show, true);
                    }
                    Some(Track::Upload(_)) => library.open_uploads(),
                    None => return,
                }
                playback.set_is_expanded(false);
            }
            Action::PreviousChapter => panel.step_chapter(-1),
            Action::NextChapter => panel.step_chapter(1),
            Action::ScrubStart => panel.scrub_start(),
            Action::ScrubCommit => panel.scrub_commit(f64::from(value)),
            Action::SeekProgress => playback.seek_to_progress(f64::from(value)),
            Action::SeekChapter => panel.seek_chapter(index),

            Action::OpenStatus => {
                if self.dialogs.open(Dialog {
                    purpose: Purpose::Status,
                    title: "Status".to_owned(),
                    message: String::new(),
                    primary: Some("Refresh".to_owned()),
                    destructive: false,
                    secondary: None,
                    close: "Close".to_owned(),
                }) {
                    self.status.refresh();
                }
            }
            Action::AskSignOut => {
                self.dialogs.open(Dialog {
                    purpose: Purpose::SignOut,
                    title: "Sign out?".to_owned(),
                    message: "You'll need to enter the password again to sign back in.".to_owned(),
                    primary: Some("Sign out".to_owned()),
                    destructive: true,
                    secondary: None,
                    close: "Cancel".to_owned(),
                });
            }
            Action::AskQuit => {
                // Over any other: the window's own button asked.
                self.dialogs.close();
                // An upload is lost, playback goes on another time: with both,
                // the upload is what to ask about.
                let (title, message, close) = if self.uploads.is_busy() {
                    (
                        "Quit while uploading?",
                        "Files are still being uploaded. What is not finished is lost.",
                        "Keep uploading",
                    )
                } else if self.quitting_stops_playback() {
                    (
                        "Quit while playing?",
                        "Playback stops. The next time, it goes on from here.",
                        "Keep playing",
                    )
                } else {
                    // It ended since the window asked.
                    return self.shell.quit();
                };
                self.dialogs.open(Dialog {
                    purpose: Purpose::Quit,
                    title: title.to_owned(),
                    message: message.to_owned(),
                    primary: Some("Quit".to_owned()),
                    destructive: true,
                    secondary: None,
                    close: close.to_owned(),
                });
            }
            Action::DialogPrimary => match self.dialogs.current().map(|dialog| dialog.purpose) {
                // Refresh leaves the Status dialog open.
                Some(Purpose::Status) => self.status.refresh(),
                Some(Purpose::SignOut) => {
                    self.dialogs.close();
                    auth.logout();
                }
                Some(Purpose::RemoveInProgress(entry)) => {
                    self.dialogs.close();
                    library.remove_by_completing(entry);
                }
                Some(Purpose::DeleteUpload(upload)) => {
                    self.dialogs.close();
                    library.delete_upload(upload);
                }
                Some(Purpose::Quit) => {
                    self.dialogs.close();
                    self.shell.quit();
                }
                Some(Purpose::Alert) | None => self.dialogs.close(),
            },
            Action::DialogSecondary => {
                if let Some(Purpose::RemoveInProgress(entry)) =
                    self.dialogs.current().map(|dialog| dialog.purpose)
                {
                    self.dialogs.close();
                    library.remove_by_deleting(entry);
                }
            }
            Action::DialogClose => self.dialogs.close(),
            Action::StatusRefresh => self.status.refresh(),
            Action::StatusRefreshServer => self.status.ask_server(),
            Action::StatusRefreshProgress => self.status.read_progress(),
            Action::StatusRefreshConnection => self.status.read_connection(),
        }
    }

    /// Save where playback is and end the app's sessions: the app is closing.
    pub async fn shutdown(&self) {
        // Over the session that ends next.
        self.playback.shutdown().await;
        self.auth.shutdown().await;
    }

    /// Quitting would stop what plays, and may be by accident.
    fn quitting_stops_playback(&self) -> bool {
        CLOSING_QUITS && self.playback.is_playing_or_starting()
    }

    pub fn view(&self) -> ViewState {
        let mut view = ViewState::default();
        let auth = &self.auth;
        let gate = self.gate();
        view.version = format!("Version {VERSION}");
        view.fields.host = auth.host_text();
        view.fields.server_id = auth.server_id_text();
        view.fields.password = auth.password_text();
        view.fields.edits_seen = self.edits_seen.get();

        let p2p = auth.mode() == ConnectionMode::P2p;
        view.login.p2p = p2p;
        view.login.subtitle = if p2p {
            "Reach the server by its endpoint ID, with no URL, and sign in with the site password."
        } else {
            "Enter the server's URL and the site password."
        }
        .into();
        view.login.error = auth.error_message().unwrap_or_default().into();
        view.login.busy = auth.is_logging_in();
        view.login.submit_text = match (auth.is_logging_in(), p2p) {
            (false, _) => "Sign in",
            (true, true) => "Connecting…",
            (true, false) => "Signing in…",
        }
        .into();
        view.login.version = view.version.as_str().into();

        view.screen = match gate {
            Gate::Login => Screen::Login,
            Gate::P2pStarting | Gate::Validating => Screen::Waiting,
            Gate::P2pFailed | Gate::ValidationFailed => Screen::Failure,
            Gate::Main => Screen::Main,
        };
        match gate {
            Gate::P2pStarting => view.gate.message = "Starting P2P…".into(),
            Gate::Validating => view.gate.message = "Restoring playback session…".into(),
            Gate::P2pFailed => {
                view.gate.title = "Couldn't start P2P".into();
                view.gate.message = auth.p2p_start_error().unwrap_or_default().into();
                view.gate.secondary = "Sign out".into();
                view.gate.secondary_id = "GateSignOut".into();
            }
            Gate::ValidationFailed => {
                view.gate.title = "Couldn't restore your playback session".into();
                view.gate.message = auth
                    .player_session_validation_error()
                    .unwrap_or_default()
                    .into();
                view.gate.secondary = "Clear and continue".into();
                view.gate.secondary_id = "GateClear".into();
            }
            Gate::Login | Gate::Main => {}
        }
        if gate != Gate::Main {
            return view;
        }

        view.header.has_uploads = self.library.has_uploads();
        view.confirm_close = self.uploads.is_busy() || self.quitting_stops_playback();
        self.library.view(&mut view, Utc::now());
        self.panel.view(&mut view);
        if view.player.expanded {
            // Now playing lies over the browse pages and is none of them:
            // the top bar names it, and Back leaves it.
            view.header.title = view.player.title.clone();
            view.header.section = Section::None;
            view.header.can_go_back = true;
        } else {
            view.header.title = self.library.title().into();
            view.header.section = self.library.section();
            view.header.can_go_back = self.library.can_go_back();
            view.header.refreshing = self.library.is_refreshing();
            view.crumbs = self.library.crumbs();
        }

        if let Some(dialog) = self.dialogs.current() {
            if dialog.purpose == Purpose::Status {
                view.dialog.kind = DialogKind::Status;
                self.status.view(&mut view);
            } else {
                view.dialog.kind = DialogKind::Message;
            }
            view.dialog.title = dialog.title.into();
            view.dialog.message = dialog.message.into();
            view.dialog.primary = dialog.primary.unwrap_or_default().into();
            view.dialog.destructive = dialog.destructive;
            view.dialog.secondary = dialog.secondary.unwrap_or_default().into();
            view.dialog.close = dialog.close.into();
        }
        view
    }
}

#[cfg(test)]
mod tests;
