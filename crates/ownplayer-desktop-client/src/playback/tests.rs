use std::future::pending;
use std::path::PathBuf;

use chrono::NaiveDate;
use ownplayer_desktop_base::testing::{run, wait_until};
use serde_json::Value;
use tempfile::TempDir;

use super::*;
use crate::auth::{AuthTimings, keys};
use crate::catalog::{Episode, ShowDetail, Upload, aired_line};
use crate::testing::{Call, FakeP2p, FakePlayer, FakeServer, Gate, MemorySettings, Reply};

fn show() -> ShowDetail {
    ShowDetail {
        id: 3,
        station: "rthk1".to_owned(),
        name: "Morning".to_owned(),
        episode_count: 12,
    }
}

fn episode_a() -> Episode {
    Episode {
        id: 7,
        aired_on: NaiveDate::from_ymd_opt(2026, 5, 1).unwrap(),
        time_slot: Some("0900_1000".to_owned()),
        title: Some("May Day".to_owned()),
        s3_key: "a.m4a".to_owned(),
        chapters: None,
    }
}

fn episode_b() -> Episode {
    Episode {
        id: 8,
        aired_on: NaiveDate::from_ymd_opt(2026, 5, 2).unwrap(),
        time_slot: None,
        title: None,
        s3_key: "b.m4a".to_owned(),
        chapters: None,
    }
}

fn track_a() -> Track {
    Track::Episode {
        episode: episode_a(),
        show: show(),
    }
}

fn track_b() -> Track {
    Track::Episode {
        episode: episode_b(),
        show: show(),
    }
}

const UPLOAD_KEY: &str = "2026/05/03/080000-memo.mp3";
const UPLOAD_QUERY: &str = "key=2026%2F05%2F03%2F080000-memo.mp3";

fn upload() -> Track {
    Track::Upload(Upload {
        key: UPLOAD_KEY.to_owned(),
        filename: "memo.mp3".to_owned(),
        uploaded_at: "2026-05-03T08:00:00Z".parse().unwrap(),
    })
}

/// What the fake server answers, changed by the tests as they go.
struct Script {
    progress_post_status: Cell<u16>,
    progress_get_status: Cell<u16>,
    validate_status: Cell<u16>,
    offline: Cell<bool>,
    claim_offline: Cell<bool>,
    /// The server answers a progress fetch with the last write it accepted.
    server_keeps_progress: Cell<bool>,
    /// An episode the server no longer has: a progress write for it is
    /// answered 404.
    deleted_episode_id: Cell<Option<i64>>,
    saved_progress: RefCell<String>,
}

impl Script {
    fn answer(&self, call: &Call) -> Reply {
        if self.offline.get() {
            return Reply::Drop;
        }
        if call.path.contains("/uploads/audio?") {
            return Reply::Audio(vec![1, 2, 3, 4], "audio/mpeg");
        }
        if call.path.contains("/uploads/progress?") && call.method == "GET" {
            return Reply::Json(self.saved_progress.borrow().clone());
        }
        if call.path.ends_with("/session/claim") {
            return if self.claim_offline.get() {
                Reply::Drop
            } else {
                Reply::json(r#"{"session_token":"p1"}"#)
            };
        }
        if call.path.ends_with("/session/validate") {
            return match self.validate_status.get() {
                200 => Reply::ok(),
                status => Reply::Status(status),
            };
        }
        if call.path.ends_with("/audio") {
            return Reply::Audio(vec![1, 2, 3, 4], "audio/mp4");
        }
        if call.path.ends_with("/progress") {
            if call.method == "GET" {
                if self.progress_get_status.get() != 200 {
                    return Reply::Status(self.progress_get_status.get());
                }
                return Reply::Json(self.saved_progress.borrow().clone());
            }
            if self.progress_post_status.get() != 200 {
                return Reply::Status(self.progress_post_status.get());
            }
            if let Some(deleted) = self.deleted_episode_id.get()
                && call
                    .path
                    .ends_with(&format!("/episodes/{deleted}/progress"))
            {
                return Reply::Status(404);
            }
            if self.server_keeps_progress.get() && call.method == "POST" {
                let mut saved: Value = serde_json::from_str(&call.body).unwrap();
                saved["last_played_at"] = Value::Null;
                *self.saved_progress.borrow_mut() = saved.to_string();
            }
        }
        Reply::ok()
    }
}

struct Fixture {
    dir: TempDir,
    settings: Rc<MemorySettings>,
    player: Rc<FakePlayer>,
    script: Rc<Script>,
    server: FakeServer,
}

impl Fixture {
    fn new() -> Self {
        let script = Rc::new(Script {
            progress_post_status: Cell::new(200),
            progress_get_status: Cell::new(200),
            validate_status: Cell::new(200),
            offline: Cell::new(false),
            claim_offline: Cell::new(false),
            server_keeps_progress: Cell::new(false),
            deleted_episode_id: Cell::new(None),
            saved_progress: RefCell::new(
                r#"{"position_ms":30000,"duration_ms":120000,"completed":false,"last_played_at":null}"#
                    .to_owned(),
            ),
        });
        let answering = script.clone();
        let server = FakeServer::new(move |call| answering.answer(call));
        let settings = Rc::new(MemorySettings::default());
        settings.set(keys::HOST, Some(server.url().as_str()));
        settings.set(keys::TOKEN, Some("site-token"));
        Self {
            dir: tempfile::tempdir().unwrap(),
            settings,
            player: Rc::new(FakePlayer::default()),
            script,
            server,
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A controller as a launch makes it, on what the last one left on disk.
    fn controller(&self, with_session: bool) -> Rc<Playback> {
        let changes = Changes::new();
        let auth = Auth::new(
            self.settings.clone(),
            self.server.client(),
            Rc::new(FakeP2p::default()),
            AuthTimings {
                heartbeat_interval: Duration::from_secs(3600),
                session_check_timeout: Duration::from_millis(700),
                ..AuthTimings::default()
            },
            changes.clone(),
        );
        if with_session {
            auth.set_player_session_token(Some("p1"));
        }
        Playback::new(
            auth,
            self.player.clone(),
            AudioDownloader::new(self.server.client(), self.file("episodes")),
            SnapshotStore::new(self.file("playback-snapshot.json")),
            PendingProgressStore::new(self.file("pending-progress.json")),
            self.settings.clone(),
            Duration::from_secs(3600),
            changes,
        )
    }

    fn validations(&self) -> usize {
        self.server.calls_to("POST", "/session/validate").len()
    }

    /// Hold the answer to every call whose path ends with `suffix`, and whose
    /// method is `method` when one is given, until the returned gate is
    /// opened.
    fn hold(&self, method: Option<&'static str>, suffix: &'static str) -> Gate {
        let gate = Gate::default();
        let release = gate.clone();
        self.server.hold(move |call| {
            if call.path.ends_with(suffix) && method.is_none_or(|method| call.method == method) {
                release.passed()
            } else {
                Box::pin(async {})
            }
        });
        gate
    }

    /// A controller that has played episode A and was paused.
    async fn paused_controller(&self) -> Rc<Playback> {
        let controller = self.controller(true);
        controller.play(track_a());
        wait_until(|| self.player.is_playing(), "playback to start").await;
        controller.toggle_playback();
        assert!(!self.player.is_playing());
        controller
    }

    fn downloads(&self) -> usize {
        self.server.calls_to("GET", "/audio").len()
    }

    /// A controller that was playing episode A when another device took over.
    async fn interrupted_controller(&self) -> Rc<Playback> {
        let controller = self.controller(true);
        controller.play(track_a());
        wait_until(|| self.player.is_playing(), "playback to start").await;
        controller.auth().set_player_session_token(None);
        assert!(controller.starts_on_claim());
        assert!(!self.player.is_playing());
        controller
    }

    /// A controller with episode A loaded, which was paused here when another
    /// device took over.
    async fn displaced_controller(&self) -> Rc<Playback> {
        let controller = self.paused_controller().await;
        controller.auth().set_player_session_token(None);
        assert_eq!(controller.session_state(), SessionState::Displaced);
        controller
    }

    fn progress_posts(&self, episode_id: i64) -> Vec<Value> {
        self.server
            .calls_to("POST", &format!("/player/episodes/{episode_id}/progress"))
            .iter()
            .map(|call| serde_json::from_str(&call.body).unwrap())
            .collect()
    }

    fn posted_positions(&self, episode_id: i64) -> Vec<i64> {
        self.progress_posts(episode_id)
            .iter()
            .map(|post| post["position_ms"].as_i64().unwrap())
            .collect()
    }
}

async fn pause(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

#[test]
fn playing_downloads_the_episode_and_starts_at_the_saved_position() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);

        controller.play(track_a());

        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(controller.phase(), PlaybackPhase::Ready);
        assert_eq!(f.player.elapsed.get(), 30.0);
        assert_eq!(f.player.prepared_file_name().as_deref(), Some("7.m4a"));
        assert_eq!(controller.current_audio_format().as_deref(), Some("m4a"));
        assert!(controller.is_expanded());
        let downloads = f.server.calls_to("GET", "/audio");
        assert_eq!(downloads.len(), 1);
        assert_eq!(
            downloads[0].authorization.as_deref(),
            Some("Bearer site-token")
        );
        assert_eq!(controller.snapshot_resume_seconds(), Some(30.0));
    });
}

