//! The mini bar and the full player: what they show of the playback state,
//! and the chapter scrubber's own state.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use super::format::format_ms;
use super::library::summaries_view;
use super::view::ViewState;
use crate::api::ApiErrorKind;
use crate::audio_player::AudioPlayer;
use crate::auth::Auth;
use crate::catalog::{Chapter, ChapterSummary, Track, TrackId, clock};
use crate::changes::Changes;
use crate::playback::{Playback, PlaybackPhase, SessionState};
use crate::scrubber::ChapterScrubber;
use crate::start;
use crate::ui::{Badge, ChapterState, Controls, MiniAction, PlayIcon};

pub struct Panel {
    me: Weak<Panel>,
    auth: Rc<Auth>,
    playback: Rc<Playback>,
    player: Rc<dyn AudioPlayer>,
    changes: Changes,
    scrubber: RefCell<ChapterScrubber>,
    /// The scrubber covers the whole episode instead of one chapter.
    timeline_mode: Cell<bool>,
    /// The chapter the slider is being dragged in.
    pinned: Cell<Option<usize>>,
    summaries: RefCell<Vec<ChapterSummary>>,
    seen_expanded: Cell<bool>,
    seen_track: RefCell<Option<TrackId>>,
    seen_state: Cell<SessionState>,
    seen_chapters: RefCell<Vec<Chapter>>,
}

