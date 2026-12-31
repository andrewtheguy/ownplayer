//! The player, as one object for the whole app. Owns the current track, the
//! session state machine, the download-then-play sequence, the progress
//! lifecycle, and the on-disk snapshot and pending-progress queue that back
//! offline use.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::Duration;

use chrono::{DateTime, Utc};
use ownplayer_desktop_base::audio_player::{AudioPlayer, PlayerEvent};
use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_base::{start, unless_cancelled};
use tokio_util::sync::CancellationToken;

use crate::api::{Api, ApiError, ApiErrorKind};
use crate::auth::{Auth, AuthEvent, PlayerSessionCheck};
use crate::catalog::{Chapter, Progress, ProgressRequest, Track, TrackId};
use crate::downloader::{AudioDownloader, DownloadError};
use crate::settings::SettingsStore;
use crate::stores::{PendingProgressEntry, PendingProgressStore, PlaybackSnapshot, SnapshotStore};

const LAST_PROGRESS_SYNCED_AT_KEY: &str = "playback.lastProgressSyncedAt";

/// How long a session check may take before the window shows that Play is
/// waiting for it, so that a quick answer does not flash the controls.
const SESSION_CHECK_INDICATOR_DELAY: Duration = Duration::from_millis(300);

/// What the window says when nothing can be heard, until something plays.
const NO_SOUND_DEVICE: &str =
    "Paused: no sound device could be opened. Check the sound output, then press Play.";

/// Whether this app holds the server's one player session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Inactive,
    Activating,
    Active,
    /// Another device took the session over.
    Displaced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackPhase {
    Idle,
    Preparing,
    Downloading,
    Ready,
    /// The track could not be downloaded and there is no copy of it.
    Offline,
}

pub struct Playback {
    me: Weak<Playback>,
    auth: Rc<Auth>,
    player: Rc<dyn AudioPlayer>,
    downloader: AudioDownloader,
    snapshot_store: SnapshotStore,
    pending_progress: PendingProgressStore,
    settings: Rc<dyn SettingsStore>,
    progress_save_interval: Duration,
    changes: Changes,

    current_track: RefCell<Option<Track>>,
    session_state: Cell<SessionState>,
    load_error: RefCell<Option<String>>,
    replay_confirm_needed: Cell<bool>,
    phase: Cell<PlaybackPhase>,
    download_fraction: Cell<f64>,
    is_offline: Cell<bool>,
    cached_chapters: RefCell<Vec<Chapter>>,
    current_audio_format: RefCell<Option<String>>,
    is_expanded: Cell<bool>,
    completion_tick: Cell<u32>,
    current_track_tick: Cell<u32>,
    last_progress_synced_at: Cell<Option<DateTime<Utc>>>,
    is_confirming_session: Cell<bool>,

    progress_timer: RefCell<Option<CancellationToken>>,
    inflight_play: RefCell<Option<CancellationToken>>,
    last_saved_position_ms: Cell<i64>,
    last_ticked: RefCell<Option<TrackId>>,
    resume_position_ms: Cell<i64>,
    /// The track the user chose to replay while its audio was not loaded.
    /// What the server says of it on the way to loading it, that it is
    /// completed and where it stopped, is not what it starts from.
    replaying: RefCell<Option<TrackId>>,
    suppress_next_pause_progress_save: Cell<bool>,
    /// The track whose completion, manual or at its natural end, is being
    /// saved. Until it is, the track does not start again, and nothing writes
    /// it as incomplete behind its completion: not the pause a manual one
    /// causes, and not another track opened meanwhile.
    completing: RefCell<Option<TrackId>>,
    /// Held while progress writes are sent, so that they reach the server one
    /// at a time and in order: it keeps the last one that arrives, and an
    /// older one arriving late would undo a completion.
    progress_writes: tokio::sync::Mutex<()>,
    /// The latest write [`Self::save_progress`] asked for: its track and its
    /// number. An older one of that track still waiting is not sent.
    latest_write: RefCell<(Option<TrackId>, u64)>,
    /// Counts sign-outs. A session claim answered after one belongs to a
    /// sign-in that is over, and must leave nothing behind for the next.
    sign_outs: Cell<u32>,
    /// The start that is waiting for its session check, if one is. There is
    /// one at a time: asked for again meanwhile, it is the same start. Set to
    /// `None` ([`Self::withdraw_pending_start`]) by whatever makes it
    /// unwanted before the answer is in, so the answer starts nothing.
    pending_start: Cell<Option<u64>>,
    starts: Cell<u64>,
    /// The user asked for the current track to play, and that waits for this
    /// app to hold the session: the claim then starts it. A claim starts
    /// nothing else.
    start_on_claim: Cell<bool>,
    /// The snapshot on disk, kept here so that the progress save every few
    /// seconds does not read the file.
    cached_snapshot: RefCell<Option<PlaybackSnapshot>>,
    was_playing: Cell<bool>,
}