#[test]
fn without_the_session_nothing_is_downloaded_or_played_until_it_is_claimed() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(false);

        controller.play(track_a());
        wait_until(|| controller.starts_on_claim(), "the start to wait").await;
        pause(150).await;
        assert_eq!(controller.current_track(), Some(track_a()));
        assert!(controller.is_expanded());
        assert_eq!(controller.phase(), PlaybackPhase::Idle);
        assert_eq!(controller.session_state(), SessionState::Inactive);
        assert_eq!(f.downloads(), 0);
        assert!(!f.player.has_loaded_audio());

        controller.request_claim();
        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(controller.session_state(), SessionState::Active);
        assert_eq!(
            controller.auth().player_session_token().as_deref(),
            Some("p1")
        );
        assert_eq!(f.downloads(), 1);
        assert_eq!(f.player.elapsed.get(), 30.0);
        assert!(!controller.starts_on_claim());
    });
}

#[test]
fn taking_over_after_a_launch_neither_downloads_nor_plays_what_was_left_there() {
    run(async {
        let f = Fixture::new();
        played_to_45_seconds(&f).await;
        let downloads = f.downloads();
        // Another device played on, and this one's file is gone.
        std::fs::remove_dir_all(f.file("episodes")).unwrap();
        f.settings.set(keys::PLAYER_SESSION_TOKEN, None);
        *f.script.saved_progress.borrow_mut() =
            r#"{"position_ms":90000,"duration_ms":120000,"completed":false,"last_played_at":null}"#
                .to_owned();
        let controller = f.controller(false);
        assert_eq!(controller.current_track(), Some(track_a()));
        assert!(!controller.starts_on_claim());

        controller.request_claim();
        wait_until(
            || controller.snapshot_resume_seconds() == Some(90.0),
            "the other device's position",
        )
        .await;
        pause(150).await;
        assert_eq!(controller.session_state(), SessionState::Active);
        assert_eq!(f.downloads(), downloads);
        assert!(!f.player.is_playing());

        controller.resume_from_snapshot();
        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.player.elapsed.get(), 90.0);
    });
}

#[test]
fn taking_over_what_was_paused_here_leaves_it_paused_at_the_new_position() {
    run(async {
        let f = Fixture::new();
        let controller = f.displaced_controller().await;
        *f.script.saved_progress.borrow_mut() =
            r#"{"position_ms":90000,"duration_ms":120000,"completed":false,"last_played_at":null}"#
                .to_owned();

        controller.request_claim();

        wait_until(|| f.player.elapsed.get() == 90.0, "the new position").await;
        pause(150).await;
        assert_eq!(controller.session_state(), SessionState::Active);
        assert!(!f.player.is_playing());
    });
}