impl Panel {
    pub fn new(
        auth: Rc<Auth>,
        playback: Rc<Playback>,
        player: Rc<dyn AudioPlayer>,
        changes: Changes,
    ) -> Rc<Self> {
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            seen_state: Cell::new(playback.session_state()),
            auth,
            playback,
            player,
            changes,
            scrubber: RefCell::new(ChapterScrubber::new(Vec::new())),
            timeline_mode: Cell::new(false),
            pinned: Cell::new(None),
            summaries: RefCell::new(Vec::new()),
            seen_expanded: Cell::new(false),
            seen_track: RefCell::new(None),
            seen_chapters: RefCell::new(Vec::new()),
        })
    }

    /// Follow what changed in the playback state.
    pub fn sync(&self) {
        let expanded = self.playback.is_expanded();
        let track = self.playback.current_track_id();
        let state = self.playback.session_state();
        let opened = expanded && !self.seen_expanded.replace(expanded);
        let other_track = self.seen_track.replace(track.clone()) != track;
        let activated = self.seen_state.replace(state) != state && state == SessionState::Active;
        if !expanded {
            self.seen_expanded.set(false);
        }
        if opened || other_track {
            self.scrubber.borrow_mut().follow();
            self.pinned.set(None);
        }
        if other_track {
            self.summaries.borrow_mut().clear();
        }
        // The chapters and their summaries: when the player opens, for
        // another track, and fresh at a take-over.
        if expanded && (opened || other_track || activated) {
            start(self.me.upgrade().expect("alive").load_extras());
        }
        // A slider that goes away while it is held never says that it was let
        // go.
        if self.pinned.get().is_some() && !(expanded && self.live() && self.chapter_mode()) {
            self.scrubber.borrow_mut().follow();
            self.pinned.set(None);
        }
        let chapters = self.playback.cached_chapters();
        if *self.seen_chapters.borrow() != chapters {
            self.scrubber.borrow_mut().set_chapters(chapters.clone());
            *self.seen_chapters.borrow_mut() = chapters;
        }
    }

    /// A failure leaves what is shown: offline, the chapters kept with the
    /// last position remain.
    async fn load_extras(self: Rc<Self>) {
        let track = self.playback.current_track_id();
        // An upload has neither.
        let Some(TrackId::Episode(episode_id)) = track else {
            self.playback.update_cached_chapters(Vec::new());
            self.changes.replace(&self.summaries, Vec::new());
            return;
        };
        let Some(client) = self.auth.create_client() else {
            return;
        };
        match client.episode_detail(episode_id).await {
            Ok(detail) => {
                if self.playback.current_track_id() == track {
                    self.playback
                        .update_cached_chapters(detail.episode.chapters.unwrap_or_default());
                }
            }
            Err(error) if error.kind == ApiErrorKind::Unauthorized => {
                self.auth.logout();
                return;
            }
            Err(_) => {}
        }
        match client.chapter_summaries(episode_id).await {
            Ok(summaries) => {
                if self.playback.current_track_id() == track {
                    self.changes.replace(&self.summaries, summaries);
                }
            }
            Err(error) if error.kind == ApiErrorKind::Unauthorized => self.auth.logout(),
            Err(_) => {}
        }
    }

    // ---- The scrubber ----

    /// Where the playhead is, in seconds: before the file is loaded (a fresh
    /// launch), where the last run left it.
    fn display_elapsed_seconds(&self) -> f64 {
        if self.player.has_duration() {
            self.player.elapsed_seconds()
        } else {
            self.playback
                .snapshot_resume_seconds()
                .unwrap_or_else(|| self.player.elapsed_seconds())
        }
    }

    fn display_elapsed_ms(&self) -> i64 {
        (self.display_elapsed_seconds() * 1000.0).round() as i64
    }

    fn display_fraction(&self) -> f64 {
        if self.player.has_duration() {
            return self.player.progress();
        }
        match (
            self.playback.snapshot_resume_seconds(),
            self.playback.snapshot_duration_seconds(),
        ) {
            (Some(resume), Some(duration)) if duration > 0.0 => (resume / duration).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }

    /// Whether the player offers the scrubber.
    fn live(&self) -> bool {
        self.playback.session_state() == SessionState::Active
            && !self.playback.replay_confirm_needed()
            && !self.player.playback_unsupported()
    }

    fn chapter_mode(&self) -> bool {
        !self.timeline_mode.get() && !self.scrubber.borrow().chapters().is_empty()
    }

    /// The chapter the scrubber shows.
    fn shown_index(&self) -> usize {
        let scrubber = self.scrubber.borrow();
        let index = self
            .pinned
            .get()
            .unwrap_or_else(|| scrubber.selected_index(self.display_elapsed_ms()));
        index.min(scrubber.chapters().len().saturating_sub(1))
    }

    pub fn toggle_seek_mode(&self) {
        if self.timeline_mode.get() {
            self.scrubber.borrow_mut().follow();
        }
        self.timeline_mode.set(!self.timeline_mode.get());
        self.changes.touch();
    }

    /// Show the chapter before or after the one shown, without seeking.
    pub fn step_chapter(&self, by: isize) {
        let count = self.scrubber.borrow().chapters().len();
        let Some(index) = self.shown_index().checked_add_signed(by) else {
            return;
        };
        if index < count {
            self.scrubber
                .borrow_mut()
                .browse(index, self.display_elapsed_ms());
            self.changes.touch();
        }
    }

    /// The chapter slider is held: its chapter stays the one shown.
    pub fn scrub_start(&self) {
        if self.pinned.get().is_none() && self.chapter_mode() {
            let index = self.shown_index();
            self.scrubber.borrow_mut().pin(index);
            self.pinned.set(Some(index));
        }
    }

    /// The chapter slider was let go at `seconds` from the episode's start.
    pub fn scrub_commit(&self, seconds: f64) {
        if !self.chapter_mode() {
            return;
        }
        let index = self.shown_index();
        self.pinned.set(None);
        let target =
            self.scrubber
                .borrow_mut()
                .commit_scrub(index, seconds, self.display_elapsed_ms());
        self.playback.seek_to_milliseconds(target);
        self.changes.touch();
    }

    /// Play from the start of the chapter at `index` of the list.
    pub fn seek_chapter(&self, index: usize) {
        let Some(chapter) = self.scrubber.borrow().chapters().get(index).cloned() else {
            return;
        };
        if ChapterScrubber::contains(&chapter, self.player_ms()) {
            return;
        }
        self.playback.seek_to_milliseconds(chapter.start);
        if self.player.has_duration() {
            self.scrubber
                .borrow_mut()
                .browse(index, self.display_elapsed_ms());
        }
        self.changes.touch();
    }

    fn player_ms(&self) -> i64 {
        (self.player.elapsed_seconds() * 1000.0).round() as i64
    }

    // ---- The mini bar ----

    /// Play or pause from the mini bar: with nothing loaded yet, pick up
    /// where the last run left off.
    pub fn mini_play_pause(&self) {
        if self.player.has_loaded_audio() {
            self.playback.toggle_playback();
        } else if self.playback.current_track_id().is_some() {
            self.playback.resume_from_snapshot();
        }
    }

    fn clock_pair(&self) -> Option<String> {
        if self.player.has_duration() {
            return Some(format!(
                "{} / {}",
                clock(self.player.elapsed_seconds()),
                clock(self.player.duration_seconds())
            ));
        }
        let resume = self.playback.snapshot_resume_seconds()?;
        let duration = self.playback.snapshot_duration_seconds()?;
        Some(format!("{} / {}", clock(resume), clock(duration)))
    }

    fn view_mini(&self, view: &mut ViewState) {
        let playback = &self.playback;
        let state = playback.session_state();
        let phase = playback.phase();
        let mini = &mut view.mini;
        mini.has_episode = playback.current_track_id().is_some();
        mini.completed = playback.replay_confirm_needed();
        mini.show_name = playback
            .current_track()
            .map(|track| track.name().to_owned())
            .unwrap_or_default()
            .into();
        mini.progress = if playback.replay_confirm_needed() {
            "Open player to replay".to_owned()
        } else if phase == PlaybackPhase::Preparing {
            "Preparing…".to_owned()
        } else if phase == PlaybackPhase::Downloading {
            format!(
                "Downloading {}%",
                (playback.download_fraction() * 100.0) as i64
            )
        } else {
            self.clock_pair()
                .unwrap_or_else(|| "--:-- / --:--".to_owned())
        }
        .into();
        mini.hint = match state {
            SessionState::Inactive => "Take over to start listening on this device",
            SessionState::Displaced => "Another device is playing — take over to listen here",
            SessionState::Activating => "Connecting…",
            SessionState::Active => "Pick an episode to start",
        }
        .into();
        mini.fraction = if playback.current_track_id().is_none() {
            -1.0
        } else if phase == PlaybackPhase::Downloading {
            playback.download_fraction() as f32
        } else {
            self.display_fraction() as f32
        };
        (mini.badge, mini.badge_text) = if playback.is_offline() {
            (Badge::Offline, "Offline".into())
        } else {
            match state {
                SessionState::Active => (Badge::Active, "Active".into()),
                SessionState::Activating => (Badge::Activating, "Activating".into()),
                SessionState::Displaced => (Badge::Displaced, "Displaced".into()),
                SessionState::Inactive => (Badge::Inactive, "Inactive".into()),
            }
        };
        let busy = playback.is_busy()
            || playback.is_confirming_session()
            || state == SessionState::Activating;
        mini.action = if busy {
            MiniAction::Busy
        } else if state != SessionState::Active {
            MiniAction::TakeOver
        } else if playback.replay_confirm_needed() {
            MiniAction::Completed
        } else {
            MiniAction::PlayPause
        };
        mini.playing = self.player.is_playing();
        mini.can_play = self.player.has_loaded_audio() || playback.current_track_id().is_some();
    }

    // ---- The player ----

    /// What the player says of itself.
    fn player_status(&self) -> &'static str {
        if !self.player.has_loaded_audio() {
            ""
        } else if self.player.has_finished_playback() {
            "Finished."
        } else if self.player.is_playing() {
            "Playing."
        } else {
            "Paused."
        }
    }

    pub fn view(&self, view: &mut ViewState) {
        self.view_mini(view);
        let playback = &self.playback;
        let player = &self.player;
        let state = playback.session_state();
        let track = playback.current_track();
        let replay = playback.replay_confirm_needed();
        let unplayable = player.playback_unsupported();
        let p = &mut view.player;

        p.expanded = playback.is_expanded();
        p.title = track.as_ref().map_or("Now Playing", Track::name).into();
        p.has_episode = track.is_some();
        if let Some(track) = &track {
            let (noun, moves) = match track {
                Track::Episode { .. } => ("episode", " and moves it back to Continue listening"),
                Track::Upload(_) => ("upload", ""),
            };
            p.show_name = track.name().into();
            p.episode_line = track.line().into();
            p.episode_title = track.title().unwrap_or_default().into();
            p.details_text = match track {
                Track::Episode { .. } => "Show Episode Details",
                Track::Upload(_) => "Show Uploads",
            }
            .into();
            p.unplayable_title = format!("Cannot play this {noun}").into();
            p.replay_title = match track {
                Track::Episode { .. } => "Episode already completed",
                Track::Upload(_) => "Upload already completed",
            }
            .into();
            p.replay_text = format!(
                "You've finished this {noun}. Replay from the beginning to listen again — this \
                 resets the saved position{moves}."
            )
            .into();
        }
        p.format = playback
            .current_audio_format()
            .unwrap_or_default()
            .to_uppercase()
            .into();

        p.controls = if playback.is_busy() {
            Controls::Busy
        } else {
            match state {
                SessionState::Displaced => Controls::TakeOver,
                SessionState::Inactive => Controls::Start,
                SessionState::Activating => Controls::Connecting,
                SessionState::Active if playback.needs_resume_from_snapshot() => Controls::Resume,
                SessionState::Active => Controls::Transport,
            }
        };
        let downloading = playback.phase() == PlaybackPhase::Downloading;
        let fraction = playback.download_fraction().clamp(0.0, 1.0);
        p.download_text = if downloading {
            format!("Downloading {}%", (fraction * 100.0) as i64).into()
        } else {
            "Preparing…".into()
        };
        p.download_fraction = if downloading { fraction as f32 } else { -1.0 };
        p.can_skip = player.has_duration();
        (p.play_icon, p.play_label) = if playback.is_confirming_session() {
            (PlayIcon::Checking, "Checking playback session".into())
        } else if player.is_playing() {
            (PlayIcon::Pause, "Pause".into())
        } else {
            (PlayIcon::Play, "Play".into())
        };
        p.can_toggle = player.has_loaded_audio()
            && !replay
            && !unplayable
            && !playback.is_confirming_session();
        p.unplayable = unplayable;
        p.unplayable_text = player
            .unsupported_reason()
            .unwrap_or_else(|| {
                "The audio file could not be opened or does not report a finite duration, so \
                 progress and completion can't be tracked. Playback is disabled."
                    .to_owned()
            })
            .into();
        p.replay = !unplayable && replay;
        p.can_replay = state == SessionState::Active;

        let live = self.live();
        p.live = live;
        let elapsed_ms = self.display_elapsed_ms();
        if self.pinned.get().is_none() {
            self.scrubber.borrow_mut().playhead_moved(elapsed_ms);
        }
        let scrubber = self.scrubber.borrow();
        let chapters = scrubber.chapters();
        p.has_chapters = !chapters.is_empty();
        p.chapter_mode = self.chapter_mode();
        p.mode_link = if p.chapter_mode {
            "Show full timeline".into()
        } else {
            "Show chapter view".into()
        };
        p.can_seek = player.has_duration();
        if p.chapter_mode {
            let index = self.shown_index();
            let chapter = &chapters[index];
            let (lower, upper) = ChapterScrubber::range(chapter);
            let title = if chapter.title.is_empty() {
                format_ms(chapter.start)
            } else {
                chapter.title.clone()
            };
            p.chapter_label =
                format!("Chapter {} of {}: {title}", index + 1, chapters.len()).into();
            p.chapter_title = title.into();
            p.can_previous = index > 0;
            p.can_next = index + 1 < chapters.len();
            p.dimmed =
                self.pinned.get().is_none() && !ChapterScrubber::contains(chapter, elapsed_ms);
            p.chapter_minimum = lower as f32;
            p.chapter_maximum = upper as f32;
            p.chapter_end = clock(chapter.end as f64 / 1000.0).into();
            view.fields.chapter_value =
                scrubber.resting_seconds(elapsed_ms).clamp(lower, upper) as f32;
        }
        view.fields.timeline_value = self.display_fraction() as f32;
        p.elapsed = clock(self.display_elapsed_seconds()).into();
        p.duration = if player.has_duration() {
            clock(player.duration_seconds())
        } else {
            playback
                .snapshot_duration_seconds()
                .map_or_else(|| "--:--".to_owned(), clock)
        }
        .into();

        let player_ms = self.player_ms();
        view.player_chapters = chapters
            .iter()
            .enumerate()
            .map(|(index, chapter)| {
                let current = ChapterScrubber::contains(chapter, player_ms);
                let title = if chapter.title.is_empty() {
                    format_ms(chapter.start)
                } else {
                    chapter.title.clone()
                };
                let length = (chapter.end - chapter.start).max(1);
                ChapterState {
                    id: format!("PlayerChapter_{index}").into(),
                    label: title.as_str().into(),
                    title: title.into(),
                    time: if current {
                        format!("-{}", format_ms((chapter.end - player_ms).max(0)))
                    } else {
                        format_ms(chapter.end - chapter.start)
                    }
                    .into(),
                    current,
                    fraction: if current {
                        (player_ms - chapter.start) as f32 / length as f32
                    } else {
                        0.0
                    },
                }
            })
            .collect();
        view.player_summaries = summaries_view(&self.summaries.borrow());
        p.summary_count = view.player_summaries.len().to_string().into();

        (p.status, p.status_error, p.status_warning, p.show_mark) =
            if let Some(error) = playback.load_error() {
                (error, true, false, false)
            } else {
                match state {
                    SessionState::Displaced => (
                        "Another device is playing. Take over to continue.".to_owned(),
                        false,
                        true,
                        false,
                    ),
                    SessionState::Inactive => (
                        "Start Playback claims playback on this device.".to_owned(),
                        false,
                        false,
                        false,
                    ),
                    _ => (
                        self.player_status().to_owned(),
                        false,
                        false,
                        !replay && !unplayable,
                    ),
                }
            }
            .into_view();
        p.can_mark =
            player.has_loaded_audio() && !replay && state == SessionState::Active && !unplayable;
    }
}

trait IntoView {
    fn into_view(self) -> (slint::SharedString, bool, bool, bool);
}

impl IntoView for (String, bool, bool, bool) {
    fn into_view(self) -> (slint::SharedString, bool, bool, bool) {
        (self.0.into(), self.1, self.2, self.3)
    }
}