impl Playback {
    /// `progress_save_interval` is how often the position is saved while
    /// playing: five seconds in the app.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        auth: Rc<Auth>,
        player: Rc<dyn AudioPlayer>,
        downloader: AudioDownloader,
        snapshot_store: SnapshotStore,
        pending_progress: PendingProgressStore,
        settings: Rc<dyn SettingsStore>,
        progress_save_interval: Duration,
        changes: Changes,
    ) -> Rc<Self> {
        let last_progress_synced_at = settings
            .get(LAST_PROGRESS_SYNCED_AT_KEY)
            .and_then(|text| DateTime::parse_from_rfc3339(&text).ok())
            .map(|time| time.with_timezone(&Utc));
        let session_state = if auth.player_session_token().is_some() {
            SessionState::Active
        } else {
            SessionState::Inactive
        };
        // Show the last track before any request. The player bar is there at
        // once, also offline; it is loaded and played only when asked for.
        let snapshot = snapshot_store.load();
        let progress = snapshot.as_ref().map(|s| s.progress.clone());
        let progress = progress.as_ref();

        let playback = Rc::new_cyclic(|me| Self {
            me: me.clone(),
            current_track: RefCell::new(snapshot.as_ref().map(|s| s.track.clone())),
            session_state: Cell::new(session_state),
            load_error: RefCell::new(None),
            replay_confirm_needed: Cell::new(progress.is_some_and(|p| p.completed)),
            phase: Cell::new(PlaybackPhase::Idle),
            download_fraction: Cell::new(0.0),
            is_offline: Cell::new(false),
            cached_chapters: RefCell::new(
                snapshot
                    .as_ref()
                    .map(|s| s.chapters.clone())
                    .unwrap_or_default(),
            ),
            current_audio_format: RefCell::new(
                snapshot
                    .as_ref()
                    .and_then(|s| s.downloaded_file_extension.clone()),
            ),
            is_expanded: Cell::new(false),
            completion_tick: Cell::new(0),
            current_track_tick: Cell::new(0),
            last_progress_synced_at: Cell::new(last_progress_synced_at),
            is_confirming_session: Cell::new(false),
            progress_timer: RefCell::new(None),
            inflight_play: RefCell::new(None),
            last_saved_position_ms: Cell::new(-1),
            last_ticked: RefCell::new(None),
            resume_position_ms: Cell::new(progress.map_or(0, |p| p.position_ms)),
            replaying: RefCell::new(None),
            suppress_next_pause_progress_save: Cell::new(false),
            completing: RefCell::new(None),
            progress_writes: tokio::sync::Mutex::new(()),
            latest_write: RefCell::new((None, 0)),
            sign_outs: Cell::new(0),
            pending_start: Cell::new(None),
            starts: Cell::new(0),
            start_on_claim: Cell::new(false),
            cached_snapshot: RefCell::new(snapshot),
            was_playing: Cell::new(player.is_playing()),
            auth,
            player,
            downloader,
            snapshot_store,
            pending_progress,
            settings,
            progress_save_interval,
            changes,
        });

        // The system's media controls start audio the way the app's own Play
        // does: not while the session is not this app's, and not before the
        // server has confirmed it. Started by the player itself, a Play there
        // would resume audio on a session another device holds, or while the
        // window offers to take over.
        let weak = Rc::downgrade(&playback);
        playback.player.set_listener(Some(Rc::new(move |event| {
            if let Some(playback) = weak.upgrade() {
                playback.on_player_event(event);
            }
        })));
        playback.update_remote_play_command();
        let weak = Rc::downgrade(&playback);
        playback.auth.on_event(Rc::new(move |event| {
            if let Some(playback) = weak.upgrade() {
                playback.on_auth_event(event);
            }
        }));
        playback
    }

    fn rc(&self) -> Rc<Self> {
        self.me.upgrade().expect("in use, so alive")
    }

    pub fn auth(&self) -> &Rc<Auth> {
        &self.auth
    }

    pub fn player(&self) -> &Rc<dyn AudioPlayer> {
        &self.player
    }

    pub fn current_track(&self) -> Option<Track> {
        self.current_track.borrow().clone()
    }

    pub fn current_track_id(&self) -> Option<TrackId> {
        self.current_track.borrow().as_ref().map(Track::id)
    }

    /// What messages call the current track.
    fn noun(&self) -> &'static str {
        self.current_track
            .borrow()
            .as_ref()
            .map_or("track", Track::noun)
    }

    pub fn session_state(&self) -> SessionState {
        self.session_state.get()
    }

    fn set_session_state(&self, state: SessionState) {
        if self.changes.set(&self.session_state, state) {
            self.update_remote_play_command();
        }
    }

    pub fn load_error(&self) -> Option<String> {
        self.load_error.borrow().clone()
    }

    /// [`Self::load_error`] is only that there is no sound device: what is
    /// loaded is fine, and can be marked completed.
    pub fn without_sound_device(&self) -> bool {
        self.load_error.borrow().as_deref() == Some(NO_SOUND_DEVICE)
    }

    fn set_load_error(&self, error: Option<&str>) {
        self.changes
            .replace(&self.load_error, error.map(str::to_owned));
    }

    /// The track is completed: playing it again starts from the beginning,
    /// and only once the user says so.
    pub fn replay_confirm_needed(&self) -> bool {
        self.replay_confirm_needed.get()
    }

    fn set_replay_confirm_needed(&self, needed: bool) {
        if self.changes.set(&self.replay_confirm_needed, needed) {
            self.update_remote_play_command();
        }
    }

    pub fn phase(&self) -> PlaybackPhase {
        self.phase.get()
    }

    fn set_phase(&self, phase: PlaybackPhase) {
        self.changes.set(&self.phase, phase);
    }

    /// How much of the track is downloaded, 0 to 1, while the phase is
    /// Downloading.
    pub fn download_fraction(&self) -> f64 {
        self.download_fraction.get()
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self.phase.get(),
            PlaybackPhase::Preparing | PlaybackPhase::Downloading
        )
    }

    /// Something plays, or is on its way to: it is made ready, or its start
    /// waits for the server, or for the claim under way.
    pub fn is_playing_or_starting(&self) -> bool {
        self.player.is_playing()
            || self.pending_start.get().is_some()
            || self.is_busy()
            || (self.session_state.get() == SessionState::Activating && self.starts_on_claim())
    }

    pub fn is_offline(&self) -> bool {
        self.is_offline.get()
    }

    fn set_is_offline(&self, offline: bool) {
        self.changes.set(&self.is_offline, offline);
    }

    /// Play was asked for and waits for the server to confirm the player
    /// session, for long enough to be worth showing.
    pub fn is_confirming_session(&self) -> bool {
        self.is_confirming_session.get()
    }

    /// Whether claiming the session also starts the current track, because
    /// the user asked for it before.
    pub fn starts_on_claim(&self) -> bool {
        self.start_on_claim.get()
    }

    fn set_start_on_claim(&self, waits: bool) -> bool {
        self.changes.set(&self.start_on_claim, waits)
    }

    pub fn cached_chapters(&self) -> Vec<Chapter> {
        self.cached_chapters.borrow().clone()
    }

    /// The file extension of the current track's audio file ("m4a", "ogg").
    pub fn current_audio_format(&self) -> Option<String> {
        self.current_audio_format.borrow().clone()
    }

    /// Whether the Now playing page is showing.
    pub fn is_expanded(&self) -> bool {
        self.is_expanded.get()
    }

    pub fn set_is_expanded(&self, expanded: bool) {
        self.changes.set(&self.is_expanded, expanded);
    }

    /// Bumped each time a completion reaches the server, so that the home
    /// rails refresh at once.
    pub fn completion_tick(&self) -> u32 {
        self.completion_tick.get()
    }

    fn bump_completion_tick(&self) {
        self.changes
            .set(&self.completion_tick, self.completion_tick.get() + 1);
    }

    /// Bumped on the first progress save the server accepts for a newly
    /// chosen episode, so that it shows at the top of Continue listening
    /// right away, and not on every save after that.
    pub fn current_track_tick(&self) -> u32 {
        self.current_track_tick.get()
    }

    /// When the server last accepted a progress write from this app, for the
    /// status dialog; kept across launches, until sign-out.
    pub fn last_progress_synced_at(&self) -> Option<DateTime<Utc>> {
        self.last_progress_synced_at.get()
    }

    /// Progress writes kept back for when the server can be reached again.
    pub fn pending_progress_count(&self) -> usize {
        self.pending_progress.len()
    }

    /// The snapshot has put a track on screen but the player has not been
    /// given its file yet: the state right after launch.
    pub fn needs_resume_from_snapshot(&self) -> bool {
        self.current_track.borrow().is_some() && !self.player.has_loaded_audio() && !self.is_busy()
    }

    fn snapshot_of(&self, track: Option<&TrackId>) -> Option<PlaybackSnapshot> {
        let snapshot = self.cached_snapshot.borrow();
        snapshot
            .as_ref()
            .filter(|s| Some(&s.track.id()) == track)
            .cloned()
    }

    /// Where the current track is, as last saved from here.
    pub fn current_progress(&self) -> Option<Progress> {
        let snapshot = self.snapshot_of(self.current_track_id().as_ref())?;
        Some(snapshot.progress)
    }

    /// The saved playhead of the current track, for showing before the
    /// file is loaded.
    pub fn snapshot_resume_seconds(&self) -> Option<f64> {
        Some(self.current_progress()?.position_ms as f64 / 1000.0)
    }

    /// The saved duration of the current track, when the snapshot has one.
    pub fn snapshot_duration_seconds(&self) -> Option<f64> {
        let duration_ms = self.current_progress()?.duration_ms.filter(|ms| *ms > 0)?;
        Some(duration_ms as f64 / 1000.0)
    }

    fn can_control_playback(&self) -> bool {
        self.session_state.get() == SessionState::Active
            && !self.replay_confirm_needed.get()
            && !self.player.playback_unsupported()
    }

    fn update_remote_play_command(&self) {
        self.player
            .set_remote_play_command_enabled(self.can_control_playback());
    }

    fn on_auth_event(&self, event: AuthEvent) {
        match event {
            // The heartbeat, or anything else, cleared the token while this
            // app held or was taking the session: it has been displaced.
            AuthEvent::PlayerSessionTokenChanged => {
                if self.auth.player_session_token().is_none()
                    && self.auth.token().is_some()
                    && matches!(
                        self.session_state.get(),
                        SessionState::Active | SessionState::Activating
                    )
                {
                    self.handle_displacement();
                }
            }
            AuthEvent::SignedOut => self.reset_for_logout(),
        }
    }

    fn on_player_event(&self, event: PlayerEvent) {
        match event {
            PlayerEvent::PlayingChanged => {
                let is_playing = self.player.is_playing();
                if is_playing == self.was_playing.replace(is_playing) {
                    return;
                }
                self.changes.touch();
                if is_playing {
                    if self.without_sound_device() {
                        self.set_load_error(None);
                    }
                    self.start_progress_timer();
                    return;
                }
                self.stop_progress_timer();
                if !self.suppress_next_pause_progress_save.replace(false) {
                    let playback = self.rc();
                    start(async move { playback.save_progress_if_active().await });
                }
            }
            // The natural end: one save with completed=true, then the replay
            // gate, so that the next save cannot un-complete it.
            PlayerEvent::FinishedChanged => {
                if self.player.has_finished_playback() {
                    let playback = self.rc();
                    start(async move { playback.save_completion().await });
                }
            }
            PlayerEvent::UnsupportedChanged => {
                if self.player.playback_unsupported() {
                    self.set_load_error(Some(&format!(
                        "This {} can't be played: its audio could not be opened or reports no duration.",
                        self.noun()
                    )));
                }
                self.update_remote_play_command();
            }
            PlayerEvent::OutputUnavailable => self.set_load_error(Some(NO_SOUND_DEVICE)),
            PlayerEvent::StartRequested => self.request_start(),
            // A Pause that finds nothing playing is for a start still waiting
            // for its check, or for the session: without this the audio would
            // start after it.
            PlayerEvent::PauseWhilePaused => {
                self.withdraw_pending_start();
                self.set_start_on_claim(false);
            }
        }
    }

    /// Load `track` and play it. While this app does not hold the session the
    /// track is only shown: nothing is downloaded before the claim, which then
    /// goes on from here.
    pub fn play(&self, track: Track) {
        // A new choice replaces one still downloading or preparing.
        if let Some(previous) = self.inflight_play.take() {
            previous.cancel();
        }
        let cancel = CancellationToken::new();
        *self.inflight_play.borrow_mut() = Some(cancel.clone());
        let playback = self.rc();
        start(async move { playback.begin_play(track, cancel).await });
    }

    pub fn cancel_download(&self) {
        if let Some(inflight) = self.inflight_play.take() {
            inflight.cancel();
        }
        self.downloader.cancel_active();
        self.set_start_on_claim(false);
        if self.is_busy() {
            self.set_phase(PlaybackPhase::Idle);
        }
    }

    pub fn update_cached_chapters(&self, chapters: Vec<Chapter>) {
        self.changes.replace(&self.cached_chapters, chapters);
        self.persist_snapshot(None, None);
    }

    /// Download and prepare the track the snapshot put on screen.
    pub fn resume_from_snapshot(&self) {
        if let Some(track) = self.current_track() {
            self.play(track);
        }
    }

    pub fn toggle_playback(&self) {
        if !self.player.is_playing() {
            self.request_start();
        } else if self.can_control_playback() {
            self.player.toggle_playback();
        }
    }

    /// Start audio, for the app's own Play and for the system's media
    /// controls.
    fn request_start(&self) {
        // The claim on its way starts it, once the position is known.
        if self.session_state.get() == SessionState::Activating && self.player.has_loaded_audio() {
            self.set_start_on_claim(true);
            return;
        }
        if !self.can_control_playback() || self.is_completing_current() || self.player.is_playing()
        {
            return;
        }
        // At its end without the replay gate, its completion was refused.
        // Nothing is left to play: Play is the retry `save_completion` offers.
        if self.player.has_finished_playback() {
            let playback = self.rc();
            start(async move { playback.save_completion().await });
            return;
        }
        if let Some(start_id) = self.register_pending_start() {
            let playback = self.rc();
            start(async move { playback.start_if_session_held(start_id, None).await });
        }
    }

    /// Makes a new start the one that waits, unless one already does. Done by
    /// the caller before anything is awaited: a Pause that comes right behind
    /// the Play finds the start there to withdraw.
    fn register_pending_start(&self) -> Option<u64> {
        if self.pending_start.get().is_some() {
            return None;
        }
        let start_id = self.starts.get() + 1;
        self.starts.set(start_id);
        self.pending_start.set(Some(start_id));
        Some(start_id)
    }

    fn withdraw_pending_start(&self) {
        self.pending_start.set(None);
        self.changes.set(&self.is_confirming_session, false);
    }

    /// Start audio once the server has confirmed that this app still holds
    /// the player session. Every start goes through here, except the one
    /// right after a claim, which is that confirmation.
    ///
    /// An Active session is not enough to go by: it is what the app last
    /// heard, and another device may have taken playback over since, between
    /// two heartbeats. Started on that, audio would play until the first
    /// progress write was refused, a few seconds in. When the check learns
    /// nothing (offline, no answer in time) audio starts as before, and the
    /// next progress write that gets through settles it.
    ///
    /// One start waits at a time. Withdrawn while it waits, by a Pause,
    /// another track, a completion or sign-out, it starts nothing:
    /// otherwise the answer would start audio after the user had moved on.
    async fn start_if_session_held(&self, start_id: u64, cancel: Option<&CancellationToken>) {
        if self.pending_start.get() != Some(start_id) {
            return;
        }
        let track = self.current_track_id();
        // Shown only when the answer takes a moment.
        let indicator = CancellationToken::new();
        let playback = self.rc();
        let answered = indicator.clone();
        start(async move {
            let waited = tokio::time::sleep(SESSION_CHECK_INDICATOR_DELAY);
            if unless_cancelled(&answered, waited).await.is_some()
                && playback.pending_start.get() == Some(start_id)
            {
                playback.changes.set(&playback.is_confirming_session, true);
            }
        });
        let check = self.auth.check_player_session().await;
        indicator.cancel();
        // Withdrawn while waiting. A start asked for since is another one,
        // and the indicator is its own.
        if self.pending_start.get() != Some(start_id) {
            return;
        }
        self.withdraw_pending_start();
        // A displacement has changed the session state by now, through the
        // token. The rest may have changed while waiting too: a download
        // cancelled, a completion being saved.
        if check == PlayerSessionCheck::Displaced
            || cancel.is_some_and(CancellationToken::is_cancelled)
            || self.current_track_id() != track
            || !self.can_control_playback()
            || self.is_completing_current()
            || self.player.is_playing()
        {
            return;
        }
        self.player.toggle_playback();
    }

    pub fn skip(&self, seconds: f64) {
        if !self.can_control_playback() {
            return;
        }
        self.player.skip(seconds);
        let playback = self.rc();
        start(async move { playback.save_progress_if_active().await });
    }

    pub fn seek_to_progress(&self, progress: f64) {
        if !self.can_control_playback() {
            return;
        }
        self.player.seek_to_progress(progress);
        let playback = self.rc();
        start(async move { playback.save_progress_if_active().await });
    }

    pub fn seek_to_milliseconds(&self, ms: i64) {
        if !self.can_control_playback() || !self.player.has_duration() {
            return;
        }
        self.player.seek_to_seconds(ms as f64 / 1000.0);
        let playback = self.rc();
        start(async move { playback.save_progress_if_active().await });
    }

    pub fn confirm_replay(&self) {
        if !self.replay_confirm_needed.get() {
            return;
        }
        self.set_replay_confirm_needed(false);
        self.resume_position_ms.set(0);
        self.last_saved_position_ms.set(-1);
        if self.player.has_loaded_audio() {
            self.player.set_resume_position(0.0);
            self.request_start();
            return;
        }
        // Nothing to start yet: the track a launch put on screen, or one
        // still on its way. It is loaded as for any start, which plays it.
        *self.replaying.borrow_mut() = self.current_track_id();
        if !self.is_busy() {
            self.resume_from_snapshot();
        }
    }

    fn is_completing_current(&self) -> bool {
        let completing = self.completing.borrow();
        completing.is_some() && *completing == self.current_track_id()
    }

    /// Whether the current track can be marked completed as the one that
    /// is playing: with its position read from the player.
    fn can_complete_current(&self) -> bool {
        self.session_state.get() == SessionState::Active
            && !self.replay_confirm_needed.get()
            && !self.player.playback_unsupported()
            && !self.is_completing_current()
    }

    pub fn mark_completed(&self) {
        if self.current_track.borrow().is_none() || !self.can_complete_current() {
            return;
        }
        let playback = self.rc();
        start(async move {
            playback.complete_current_track().await;
        });
    }

    /// Pause, and save the current track as completed. Whether the
    /// completion was recorded: by the server, or offline in the snapshot and
    /// the queue.
    async fn complete_current_track(&self) -> bool {
        *self.completing.borrow_mut() = self.current_track_id();
        self.withdraw_pending_start();
        if self.player.is_playing() {
            self.player.toggle_playback();
        }
        self.save_completion_of_current_track("Try again.").await
    }

    /// Save the current track as completed, and show its replay gate, or
    /// a message ending in `what_to_do` when the server refused while it could
    /// be reached. The gate and the message are for that track: when another
    /// one was opened while the write was out, neither is shown.
    async fn save_completion_of_current_track(&self, what_to_do: &str) -> bool {
        let track = self.current_track_id();
        self.completing.borrow_mut().clone_from(&track);
        // What an earlier try said.
        self.set_load_error(None);
        let succeeded = self
            .save_progress(self.player_position_ms(), self.player_duration_ms(), true)
            .await;
        let recorded = succeeded || self.is_offline.get();
        if *self.completing.borrow() == track {
            *self.completing.borrow_mut() = None;
        }
        if self.current_track_id() != track {
            return recorded;
        }
        if recorded {
            self.set_replay_confirm_needed(true);
        } else if self.session_state.get() == SessionState::Active {
            self.set_load_error(Some(&format!(
                "Couldn't mark this {} complete. {what_to_do}",
                self.noun()
            )));
        }
        recorded
    }

    /// Mark any episode complete, from outside Now Playing. For the episode
    /// that is playing it is the same as [`Self::mark_completed`]; for
    /// another, one progress write.
    pub async fn mark_episode_completed(
        &self,
        episode_id: i64,
        position_ms: i64,
        duration_ms: Option<i64>,
    ) -> bool {
        let track = TrackId::Episode(episode_id);
        if self.current_track_id().as_ref() == Some(&track) && self.can_complete_current() {
            return self.complete_current_track().await;
        }

        let (Some(client), Some(token)) =
            (self.auth.create_client(), self.auth.player_session_token())
        else {
            return false;
        };
        let sign_outs = self.sign_outs.get();
        let _writing = self.progress_writes.lock().await;
        if sign_outs != self.sign_outs.get() {
            return false;
        }
        let sent_at = Utc::now();
        let request = ProgressRequest {
            position_ms,
            duration_ms,
            completed: true,
        };
        match client.save_progress(&track, &token, &request).await {
            Ok(()) => {
                self.forget_queued(&track, sent_at);
                self.note_progress_synced(&client);
                self.bump_completion_tick();
                true
            }
            Err(error) => {
                match error.kind {
                    ApiErrorKind::SessionDisplaced => self.handle_refused_write(&token),
                    ApiErrorKind::Unauthorized => self.auth.logout(),
                    _ => {}
                }
                false
            }
        }
    }

    /// Delete an episode's progress on the server because the user asked. In
    /// order behind the writes still out, and with what is queued for the
    /// episode forgotten: one of them sent afterwards would bring the progress
    /// back. `None` when signed out meanwhile.
    pub async fn delete_progress(
        &self,
        episode_id: i64,
        client: &Api,
        player_token: &str,
    ) -> Option<Result<(), ApiError>> {
        let sign_outs = self.sign_outs.get();
        let _writing = self.progress_writes.lock().await;
        if sign_outs != self.sign_outs.get() {
            return None;
        }
        let result = client.delete_progress(episode_id, player_token).await;
        if result.is_ok() {
            let track = TrackId::Episode(episode_id);
            self.forget_queued(&track, Utc::now());
            // Nor does quitting save where it is paused.
            if self.current_track_id() == Some(track) {
                self.last_saved_position_ms.set(self.player_position_ms());
            }
        }
        Some(result)
    }

    /// Delete an upload on the server because the user asked, with its saved
    /// position. In order with the writes, as [`Self::delete_progress`]. When
    /// it is the current track the player lets go of it. `None` when signed
    /// out meanwhile.
    pub async fn delete_upload(&self, key: &str, client: &Api) -> Option<Result<(), ApiError>> {
        let sign_outs = self.sign_outs.get();
        let _writing = self.progress_writes.lock().await;
        if sign_outs != self.sign_outs.get() {
            return None;
        }
        let result = client.delete_upload(key).await;
        if sign_outs != self.sign_outs.get() {
            return None;
        }
        if result.is_ok() {
            let track = TrackId::Upload(key.to_owned());
            self.forget_queued(&track, Utc::now());
            if self.current_track_id() == Some(track) {
                self.unload();
            }
        }
        Some(result)
    }

    fn forget_queued(&self, track: &TrackId, recorded_at_or_before: DateTime<Utc>) {
        self.pending_progress.remove(track, recorded_at_or_before);
        self.changes.touch();
    }

    /// Claim the session for this app, from another device if one has it. The
    /// current track starts only when the user had asked for it
    /// ([`Self::starts_on_claim`]).
    pub fn request_claim(&self) {
        let playback = self.rc();
        start(async move { playback.claim().await });
    }

    fn player_position_ms(&self) -> i64 {
        ((self.player.elapsed_seconds() * 1000.0) as i64).max(0)
    }

    fn player_duration_ms(&self) -> Option<i64> {
        self.player
            .has_duration()
            .then(|| (self.player.duration_seconds() * 1000.0) as i64)
    }

    async fn begin_play(&self, track: Track, cancel: CancellationToken) {
        // A start still waiting was for what is loaded now. This one asks
        // again once its own audio is.
        self.withdraw_pending_start();
        self.set_start_on_claim(false);
        let track_id = track.id();
        let prior = self.current_track_id();
        if let Some(prior) = &prior
            && *prior != track_id
            && self.player.has_loaded_audio()
        {
            // The outgoing track's position, read before its player is
            // cleared. It is saved here, so the save the pause would start is
            // suppressed. With no file loaded there is no position to read,
            // and writing one would put the track back at its beginning.
            let position_ms = self.player_position_ms();
            let duration_ms = self.player_duration_ms();
            self.stop_player_without_saving();
            // A completed track keeps its completion, one still being
            // saved included: this write carries completed=false and would
            // put it back in Continue listening.
            // Not waited for: with the network gone it takes a minute to
            // fail, and the new track is shown now.
            if !self.replay_confirm_needed.get() && self.completing.borrow().as_ref() != Some(prior)
            {
                let playback = self.rc();
                start(async move {
                    playback
                        .save_progress(position_ms, duration_ms, false)
                        .await;
                });
            }
        }

        let same_track = prior == Some(track_id);
        self.changes
            .replace(&self.current_track, Some(track.clone()));
        if !same_track {
            self.changes
                .replace(&self.cached_chapters, track.chapters());
            self.changes.replace(&self.current_audio_format, None);
            *self.replaying.borrow_mut() = None;
            self.forget_position();
        }
        self.set_load_error(None);
        self.set_phase(PlaybackPhase::Preparing);
        // An offline start is Active without a token (see `claim`), and
        // prepares its audio through here: it stays Active. Only for that
        // track: another one may be picked with the network back, and would
        // then play and queue its progress without ever claiming.
        let active_offline =
            self.session_state.get() == SessionState::Active && self.is_offline.get() && same_track;
        // A claim that is on its way settles the state itself.
        if !matches!(
            self.session_state.get(),
            SessionState::Displaced | SessionState::Activating
        ) && !active_offline
        {
            self.set_session_state(if self.auth.player_session_token().is_some() {
                SessionState::Active
            } else {
                SessionState::Inactive
            });
        }
        self.set_is_expanded(true);

        // The same track keeps its replay gate while it waits: its audio may
        // be loaded, and the claim then goes on with that.
        if self.waits_for_claim() {
            return;
        }
        self.forget_position();
        self.fetch_resume_and_prepare(&track, &cancel).await;
    }

    /// Where the current track was left is read anew.
    fn forget_position(&self) {
        self.set_replay_confirm_needed(false);
        self.resume_position_ms.set(0);
        self.last_saved_position_ms.set(-1);
    }

    /// Whether loading the current track stops here, because this app does
    /// not hold the session. The claim takes it up again.
    fn waits_for_claim(&self) -> bool {
        if self.session_state.get() == SessionState::Active {
            return false;
        }
        self.set_start_on_claim(true);
        self.set_phase(PlaybackPhase::Idle);
        true
    }

    async fn fetch_resume_and_prepare(&self, track: &Track, cancel: &CancellationToken) {
        let track_id = track.id();
        let Some(client) = self.auth.create_client() else {
            self.set_load_error(Some("Not signed in."));
            self.set_phase(PlaybackPhase::Idle);
            return;
        };

        // Step 1: the saved progress. When the server cannot be reached, the
        // snapshot's progress for this track stands in, so that resuming
        // works offline.
        //
        // What this app is sending goes first (this may be the track it was
        // playing a moment ago), and then what it could not send.
        match unless_cancelled(cancel, self.progress_writes.lock()).await {
            None => return,
            Some(writing) => drop(writing),
        }
        self.send_queued_progress(&client).await;
        if cancel.is_cancelled() {
            return;
        }
        let mut progress_fetched = false;
        match unless_cancelled(cancel, self.latest_progress(&client, &track_id)).await {
            None => return,
            Some(Ok(progress)) => {
                self.set_replay_confirm_needed(progress.completed);
                self.resume_position_ms.set(progress.position_ms);
                progress_fetched = true;
                self.set_is_offline(false);
                // An offline start is Active without a token, and the server
                // has just answered: playing on would never claim the
                // session, and would queue progress the server is there to
                // take. It waits for a claim instead.
                if self.auth.player_session_token().is_none()
                    && self.session_state.get() == SessionState::Active
                {
                    self.set_session_state(SessionState::Inactive);
                }
            }
            Some(Err(error)) => match error.kind {
                ApiErrorKind::Unauthorized => {
                    self.auth.logout();
                    self.set_phase(PlaybackPhase::Idle);
                    return;
                }
                // The client has already ended the session.
                ApiErrorKind::UnsupportedApiVersion => {
                    self.set_phase(PlaybackPhase::Idle);
                    return;
                }
                ApiErrorKind::Transport => self.set_is_offline(true),
                _ => {
                    self.set_replay_confirm_needed(false);
                    self.resume_position_ms.set(0);
                }
            },
        }
        if cancel.is_cancelled() {
            return;
        }

        let snapshot_of_track = self.snapshot_of(Some(&track_id));
        if !progress_fetched && let Some(snapshot) = &snapshot_of_track {
            self.set_replay_confirm_needed(snapshot.progress.completed);
            self.resume_position_ms.set(snapshot.progress.position_ms);
        }
        if self.replaying.borrow().as_ref() == Some(&track_id) {
            self.set_replay_confirm_needed(false);
            self.resume_position_ms.set(0);
        } else if !progress_fetched && snapshot_of_track.is_none() {
            // Where the track was left is not known. Played from its
            // beginning, it would lose the position the server has.
            self.set_load_error(Some("Couldn't read where you left off. Try again."));
            self.set_phase(PlaybackPhase::Idle);
            return;
        }

        // Saved now, before the file is there: the player bar should show the
        // right resume time as soon as it can.
        self.persist_snapshot(
            Some(Progress {
                position_ms: self.resume_position_ms.get(),
                duration_ms: snapshot_of_track.and_then(|s| s.progress.duration_ms),
                completed: self.replay_confirm_needed.get(),
                last_played_at: None,
            }),
            None,
        );

        // Step 2: the audio file. A copy already on disk is used as it is,
        // with no request: it says nothing about whether the server can be
        // reached.
        //
        // A download is for the device that plays: another one may have taken
        // the session over since this app last heard, so the server is asked
        // first. (With the file on disk the start asks, right below.)
        let already_on_disk = self.downloader.cached_file_path(&track_id).is_some();
        if !already_on_disk
            && unless_cancelled(cancel, self.auth.check_player_session())
                .await
                .is_none()
        {
            return;
        }
        if cancel.is_cancelled() || self.waits_for_claim() {
            return;
        }
        self.changes.set(&self.download_fraction, 0.0);
        self.set_phase(PlaybackPhase::Downloading);
        let downloaded = self
            .downloader
            .ensure_downloaded(
                &track_id,
                &client.audio_url(&track_id),
                client.token(),
                |fraction| {
                    self.changes.set(&self.download_fraction, fraction);
                },
                cancel,
            )
            .await;
        let local_path = match downloaded {
            Ok(path) => path,
            Err(DownloadError::Cancelled) => return,
            Err(DownloadError::Unauthorized) => {
                self.auth.logout();
                self.set_phase(PlaybackPhase::Idle);
                return;
            }
            Err(error) => {
                if matches!(error, DownloadError::Transport(_)) {
                    self.set_is_offline(true);
                }
                self.set_phase(PlaybackPhase::Offline);
                self.set_load_error(Some(&format!(
                    "Couldn't download this {} and no cached copy is available.",
                    track.noun()
                )));
                return;
            }
        };
        if !already_on_disk {
            self.set_is_offline(false);
        }
        if cancel.is_cancelled() {
            return;
        }

        self.set_phase(PlaybackPhase::Ready);

        // Step 3: hand the file to the player.
        let resume_position_ms = self.resume_position_ms.get();
        self.player.prepare(
            &local_path,
            resume_position_ms as f64 / 1000.0,
            &now_playing_title(track),
            track.name(),
        );
        self.last_saved_position_ms.set(resume_position_ms);
        *self.replaying.borrow_mut() = None;

        let extension = local_path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_owned);
        self.persist_snapshot(None, extension);

        if self.can_control_playback()
            && !self.player.is_playing()
            && let Some(start_id) = self.register_pending_start()
        {
            self.start_if_session_held(start_id, Some(cancel)).await;
        }
    }

    async fn claim(&self) {
        let Some(client) = self.auth.create_client() else {
            return;
        };
        let fallback_state = match self.session_state.get() {
            SessionState::Displaced => SessionState::Displaced,
            _ => SessionState::Inactive,
        };
        self.set_session_state(SessionState::Activating);
        self.set_load_error(None);
        let sign_outs = self.sign_outs.get();
        match client.claim_session().await {
            // Signed out while the server answered: the token would outlive
            // the sign-in it was claimed for, and be the next one's.
            _ if sign_outs != self.sign_outs.get() => {}
            Ok(session_token) => {
                self.auth.set_player_session_token(Some(&session_token));
                self.set_is_offline(false);
                // Move to the server's latest position first, so that a
                // take-over goes on from where the other device left off. The
                // session is not Active until then: a start or a skip would go
                // from this app's old position, and save that over the other
                // device's. What is still to be loaded reads the position
                // itself.
                let loads = self.start_on_claim.get() && !self.player.has_loaded_audio();
                if self.current_track.borrow().is_some() && !loads {
                    self.sync_resume_position_from_server(&client).await;
                    // The session may be gone by now, lost to another device
                    // or to sign-out, and even claimed anew: the start then
                    // waits for that claim.
                    if sign_outs != self.sign_outs.get()
                        || self.session_state.get() != SessionState::Activating
                        || self.auth.player_session_token().as_ref() != Some(&session_token)
                    {
                        return;
                    }
                }
                self.set_session_state(SessionState::Active);
                let Some(track) = self.current_track() else {
                    return;
                };
                // Asked for while the session was not this app's, so nothing
                // of it is loaded: go through the download and prepare, which
                // fetches the progress and starts playing.
                if self.start_on_claim.get() && !self.player.has_loaded_audio() {
                    self.play(track);
                    return;
                }
                // The claim is what allows this start, so it is not checked
                // again. A replay gate or an unplayable file needs the user.
                if self.set_start_on_claim(false)
                    && self.can_control_playback()
                    && !self.player.is_playing()
                {
                    self.player.toggle_playback();
                }
            }
            Err(error) => match error.kind {
                ApiErrorKind::Unauthorized => self.auth.logout(),
                // The client has already ended the session.
                ApiErrorKind::UnsupportedApiVersion => {}
                // No network: with the audio on disk, it can be played without
                // the server's session, and the progress queued. Nothing
                // claims the session when the network comes back while this
                // plays: that waits for the next claim (another track, a
                // takeover, a restart), which also sends the queue.
                ApiErrorKind::Transport
                    if self.current_track_id().is_some_and(|track| {
                        self.downloader.cached_file_path(&track).is_some()
                    }) =>
                {
                    self.set_session_state(SessionState::Active);
                    self.set_is_offline(true);
                    if !self.set_start_on_claim(false) {
                        return;
                    }
                    if !self.player.has_loaded_audio() {
                        self.resume_from_snapshot();
                    } else if self.can_control_playback() && !self.player.is_playing() {
                        self.player.toggle_playback();
                    }
                }
                _ => {
                    self.set_session_state(fallback_state);
                    self.set_load_error(Some(&error.to_string()));
                }
            },
        }
    }

    /// Move the current track to the server's position, right after a claim.
    async fn sync_resume_position_from_server(&self, client: &Api) {
        // What was queued while there was no session goes first.
        self.send_queued_progress(client).await;
        let Some(track) = self.current_track_id() else {
            return;
        };
        match self.latest_progress(client, &track).await {
            Ok(progress) => {
                if self.current_track_id().as_ref() != Some(&track) {
                    return;
                }
                self.set_replay_confirm_needed(progress.completed);
                self.player
                    .set_resume_position(progress.position_ms as f64 / 1000.0);
                self.resume_position_ms.set(progress.position_ms);
                self.last_saved_position_ms.set(progress.position_ms);
                // What the player bar shows while no file is loaded.
                let known = self.current_progress().and_then(|p| p.duration_ms);
                self.persist_snapshot(
                    Some(Progress {
                        duration_ms: progress.duration_ms.or(known),
                        ..progress
                    }),
                    None,
                );
            }
            Err(error) if error.kind == ApiErrorKind::Unauthorized => self.auth.logout(),
            // Transient: keep the position the player was prepared with.
            Err(_) => {}
        }
    }

    /// A progress write sent with `player_token` was refused with 409. The
    /// answer is about that token: a session claimed here since is another
    /// one, and stays.
    fn handle_refused_write(&self, player_token: &str) {
        if self.auth.player_session_token().as_deref() == Some(player_token) {
            self.handle_displacement();
        }
    }

    /// The session is another device's. What played here, or was on its way
    /// to, stops, a download included, and goes on when it is taken back.
    fn handle_displacement(&self) {
        let was_starting = self.is_playing_or_starting();
        if self.auth.player_session_token().is_some() {
            self.auth.set_player_session_token(None);
        }
        self.set_session_state(SessionState::Displaced);
        self.withdraw_pending_start();
        if self.is_busy() {
            self.cancel_download();
        }
        if self.player.is_playing() {
            self.player.toggle_playback();
        }
        if was_starting {
            self.set_start_on_claim(true);
        }
    }

    fn start_progress_timer(&self) {
        self.stop_progress_timer();
        let cancel = CancellationToken::new();
        *self.progress_timer.borrow_mut() = Some(cancel.clone());
        let weak = self.me.clone();
        let interval = self.progress_save_interval;
        start(async move {
            while unless_cancelled(&cancel, tokio::time::sleep(interval))
                .await
                .is_some()
            {
                let Some(playback) = weak.upgrade() else {
                    return;
                };
                playback.save_progress_if_active().await;
            }
        });
    }

    fn stop_progress_timer(&self) {
        if let Some(timer) = self.progress_timer.take() {
            timer.cancel();
        }
    }

    /// Stop what plays and save where it was left: the app is closing, and the
    /// last save may be seconds old.
    pub async fn shutdown(&self) {
        if self.player.is_playing() {
            self.suppress_next_pause_progress_save.set(true);
            self.player.toggle_playback();
        }
        let Some(track) = self
            .current_track_id()
            .filter(|_| self.has_position_to_save())
        else {
            return;
        };
        let (position_ms, duration_ms) = (self.player_position_ms(), self.player_duration_ms());
        // Queued first: the app does not wait for a server that does not
        // answer, and the next launch would go on from the server's position.
        self.enqueue_pending_progress(track.clone(), position_ms, duration_ms, false);
        let is_saved = self.save_progress(position_ms, duration_ms, false).await;
        // Refused because another device plays: its position stands.
        if is_saved || self.session_state.get() == SessionState::Displaced {
            self.forget_queued(&track, Utc::now());
        }
    }

    async fn save_progress_if_active(&self) {
        if self.has_position_to_save() {
            self.save_progress(self.player_position_ms(), self.player_duration_ms(), false)
                .await;
        }
    }

    fn has_position_to_save(&self) -> bool {
        // Not at the natural end: the pause and the end both come from it,
        // and this completed=false write would race the completed=true one.
        self.session_state.get() == SessionState::Active
            && !self.replay_confirm_needed.get()
            && !self.player.has_finished_playback()
            && !self.is_completing_current()
            && !self.player.playback_unsupported()
            && self.player.has_loaded_audio()
    }

    /// Whether the server accepted the write.
    async fn save_progress(
        &self,
        position_ms: i64,
        duration_ms: Option<i64>,
        completed: bool,
    ) -> bool {
        if self.session_state.get() != SessionState::Active || self.player.playback_unsupported() {
            return false;
        }
        let Some(track) = self.current_track_id() else {
            return false;
        };
        // A completion always goes through, even from the position the last
        // save was made at.
        if position_ms == self.last_saved_position_ms.get() && !completed {
            return true;
        }

        // The snapshot first, so that the offline window has the playhead
        // even when the write to the server is queued.
        self.persist_snapshot(
            Some(Progress {
                position_ms,
                duration_ms,
                completed,
                last_played_at: None,
            }),
            None,
        );

        // Not known until this one is accepted, so that going back to the
        // position of the last save meanwhile is saved too.
        self.last_saved_position_ms.set(-1);

        // Without a player session token nothing can be written to the
        // server: queue it for the next claim or save that succeeds.
        let (Some(token), Some(client)) =
            (self.auth.player_session_token(), self.auth.create_client())
        else {
            self.enqueue_pending_progress(track, position_ms, duration_ms, completed);
            return false;
        };

        let number = self.latest_write.borrow().1 + 1;
        *self.latest_write.borrow_mut() = (Some(track.clone()), number);
        let sign_outs = self.sign_outs.get();
        let _writing = self.progress_writes.lock().await;
        let superseded = {
            let latest = self.latest_write.borrow();
            latest.1 != number && latest.0.as_ref() == Some(&track) && !completed
        };
        if superseded || sign_outs != self.sign_outs.get() {
            return false;
        }

        let sent_at = Utc::now();
        let request = ProgressRequest {
            position_ms,
            duration_ms,
            completed,
        };
        match client.save_progress(&track, &token, &request).await {
            Ok(()) => {
                // What the server accepted replaces anything queued for the
                // track before it was sent: flushing that later would move
                // the server back, or undo a completion.
                self.forget_queued(&track, sent_at);
                self.note_progress_synced(&client);
                if self.current_track_id().as_ref() == Some(&track)
                    && self.latest_write.borrow().1 == number
                {
                    self.last_saved_position_ms.set(position_ms);
                }
                self.set_is_offline(false);
                if completed {
                    self.bump_completion_tick();
                }
                if self.last_ticked.replace(Some(track.clone())) != Some(track) {
                    self.changes
                        .set(&self.current_track_tick, self.current_track_tick.get() + 1);
                }
                self.flush_pending_progress(&client, &token).await;
                true
            }
            Err(error) => {
                match error.kind {
                    ApiErrorKind::SessionDisplaced => self.handle_refused_write(&token),
                    ApiErrorKind::Unauthorized => self.auth.logout(),
                    // Signed out while the write was in flight: the queue was
                    // cleared and this must not come back into it.
                    ApiErrorKind::Transport
                        if self.auth.token().as_deref() == Some(client.token()) =>
                    {
                        self.set_is_offline(true);
                        self.enqueue_pending_progress(track, position_ms, duration_ms, completed);
                    }
                    // Transient: keep playing; the next save retries.
                    _ => {}
                }
                false
            }
        }
    }

    /// The server accepted a progress write that `client` sent, just now. One
    /// answered after sign-out is not recorded: sign-out cleared the time,
    /// and it would come back for the next sign-in to show. The host is
    /// compared too, because the token is the same for every sign-in with one
    /// password, on any server.
    fn note_progress_synced(&self, client: &Api) {
        if self.auth.token().as_deref() != Some(client.token())
            || self.auth.host().as_ref() != Some(client.host())
        {
            return;
        }
        let now = Utc::now();
        self.last_progress_synced_at.set(Some(now));
        self.settings
            .set(LAST_PROGRESS_SYNCED_AT_KEY, Some(&now.to_rfc3339()));
        self.changes.touch();
    }

    fn enqueue_pending_progress(
        &self,
        track: TrackId,
        position_ms: i64,
        duration_ms: Option<i64>,
        completed: bool,
    ) {
        self.pending_progress.append(PendingProgressEntry {
            track,
            position_ms,
            duration_ms,
            completed,
            recorded_at: Utc::now(),
        });
        self.changes.touch();
    }

    /// Send what is queued, before the server is asked where to resume. Asked
    /// first, it would answer with the position it had then, playback would
    /// resume there, and the next write it accepted would drop the queued
    /// one. (When another device has played the track since, the queued
    /// position is the one that stands.)
    async fn send_queued_progress(&self, client: &Api) {
        if let Some(player_token) = self.auth.player_session_token()
            && !self.pending_progress.is_empty()
        {
            let _writing = self.progress_writes.lock().await;
            self.flush_pending_progress(client, &player_token).await;
        }
    }

    /// Where a track was left: what the server says, unless a position is
    /// still queued here because sending it failed. The server's is then the
    /// older one, and playing from it would lose the queued one.
    async fn latest_progress(&self, client: &Api, track: &TrackId) -> Result<Progress, ApiError> {
        let progress = client.progress(track).await?;
        let queued = self.pending_progress.entries();
        Ok(match queued.iter().find(|entry| entry.track == *track) {
            Some(entry) => Progress {
                position_ms: entry.position_ms,
                duration_ms: entry.duration_ms,
                completed: entry.completed,
                last_played_at: None,
            },
            None => progress,
        })
    }

    /// The caller holds [`Self::progress_writes`].
    async fn flush_pending_progress(&self, client: &Api, player_token: &str) {
        for entry in self.pending_progress.snapshot_for_flush() {
            let request = ProgressRequest {
                position_ms: entry.position_ms,
                duration_ms: entry.duration_ms,
                completed: entry.completed,
            };
            match client
                .save_progress(&entry.track, player_token, &request)
                .await
            {
                Ok(()) => {
                    self.forget_queued(&entry.track, entry.recorded_at);
                    self.note_progress_synced(client);
                    if entry.completed {
                        self.bump_completion_tick();
                    }
                }
                // The server will never take this one: the track is gone
                // from it, or it refuses the values. Kept, it would be sent
                // again with every save and hold back the entries behind it.
                Err(error) if error.kind == ApiErrorKind::NotFound || error.status == 422 => {
                    self.forget_queued(&entry.track, entry.recorded_at);
                }
                // Anything else may pass (no network, a session to claim
                // again): stop here, and the next save tries again.
                Err(_) => return,
            }
        }
    }

    async fn save_completion(&self) {
        if self.session_state.get() != SessionState::Active
            || self.current_track.borrow().is_none()
            || self.player.playback_unsupported()
        {
            return;
        }
        // No player session token is needed here: offline playback runs as
        // Active without one, and `save_progress` then writes the snapshot
        // and queues the entry. The gate shows once the completion is
        // recorded; a failure while online shows the retry message instead.
        self.save_completion_of_current_track("Press play to retry.")
            .await;
    }

    fn reset_for_logout(&self) {
        self.sign_outs.set(self.sign_outs.get() + 1);
        self.unload();
        self.pending_progress.clear();
        self.last_progress_synced_at.set(None);
        self.settings.set(LAST_PROGRESS_SYNCED_AT_KEY, None);
        self.set_session_state(SessionState::Inactive);
        *self.last_ticked.borrow_mut() = None;
        self.set_is_offline(false);
        self.changes.touch();
    }

    /// Let go of the current track, whatever is being done with it, and of
    /// its file: nothing of it is saved.
    fn unload(&self) {
        self.stop_progress_timer();
        self.withdraw_pending_start();
        self.set_start_on_claim(false);
        if let Some(inflight) = self.inflight_play.take() {
            inflight.cancel();
        }
        self.downloader.cancel_active();
        // The player first: it holds the file open.
        self.stop_player_without_saving();
        self.downloader.purge_all();
        self.snapshot_store.clear();
        *self.cached_snapshot.borrow_mut() = None;
        self.changes.replace(&self.current_audio_format, None);
        self.changes.replace(&self.current_track, None);
        self.changes.replace(&self.cached_chapters, Vec::new());
        self.set_load_error(None);
        self.set_replay_confirm_needed(false);
        self.set_is_expanded(false);
        self.resume_position_ms.set(0);
        *self.replaying.borrow_mut() = None;
        self.last_saved_position_ms.set(-1);
        self.set_phase(PlaybackPhase::Idle);
    }

    /// Write Now Playing's state to disk, for the next launch to show before
    /// any request.
    fn persist_snapshot(
        &self,
        progress_override: Option<Progress>,
        downloaded_file_extension_override: Option<String>,
    ) {
        let Some(track) = self.current_track() else {
            return;
        };
        let existing = self.snapshot_of(Some(&track.id()));
        // Nothing is written before the position is known: the next start
        // offline would take it for where the track was left.
        let Some(progress) =
            progress_override.or_else(|| existing.as_ref().map(|s| s.progress.clone()))
        else {
            return;
        };
        let extension = downloaded_file_extension_override
            .or_else(|| existing.and_then(|s| s.downloaded_file_extension));
        let snapshot = PlaybackSnapshot {
            track,
            chapters: self.cached_chapters(),
            progress,
            downloaded_file_extension: extension.clone(),
            updated_at: Utc::now(),
        };
        // Not written: keep the old one in memory too, so that the next
        // attempt starts from what is really on disk.
        if self.snapshot_store.save(&snapshot).is_err() {
            return;
        }
        *self.cached_snapshot.borrow_mut() = Some(snapshot);
        self.changes.replace(&self.current_audio_format, extension);
        self.changes.touch();
    }

    /// The pause this causes saves nothing: the track's position is saved
    /// by whoever stops it, or not at all.
    fn stop_player_without_saving(&self) {
        if self.player.is_playing() {
            self.suppress_next_pause_progress_save.set(true);
        }
        self.player.stop();
        self.suppress_next_pause_progress_save.set(false);
    }
}

/// What the system's media controls show as the title: when the episode
/// aired, and its own title where it has one, or when the file was uploaded.
fn now_playing_title(track: &Track) -> String {
    let line = track.line();
    match track.title() {
        Some(title) => format!("{line} · {title}"),
        None => line,
    }
}

#[cfg(test)]
mod tests;