#[test]
fn play_and_skip_right_after_a_take_over_wait_for_the_other_devices_position() {
    run(async {
        let f = Fixture::new();
        let controller = f.displaced_controller().await;
        *f.script.saved_progress.borrow_mut() =
            r#"{"position_ms":90000,"duration_ms":120000,"completed":false,"last_played_at":null}"#
                .to_owned();
        let fetches = f.server.calls_to("GET", "/progress").len();
        let saves = f.server.calls_to("POST", "/progress").len();
        let release = f.hold(Some("GET"), "/progress");

        controller.request_claim();
        wait_until(
            || f.server.calls_to("GET", "/progress").len() == fetches + 1,
            "the position to be asked for",
        )
        .await;
        controller.skip(30.0);
        controller.toggle_playback();
        pause(150).await;
        assert_eq!(controller.session_state(), SessionState::Activating);
        assert!(!f.player.is_playing());
        assert_eq!(f.server.calls_to("POST", "/progress").len(), saves);

        release.open();
        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.player.elapsed.get(), 90.0);
    });
}

#[test]
fn an_episode_is_not_downloaded_on_a_session_another_device_took() {
    run(async {
        let f = Fixture::new();
        f.script.validate_status.set(409);
        // What was last heard is that the session is this app's.
        let controller = f.controller(true);

        controller.play(track_a());
        wait_until(
            || controller.session_state() == SessionState::Displaced,
            "the displacement",
        )
        .await;
        pause(150).await;
        assert_eq!(f.downloads(), 0);
        assert_eq!(controller.phase(), PlaybackPhase::Idle);

        f.script.validate_status.set(200);
        controller.request_claim();
        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.downloads(), 1);
    });
}

#[test]
fn losing_the_session_stops_a_download() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        let release = f.hold(None, "/audio");
        controller.play(track_a());
        wait_until(|| f.downloads() == 1, "the download").await;

        controller.auth().set_player_session_token(None);
        assert_eq!(controller.phase(), PlaybackPhase::Idle);
        release.open();
        pause(150).await;
        assert_eq!(controller.session_state(), SessionState::Displaced);
        assert!(!f.player.has_loaded_audio());

        // It was asked for: it goes on when the session is taken back.
        controller.request_claim();
        wait_until(|| f.player.is_playing(), "playback to start").await;
    });
}

#[test]
fn an_episode_picked_while_the_session_is_claimed_starts_with_it() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(false);
        let release = f.hold(None, "/session/claim");
        controller.request_claim();
        wait_until(
            || !f.server.calls_to("POST", "/session/claim").is_empty(),
            "the claim",
        )
        .await;
        assert!(!controller.is_playing_or_starting());

        controller.play(track_a());
        pause(150).await;
        assert_eq!(controller.session_state(), SessionState::Activating);
        assert!(controller.is_playing_or_starting());
        assert_eq!(f.downloads(), 0);
        release.open();

        wait_until(|| f.player.is_playing(), "playback to start").await;
    });
}

#[test]
fn a_completed_episode_keeps_its_replay_gate_when_its_position_cannot_be_read_after_a_claim() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.player.finish_playback();
        wait_until(|| controller.replay_confirm_needed(), "the replay gate").await;
        controller.auth().set_player_session_token(None);

        // Asked for again without the session, from its page.
        controller.play(track_a());
        wait_until(|| controller.starts_on_claim(), "the start to wait").await;
        f.script.progress_get_status.set(500);
        controller.request_claim();

        wait_until(
            || controller.session_state() == SessionState::Active,
            "the session",
        )
        .await;
        pause(150).await;
        assert!(!f.player.is_playing());
        assert!(controller.replay_confirm_needed());
    });
}

#[test]
fn a_pause_from_the_media_keys_withdraws_a_start_waiting_for_the_session() {
    run(async {
        let f = Fixture::new();
        let controller = f.interrupted_controller().await;

        f.player.remote_pause();
        controller.request_claim();

        wait_until(
            || controller.session_state() == SessionState::Active,
            "the session",
        )
        .await;
        pause(150).await;
        assert!(!f.player.is_playing());
    });
}

#[test]
fn every_other_start_asks_the_server_first() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        // Before the download, and again once it is there.
        assert_eq!(f.validations(), 2);

        controller.toggle_playback();
        controller.toggle_playback();
        wait_until(|| f.player.is_playing(), "playback to resume").await;
        assert_eq!(f.validations(), 3);
        let validations = f.server.calls_to("POST", "/session/validate");
        assert_eq!(validations[2].player_session.as_deref(), Some("p1"));
    });
}

#[test]
fn play_on_a_session_another_device_took_starts_nothing_and_offers_take_over() {
    run(async {
        let f = Fixture::new();
        let controller = f.paused_controller().await;

        f.script.validate_status.set(409);
        controller.toggle_playback();

        wait_until(
            || controller.session_state() == SessionState::Displaced,
            "the displacement",
        )
        .await;
        assert!(!f.player.is_playing());
        assert_eq!(controller.auth().player_session_token(), None);
        assert!(!controller.is_confirming_session());
    });
}

#[test]
fn play_starts_anyway_when_the_server_gives_no_answer_in_time() {
    run(async {
        let f = Fixture::new();
        let controller = f.paused_controller().await;
        f.server.hold(|call| {
            if call.path.ends_with("/session/validate") {
                Box::pin(pending())
            } else {
                Box::pin(async {})
            }
        });

        controller.toggle_playback();

        // Long enough to be worth showing.
        wait_until(|| controller.is_confirming_session(), "the wait to show").await;
        assert!(!f.player.is_playing());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert!(!controller.is_confirming_session());
        assert_eq!(
            controller.auth().player_session_token().as_deref(),
            Some("p1")
        );
    });
}

#[test]
fn a_pause_from_the_media_keys_withdraws_a_start_still_waiting() {
    run(async {
        let f = Fixture::new();
        let controller = f.paused_controller().await;
        let asked = f.validations();
        let release = f.hold(None, "/session/validate");

        f.player.remote_play();
        // Asked for again meanwhile, it is the same start.
        f.player.remote_play();
        wait_until(|| f.validations() == asked + 1, "the check").await;
        f.player.remote_pause();
        release.open();

        pause(150).await;
        assert!(!f.player.is_playing());
        assert_eq!(f.validations(), asked + 1);

        // The next Play is a start of its own.
        f.server.hold_nothing();
        controller.toggle_playback();
        wait_until(|| f.player.is_playing(), "playback to start").await;
    });
}

#[test]
fn marking_completed_withdraws_a_start_still_waiting() {
    run(async {
        let f = Fixture::new();
        let controller = f.paused_controller().await;
        let asked = f.validations();
        let release = f.hold(None, "/session/validate");

        controller.toggle_playback();
        wait_until(|| f.validations() == asked + 1, "the check").await;
        controller.mark_completed();
        release.open();

        wait_until(|| controller.replay_confirm_needed(), "the replay gate").await;
        pause(150).await;
        assert!(!f.player.is_playing());
    });
}

#[test]
fn pausing_saves_the_position_once() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        f.player.elapsed.set(42.5);
        controller.toggle_playback();

        wait_until(|| !f.progress_posts(7).is_empty(), "the save").await;
        let posts = f.progress_posts(7);
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["position_ms"], 42500);
        assert_eq!(posts[0]["duration_ms"], 120000);
        assert_eq!(posts[0]["completed"], false);
        let saves = f.server.calls_to("POST", "/progress");
        assert_eq!(saves.len(), 1);
        assert_eq!(saves[0].player_session.as_deref(), Some("p1"));
        wait_until(
            || controller.last_progress_synced_at().is_some(),
            "the sync time",
        )
        .await;
        assert_eq!(controller.current_track_tick(), 1);
    });
}

#[test]
fn quitting_while_it_plays_stops_it_and_saves_where_it_was_left() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        let before = f.progress_posts(7).len();

        f.player.elapsed.set(33.0);
        controller.shutdown().await;
        assert!(!f.player.is_playing());
        assert_eq!(f.posted_positions(7)[before..], [33000]);
        assert_eq!(controller.pending_progress_count(), 0);
    });
}

#[test]
fn quitting_does_not_lose_the_position_to_a_server_that_does_not_answer() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        let _never = f.hold(Some("POST"), "/progress");
        f.player.elapsed.set(33.0);
        let quitting = tokio::time::timeout(Duration::from_millis(150), controller.shutdown());
        assert!(quitting.await.is_err());
        let left = PendingProgressStore::new(f.file("pending-progress.json")).entries();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].position_ms, 33000);
    });
}

#[test]
fn quitting_after_another_device_took_over_leaves_its_position() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        f.script.progress_post_status.set(409);
        f.player.elapsed.set(33.0);
        controller.shutdown().await;
        assert_eq!(controller.session_state(), SessionState::Displaced);
        assert_eq!(controller.pending_progress_count(), 0);
    });
}

#[test]
fn the_natural_end_saves_one_completion_and_asks_before_replaying() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        f.player.finish_playback();

        wait_until(|| controller.replay_confirm_needed(), "the replay gate").await;
        let posts = f.progress_posts(7);
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["completed"], true);
        assert_eq!(controller.completion_tick(), 1);

        // Completed: play does nothing until the replay is confirmed.
        controller.toggle_playback();
        assert!(!f.player.is_playing());
        controller.confirm_replay();
        wait_until(|| f.player.is_playing(), "the replay").await;
        assert_eq!(f.player.elapsed.get(), 0.0);
    });
}

#[test]
fn replaying_a_finished_episode_before_its_audio_is_loaded_loads_it_and_plays_from_the_beginning() {
    run(async {
        let f = Fixture::new();
        f.script.server_keeps_progress.set(true);
        let first = f.controller(true);
        first.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.player.finish_playback();
        wait_until(|| first.replay_confirm_needed(), "the replay gate").await;
        f.player.stop();

        // The next launch shows the episode as completed, with nothing loaded.
        let controller = f.controller(true);
        assert!(controller.replay_confirm_needed());
        assert!(!f.player.has_loaded_audio());

        controller.confirm_replay();

        // The server still says completed: that does not put the gate back.
        wait_until(|| f.player.is_playing(), "the replay").await;
        assert_eq!(f.player.elapsed.get(), 0.0);
        assert!(!controller.replay_confirm_needed());
    });
}

#[test]
fn a_save_refused_with_409_means_another_device_took_over() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        f.script.progress_post_status.set(409);
        f.player.elapsed.set(50.0);
        controller.seek_to_progress(0.5);

        wait_until(
            || controller.session_state() == SessionState::Displaced,
            "the displacement",
        )
        .await;
        assert!(!f.player.is_playing());
        assert_eq!(controller.auth().player_session_token(), None);
        assert!(!f.player.remote_play_enabled());

        // Taking over claims a new session and resumes from the server's
        // position.
        f.script.progress_post_status.set(200);
        *f.script.saved_progress.borrow_mut() =
            r#"{"position_ms":90000,"duration_ms":120000,"completed":false,"last_played_at":null}"#
                .to_owned();
        controller.request_claim();
        wait_until(|| f.player.is_playing(), "playback to resume").await;
        assert_eq!(f.player.elapsed.get(), 90.0);
        assert_eq!(controller.session_state(), SessionState::Active);
    });
}

#[test]
fn the_heartbeat_losing_the_session_pauses_playback() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        controller.auth().set_player_session_token(None);

        assert_eq!(controller.session_state(), SessionState::Displaced);
        assert!(!f.player.is_playing());
    });
}

#[test]
fn an_unreachable_server_queues_the_save_and_the_next_accepted_one_flushes_it() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        f.script.offline.set(true);
        f.player.elapsed.set(60.0);
        controller.toggle_playback();
        wait_until(
            || controller.pending_progress_count() == 1,
            "the queued save",
        )
        .await;
        assert!(controller.is_offline());

        f.script.offline.set(false);
        let refused = f.progress_posts(7).len();
        controller.toggle_playback();
        wait_until(|| f.player.is_playing(), "playback to resume").await;
        f.player.elapsed.set(61.0);
        controller.toggle_playback();
        wait_until(
            || controller.pending_progress_count() == 0,
            "the queue to empty",
        )
        .await;
        assert!(!controller.is_offline());
        // The accepted write replaced the queued one: it is not sent after it.
        assert_eq!(f.posted_positions(7)[refused..], [61000]);
    });
}

#[test]
fn a_queued_save_of_an_episode_the_server_no_longer_has_is_dropped_and_the_ones_behind_it_are_sent()
{
    run(async {
        let f = Fixture::new();
        let queue = PendingProgressStore::new(f.file("pending-progress.json"));
        for (episode_id, position_ms, hours_ago) in [(7, 10000, 2), (9, 45000, 1)] {
            queue.append(PendingProgressEntry {
                track: TrackId::Episode(episode_id),
                position_ms,
                duration_ms: Some(120000),
                completed: false,
                recorded_at: Utc::now() - chrono::Duration::hours(hours_ago),
            });
        }
        f.script.deleted_episode_id.set(Some(7));

        let controller = f.controller(true);
        assert_eq!(controller.pending_progress_count(), 2);
        controller.play(track_b());

        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(controller.pending_progress_count(), 0);
        assert_eq!(f.posted_positions(9), [45000]);
    });
}

#[test]
fn switching_episodes_saves_the_outgoing_position() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.player.elapsed.set(75.0);

        controller.play(track_b());

        wait_until(
            || f.player.is_playing() && controller.current_track() == Some(track_b()),
            "the new episode",
        )
        .await;
        assert_eq!(f.posted_positions(7), [75000]);
        assert!(f.progress_posts(8).is_empty());
        assert_eq!(f.player.prepared_file_name().as_deref(), Some("8.m4a"));
        assert!(!f.file("episodes").join("7.m4a").exists());
    });
}

#[test]
fn another_episode_shows_at_once_while_the_old_ones_position_is_still_being_saved() {
    run(async {
        let f = Fixture::new();
        f.script.server_keeps_progress.set(true);
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.player.elapsed.set(75.0);

        let gate = f.hold(Some("POST"), "/progress");
        controller.play(track_b());
        assert_eq!(controller.current_track(), Some(track_b()));
        assert_eq!(controller.phase(), PlaybackPhase::Preparing);
        controller.cancel_download();
        assert_eq!(controller.phase(), PlaybackPhase::Idle);

        // Back to the first one: it is not asked for before its own save is
        // through.
        controller.play(track_a());
        pause(100).await;
        assert!(!f.player.is_playing());
        gate.open();
        wait_until(|| f.player.is_playing(), "the first episode").await;
        assert_eq!(f.player.elapsed.get(), 75.0);
        assert_eq!(f.posted_positions(7), [75000]);
        assert!(f.progress_posts(8).is_empty());
    });
}

#[test]
fn an_episode_whose_position_cannot_be_read_does_not_start_from_its_beginning() {
    run(async {
        let f = Fixture::new();
        f.script.progress_get_status.set(500);
        let controller = f.controller(true);
        controller.play(track_a());
        // Its chapters may come meanwhile.
        controller.update_cached_chapters(Vec::new());

        wait_until(|| controller.load_error().is_some(), "the error").await;
        assert_eq!(controller.phase(), PlaybackPhase::Idle);
        assert!(!f.player.has_loaded_audio());
        assert_eq!(controller.snapshot_resume_seconds(), None);
        // The player offers to try again.
        assert!(controller.needs_resume_from_snapshot());

        f.script.progress_get_status.set(200);
        controller.resume_from_snapshot();
        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.player.elapsed.get(), 30.0);
        assert_eq!(controller.load_error(), None);
    });
}

#[test]
fn a_launch_shows_the_last_episode_and_picking_another_does_not_rewind_it() {
    run(async {
        let f = Fixture::new();
        let first = f.controller(true);
        first.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        first.toggle_playback();
        f.player.stop();

        // The next launch: the snapshot is on screen, nothing is loaded.
        let controller = f.controller(true);
        assert_eq!(controller.current_track(), Some(track_a()));
        assert!(controller.needs_resume_from_snapshot());
        assert_eq!(controller.snapshot_resume_seconds(), Some(30.0));

        controller.play(track_b());
        wait_until(|| f.player.is_playing(), "the other episode").await;
        assert!(f.progress_posts(7).is_empty());
    });
}

/// Play episode A to 45 seconds, pause so that the position is saved, and
/// unload it: what a launch then finds on disk.
async fn played_to_45_seconds(f: &Fixture) {
    let first = f.controller(true);
    first.play(track_a());
    wait_until(|| f.player.is_playing(), "playback to start").await;
    f.player.elapsed.set(45.0);
    first.toggle_playback();
    wait_until(|| !f.progress_posts(7).is_empty(), "the save").await;
    f.player.stop();
}

#[test]
fn offline_with_the_file_on_disk_plays_from_the_snapshot() {
    run(async {
        let f = Fixture::new();
        played_to_45_seconds(&f).await;

        f.script.offline.set(true);
        f.settings.set(keys::PLAYER_SESSION_TOKEN, None);
        let controller = f.controller(false);
        controller.request_claim();
        wait_until(|| controller.is_offline(), "the claim to find no network").await;
        assert!(!f.player.is_playing());
        controller.resume_from_snapshot();

        wait_until(|| f.player.is_playing(), "offline playback").await;
        assert!(controller.is_offline());
        assert_eq!(controller.session_state(), SessionState::Active);
        assert_eq!(f.player.elapsed.get(), 45.0);

        // Only for that episode: another one, picked with the network back,
        // asks for a claim instead of playing without the session.
        f.script.offline.set(false);
        controller.play(track_b());
        wait_until(
            || controller.starts_on_claim() && controller.current_track() == Some(track_b()),
            "the other episode to wait",
        )
        .await;
        assert_eq!(controller.session_state(), SessionState::Inactive);
        assert!(!f.player.is_playing());
    });
}

#[test]
fn going_back_offline_to_where_playback_started_is_kept() {
    run(async {
        let f = Fixture::new();
        played_to_45_seconds(&f).await;
        f.script.offline.set(true);
        f.settings.set(keys::PLAYER_SESSION_TOKEN, None);
        let controller = f.controller(false);
        controller.resume_from_snapshot();
        wait_until(|| controller.starts_on_claim(), "the start to wait").await;
        controller.request_claim();
        wait_until(|| f.player.is_playing(), "offline playback").await;

        controller.seek_to_milliseconds(77_000);
        controller.seek_to_milliseconds(45_000);

        let queued = PendingProgressStore::new(f.file("pending-progress.json")).entries();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].position_ms, 45_000);
        assert_eq!(controller.snapshot_resume_seconds(), Some(45.0));
    });
}

#[test]
fn an_offline_start_ends_when_the_server_answers_before_it_plays() {
    run(async {
        let f = Fixture::new();
        played_to_45_seconds(&f).await;

        // The claim finds no network; the progress fetch right after it does.
        f.script.claim_offline.set(true);
        f.settings.set(keys::PLAYER_SESSION_TOKEN, None);
        let controller = f.controller(false);
        controller.resume_from_snapshot();
        wait_until(|| controller.starts_on_claim(), "the start to wait").await;
        let asked = f.server.calls_to("GET", "/progress").len();
        controller.request_claim();

        wait_until(
            || {
                f.server.calls_to("GET", "/progress").len() > asked
                    && controller.session_state() == SessionState::Inactive
            },
            "the server's answer",
        )
        .await;
        pause(150).await;
        assert!(controller.starts_on_claim());
        assert!(!controller.is_offline());
        assert!(!f.player.is_playing());
        assert_eq!(controller.pending_progress_count(), 0);

        f.script.claim_offline.set(false);
        controller.request_claim();
        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(
            controller.auth().player_session_token().as_deref(),
            Some("p1")
        );
    });
}

#[test]
fn a_position_queued_offline_is_sent_before_the_server_is_asked_where_to_resume() {
    run(async {
        let f = Fixture::new();
        f.script.server_keeps_progress.set(true);
        let first = f.controller(true);
        first.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.script.offline.set(true);
        f.player.elapsed.set(100.0);
        first.toggle_playback();
        wait_until(|| first.pending_progress_count() == 1, "the queued save").await;
        f.player.stop();

        // The next launch, with the server back: it still has the old position.
        f.script.offline.set(false);
        let controller = f.controller(true);
        controller.play(track_a());

        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.player.elapsed.get(), 100.0);
        assert_eq!(controller.pending_progress_count(), 0);
        assert_eq!(controller.snapshot_resume_seconds(), Some(100.0));
    });
}

#[test]
fn another_episode_opened_while_a_completion_is_saved_leaves_both_as_they_are() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        let release = f.hold(Some("POST"), "/episodes/7/progress");

        f.player.finish_playback();
        wait_until(
            || !f.progress_posts(7).is_empty(),
            "the completion to be sent",
        )
        .await;
        controller.play(track_b());
        wait_until(
            || controller.current_track() == Some(track_b()),
            "the other episode",
        )
        .await;
        release.open();

        wait_until(
            || f.player.is_playing() && controller.completion_tick() == 1,
            "the other episode to play",
        )
        .await;
        pause(100).await;
        // The outgoing episode is not written as incomplete behind its
        // completion...
        let posts = f.progress_posts(7);
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["completed"], true);
        // ...and its replay gate does not land on the episode opened since.
        assert!(!controller.replay_confirm_needed());
        assert_eq!(controller.load_error(), None);
    });
}

#[test]
fn a_session_claim_answered_after_sign_out_leaves_nothing_behind() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(false);
        let release = f.hold(None, "/session/claim");

        let claiming = controller.clone();
        let claim = tokio::task::spawn_local(async move { claiming.claim().await });
        wait_until(
            || !f.server.calls_to("POST", "/session/claim").is_empty(),
            "the claim",
        )
        .await;
        controller.auth().logout();
        release.open();
        claim.await.unwrap();

        assert_eq!(controller.auth().player_session_token(), None);
        assert_eq!(f.settings.get(keys::PLAYER_SESSION_TOKEN), None);
        assert_eq!(controller.session_state(), SessionState::Inactive);
        assert_eq!(controller.load_error(), None);
    });
}

#[test]
fn a_session_lost_while_the_position_is_fetched_after_a_claim_starts_nothing() {
    run(async {
        let f = Fixture::new();
        let controller = f.interrupted_controller().await;
        let fetches = f.server.calls_to("GET", "/progress").len();
        let release = f.hold(Some("GET"), "/progress");

        controller.request_claim();
        wait_until(
            || f.server.calls_to("GET", "/progress").len() == fetches + 1,
            "the position to be asked for",
        )
        .await;
        // The heartbeat learns that another device has claimed the session.
        controller.auth().set_player_session_token(None);
        release.open();

        pause(150).await;
        assert_eq!(controller.session_state(), SessionState::Displaced);
        assert!(!f.player.is_playing());
    });
}

#[test]
fn progress_the_user_deleted_is_not_sent_from_the_queue_afterwards() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.script.offline.set(true);
        f.player.elapsed.set(60.0);
        controller.toggle_playback();
        wait_until(
            || controller.pending_progress_count() == 1,
            "the queued save",
        )
        .await;

        f.script.offline.set(false);
        delete_progress_of_a(&controller).await;

        assert_eq!(controller.pending_progress_count(), 0);
        assert!(PendingProgressStore::new(f.file("pending-progress.json")).is_empty());

        // Nor by quitting.
        let before = f.progress_posts(7).len();
        controller.shutdown().await;
        assert_eq!(f.progress_posts(7).len(), before);
        assert_eq!(controller.pending_progress_count(), 0);
    });
}

async fn delete_progress_of_a(controller: &Playback) {
    let client = controller.auth().create_client().unwrap();
    controller
        .delete_progress(episode_a().id, &client, "p1")
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn progress_the_user_deleted_is_not_brought_back_by_a_save_still_waiting() {
    run(async {
        let f = Fixture::new();
        let controller = f.paused_controller().await;
        let release = f.hold(Some("POST"), "/progress");
        controller.seek_to_milliseconds(50_000);
        wait_until(|| f.posted_positions(7) == [50000], "the slow save").await;
        controller.seek_to_milliseconds(60_000);
        pause(50).await;

        let deleting = controller.clone();
        let deletion =
            tokio::task::spawn_local(async move { delete_progress_of_a(&deleting).await });
        pause(50).await;
        release.open();
        deletion.await.unwrap();
        pause(150).await;

        let writes: Vec<String> = f
            .server
            .calls()
            .into_iter()
            .filter(|call| call.path.ends_with("/progress") && call.method != "GET")
            .map(|call| call.method)
            .collect();
        assert_eq!(writes, ["POST", "POST", "DELETE"]);
    });
}

#[test]
fn signing_out_stops_playback_and_removes_what_was_kept() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        controller.auth().logout();

        assert!(!f.player.is_playing());
        assert!(!f.player.has_loaded_audio());
        assert_eq!(controller.current_track(), None);
        assert_eq!(controller.session_state(), SessionState::Inactive);
        assert!(!f.file("playback-snapshot.json").exists());
        assert_eq!(std::fs::read_dir(f.file("episodes")).unwrap().count(), 0);
        assert!(f.progress_posts(7).is_empty());
    });
}

#[test]
fn marking_completed_pauses_and_saves_a_completion() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.player.elapsed.set(80.0);

        controller.mark_completed();

        wait_until(|| controller.replay_confirm_needed(), "the replay gate").await;
        assert!(!f.player.is_playing());
        let posts = f.progress_posts(7);
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["completed"], true);
        assert_eq!(posts[0]["position_ms"], 80000);
    });
}

#[test]
fn a_slow_save_cannot_undo_the_completion_asked_for_after_it() {
    run(async {
        let f = Fixture::new();
        f.script.server_keeps_progress.set(true);
        let controller = f.paused_controller().await;
        // Only the first write is slow.
        let slow = Gate::default();
        let release = slow.clone();
        let first = Cell::new(true);
        f.server.hold(move |call| {
            if call.method == "POST" && call.path.ends_with("/progress") && first.replace(false) {
                release.passed()
            } else {
                Box::pin(async {})
            }
        });

        controller.seek_to_milliseconds(50_000);
        wait_until(|| f.posted_positions(7) == [50000], "the slow save").await;
        // Superseded before it could be sent: never sent.
        controller.seek_to_milliseconds(60_000);
        pause(50).await;
        controller.mark_completed();
        pause(50).await;
        slow.open();

        wait_until(|| controller.replay_confirm_needed(), "the replay gate").await;
        pause(100).await;
        let saved: Value = serde_json::from_str(&f.script.saved_progress.borrow()).unwrap();
        assert_eq!(saved["completed"], true);
        assert_eq!(f.posted_positions(7), [50000, 60000]);
    });
}

#[test]
fn seeking_back_to_the_last_saved_position_while_a_save_is_out_is_saved_too() {
    run(async {
        let f = Fixture::new();
        f.script.server_keeps_progress.set(true);
        let controller = f.paused_controller().await;
        let release = f.hold(Some("POST"), "/progress");

        controller.seek_to_milliseconds(50_000);
        wait_until(|| f.posted_positions(7) == [50000], "the slow save").await;
        controller.seek_to_milliseconds(30_000);
        pause(50).await;
        release.open();

        wait_until(
            || f.posted_positions(7) == [50000, 30000],
            "the position gone back to",
        )
        .await;
    });
}

#[test]
fn a_save_still_waiting_at_sign_out_is_dropped() {
    run(async {
        let f = Fixture::new();
        let controller = f.paused_controller().await;
        let release = f.hold(Some("POST"), "/progress");

        controller.seek_to_milliseconds(50_000);
        wait_until(|| f.posted_positions(7) == [50000], "the slow save").await;
        controller.seek_to_milliseconds(60_000);
        pause(50).await;
        controller.auth().logout();
        release.open();

        pause(150).await;
        assert_eq!(f.posted_positions(7), [50000]);
        assert_eq!(controller.pending_progress_count(), 0);
        assert_eq!(controller.last_progress_synced_at(), None);
    });
}

#[test]
fn a_position_queued_offline_is_sent_when_a_waiting_episode_is_claimed() {
    run(async {
        let f = Fixture::new();
        f.script.server_keeps_progress.set(true);
        queue_100_seconds(&f);
        let controller = f.controller(false);
        controller.play(track_a());
        wait_until(|| controller.starts_on_claim(), "the start to wait").await;
        assert_eq!(controller.pending_progress_count(), 1);

        controller.request_claim();

        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.player.elapsed.get(), 100.0);
        assert_eq!(controller.pending_progress_count(), 0);
        assert_eq!(f.posted_positions(7), [100000]);
    });
}

/// Episode A left at 100 seconds, which the server does not have: it says 30.
fn queue_100_seconds(f: &Fixture) {
    PendingProgressStore::new(f.file("pending-progress.json")).append(PendingProgressEntry {
        track: TrackId::Episode(7),
        position_ms: 100_000,
        duration_ms: Some(120_000),
        completed: false,
        recorded_at: Utc::now(),
    });
}

#[test]
fn a_queued_position_that_cannot_be_sent_is_where_the_episode_starts() {
    run(async {
        let f = Fixture::new();
        queue_100_seconds(&f);
        f.script.progress_post_status.set(500);
        let controller = f.controller(true);

        controller.play(track_a());

        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.player.elapsed.get(), 100.0);
        assert_eq!(controller.pending_progress_count(), 1);
        assert_eq!(controller.snapshot_resume_seconds(), Some(100.0));
    });
}

#[test]
fn a_queued_position_that_cannot_be_sent_after_a_claim_is_where_the_episode_starts() {
    run(async {
        let f = Fixture::new();
        let controller = f.interrupted_controller().await;
        controller.enqueue_pending_progress(TrackId::Episode(7), 100_000, Some(120_000), false);
        f.script.progress_post_status.set(500);

        controller.request_claim();

        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.player.elapsed.get(), 100.0);
        assert_eq!(controller.pending_progress_count(), 1);
    });
}

#[test]
fn play_waits_for_the_natural_end_to_be_saved() {
    run(async {
        let f = Fixture::new();
        f.script.server_keeps_progress.set(true);
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        let release = f.hold(Some("POST"), "/progress");

        f.player.finish_playback();
        wait_until(|| !f.progress_posts(7).is_empty(), "the completion").await;
        controller.toggle_playback();
        pause(100).await;
        assert!(!f.player.is_playing());
        release.open();

        wait_until(|| controller.replay_confirm_needed(), "the replay gate").await;
        pause(100).await;
        assert!(!f.player.is_playing());
    });
}

#[test]
fn a_late_409_for_an_older_session_leaves_the_new_one_alone() {
    run(async {
        for current_episode in [true, false] {
            let f = Fixture::new();
            let controller = f.paused_controller().await;
            f.script.progress_post_status.set(409);
            let release = f.hold(Some("POST"), "/progress");

            if current_episode {
                controller.seek_to_milliseconds(50_000);
            } else {
                let marking = controller.clone();
                start(async move {
                    marking.mark_episode_completed(8, 1000, None).await;
                });
            }
            wait_until(
                || !f.server.calls_to("POST", "/progress").is_empty(),
                "the slow save",
            )
            .await;
            // Taken over by another device, and taken back.
            controller.auth().set_player_session_token(None);
            assert_eq!(controller.session_state(), SessionState::Displaced);
            controller.auth().set_player_session_token(Some("p2"));
            controller.set_session_state(SessionState::Active);
            release.open();

            pause(150).await;
            assert_eq!(controller.session_state(), SessionState::Active);
            assert_eq!(
                controller.auth().player_session_token().as_deref(),
                Some("p2")
            );
        }
    });
}

#[test]
fn skipping_while_paused_is_saved() {
    run(async {
        let f = Fixture::new();
        let controller = f.paused_controller().await;

        controller.skip(30.0);

        wait_until(|| f.posted_positions(7) == [60000], "the save").await;
        assert_eq!(controller.snapshot_resume_seconds(), Some(60.0));
    });
}

#[test]
fn without_a_sound_device_it_pauses_with_a_message_and_play_works_again() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        f.player.lose_output();
        let message = controller.load_error().unwrap();
        assert!(message.contains("no sound device"), "{message}");
        assert!(f.player.remote_play_enabled());

        controller.toggle_playback();
        wait_until(|| f.player.is_playing(), "playback to go on").await;
        assert_eq!(controller.load_error(), None);
    });
}

#[test]
fn play_after_a_refused_completion_sends_it_again() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.script.progress_post_status.set(500);
        f.player.finish_playback();
        wait_until(|| controller.load_error().is_some(), "the retry message").await;

        // Refused again: the message stays.
        controller.toggle_playback();
        wait_until(|| f.progress_posts(7).len() == 2, "the second try").await;
        pause(100).await;
        assert!(controller.load_error().is_some());
        assert!(!f.player.is_playing());

        f.script.progress_post_status.set(200);
        controller.toggle_playback();
        wait_until(|| controller.replay_confirm_needed(), "the replay gate").await;
        assert_eq!(controller.load_error(), None);
        assert!(!f.player.is_playing());
        let posts = f.progress_posts(7);
        assert_eq!(posts.len(), 3);
        for post in &posts {
            assert_eq!(post["completed"], true);
            assert_eq!(post["position_ms"], 120000);
        }
    });
}

#[test]
fn the_media_controls_show_when_it_aired_and_its_title() {
    assert_eq!(aired_line(&episode_a()), "2026-05-01 · 09:00–10:00");
    assert_eq!(
        now_playing_title(&track_a()),
        "2026-05-01 · 09:00–10:00 · May Day"
    );
    assert_eq!(now_playing_title(&track_b()), "2026-05-02");
}

#[test]
fn an_upload_is_played_and_saved_by_its_key_and_shown_at_the_next_launch() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);

        controller.play(upload());

        wait_until(|| f.player.is_playing(), "playback to start").await;
        assert_eq!(f.player.elapsed.get(), 30.0);
        assert_eq!(controller.current_audio_format().as_deref(), Some("mp3"));
        f.player.elapsed.set(45.0);
        controller.toggle_playback();
        let saved = format!("/uploads/progress?{UPLOAD_QUERY}");
        wait_until(
            || !f.server.calls_to("POST", &saved).is_empty(),
            "the position to be saved",
        )
        .await;
        let post = &f.server.calls_to("POST", &saved)[0];
        assert!(post.body.contains(r#""position_ms":45000"#));
        assert_eq!(post.player_session.as_deref(), Some("p1"));

        // The next launch, with no server: the file and the position are here.
        drop(controller);
        f.script.offline.set(true);
        let next = f.controller(false);
        assert_eq!(next.current_track(), Some(upload()));
        assert_eq!(next.snapshot_resume_seconds(), Some(45.0));
    });
}

#[test]
fn deleting_the_upload_that_plays_leaves_nothing_of_it() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(upload());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        controller.enqueue_pending_progress(
            TrackId::Upload(UPLOAD_KEY.to_owned()),
            1000,
            None,
            false,
        );
        let posts = || f.server.calls_to("POST", UPLOAD_QUERY).len();
        let before = posts();

        let client = controller.auth().create_client().unwrap();
        let deleted = controller.delete_upload(UPLOAD_KEY, &client).await;

        assert!(deleted.unwrap().is_ok());
        assert_eq!(
            f.server
                .calls_to("DELETE", &format!("/uploads?{UPLOAD_QUERY}"))
                .len(),
            1
        );
        assert!(!f.player.is_playing());
        assert!(!f.player.has_loaded_audio());
        assert_eq!(controller.current_track(), None);
        assert_eq!(controller.session_state(), SessionState::Active);
        assert_eq!(controller.pending_progress_count(), 0);
        assert_eq!(std::fs::read_dir(f.file("episodes")).unwrap().count(), 0);
        assert_eq!(f.controller(false).current_track(), None);
        // The pause saved nothing behind it.
        pause(100).await;
        assert_eq!(posts(), before);
    });
}

#[test]
fn deleting_another_upload_leaves_what_plays_alone() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(track_a());
        wait_until(|| f.player.is_playing(), "playback to start").await;

        let client = controller.auth().create_client().unwrap();
        let deleted = controller.delete_upload(UPLOAD_KEY, &client).await;

        assert!(deleted.unwrap().is_ok());
        assert!(f.player.is_playing());
        assert_eq!(controller.current_track(), Some(track_a()));
    });
}

#[test]
fn an_upload_the_server_does_not_delete_plays_on() {
    run(async {
        let f = Fixture::new();
        let controller = f.controller(true);
        controller.play(upload());
        wait_until(|| f.player.is_playing(), "playback to start").await;
        f.script.offline.set(true);

        let client = controller.auth().create_client().unwrap();
        let deleted = controller.delete_upload(UPLOAD_KEY, &client).await;

        assert!(deleted.unwrap().is_err());
        assert!(f.player.is_playing());
        assert_eq!(controller.current_track(), Some(upload()));
    });
}
