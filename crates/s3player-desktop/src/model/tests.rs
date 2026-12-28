//! The screens' state, driven as the window drives it, against a fake server.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use tempfile::TempDir;

use super::view::ViewState;
use super::{Command, Model};
use crate::auth::{Auth, AuthTimings, keys};
use crate::changes::Changes;
use crate::downloader::AudioDownloader;
use crate::playback::Playback;
use crate::settings::SettingsStore;
use crate::stores::{PendingProgressStore, SnapshotStore};
use crate::testing::{
    Call, FakeP2p, FakePlayer, FakeServer, MemorySettings, Reply, run, wait_until,
};
use crate::ui::{Action, Badge, Controls, DialogKind, LoadPhase, MiniAction, Page, Screen};

const SHOW: &str = r#"{"id":1,"station":"radio1","name":"晨早新聞","episode_count":2}"#;
const CHAPTERS: &str =
    r#"[{"title":"開場","start":0,"end":60000},{"title":"粵曲選段","start":60000,"end":120000}]"#;

fn episode_json(id: i64, day: &str) -> String {
    format!(
        r#"{{"id":{id},"aired_on":"{day}","time_slot":"0600_0700","title":"冬至特輯","s3_key":"shows/radio1/{id}.m4a","chapters":{CHAPTERS}}}"#
    )
}

fn recent_json(id: i64, position_ms: i64) -> String {
    format!(
        r#"{{"id":{id},"aired_on":"2026-12-20","time_slot":"0600_0700","title":"冬至特輯","show_id":1,"show_name":"晨早新聞","station":"radio1","position_ms":{position_ms},"duration_ms":120000,"last_played_at":"2026-12-21T08:00:00Z"}}"#
    )
}

/// What the fake server holds and how it answers.
struct Script {
    favorite: Cell<bool>,
    favorite_status: Cell<u16>,
    in_progress: RefCell<Vec<String>>,
    completed: RefCell<Vec<String>>,
}

impl Script {
    fn answer(&self, call: &Call) -> Reply {
        let path = call.path.split('?').next().unwrap();
        let path = path.strip_prefix("/api/v1").unwrap_or(path);
        let list = |name: &str, items: &[String]| {
            Reply::Json(format!(r#"{{"{name}":[{}]}}"#, items.join(",")))
        };
        match (call.method.as_str(), path) {
            ("POST", "/auth/login") => {
                if call.body.contains("right") {
                    Reply::json(r#"{"token":"site-token"}"#)
                } else {
                    Reply::Status(401)
                }
            }
            ("GET", "/status") => Reply::json(r#"{"version":"1.2.3"}"#),
            ("GET", "/shows/stations") => Reply::json(
                r#"{"stations":[{"id":"radio1","show_count":1},{"id":"radio2","show_count":0}]}"#,
            ),
            ("GET", "/shows/stations/radio1/shows") => Reply::Json(format!(
                r#"{{"shows":[{{"id":1,"name":"晨早新聞","episode_count":2,"is_favorite":{}}}]}}"#,
                self.favorite.get()
            )),
            ("GET", "/shows/stations/radio2/shows") => Reply::json(r#"{"shows":[]}"#),
            ("GET", "/shows/favorites") => {
                let favorites = if self.favorite.get() {
                    vec![r#"{"id":1,"station":"radio1","name":"晨早新聞","episode_count":2,"favorited_at":"2026-12-01T00:00:00Z","latest_aired_on":"2026-12-20"}"#.to_owned()]
                } else {
                    Vec::new()
                };
                list("favorites", &favorites)
            }
            ("POST" | "DELETE", "/shows/1/favorite") => {
                if self.favorite_status.get() != 200 {
                    return Reply::Status(self.favorite_status.get());
                }
                self.favorite.set(call.method == "POST");
                Reply::ok()
            }
            ("GET", "/shows/1/months") => Reply::Json(format!(
                r#"{{"show":{SHOW},"months":[{{"year":2026,"month":12,"episode_count":1}},{{"year":2026,"month":11,"episode_count":1}}]}}"#
            )),
            ("GET", "/shows/1/months/2026/12/episodes") => Reply::Json(format!(
                r#"{{"show":{SHOW},"episodes":[{}]}}"#,
                episode_json(10, "2026-12-20")
            )),
            ("GET", "/shows/episodes/10") => {
                let episode = episode_json(10, "2026-12-20");
                Reply::Json(format!(
                    r#"{}, "show":{SHOW}}}"#,
                    episode.trim_end_matches('}')
                ))
            }
            ("GET", "/shows/episodes/10/chapter_summaries") => {
                Reply::json(r#"{"summaries":[{"index":1,"content":"The **news**."}]}"#)
            }
            ("GET", "/shows/episodes/10/audio") => Reply::Audio(vec![1, 2, 3, 4], "audio/mp4"),
            ("GET", "/player/in-progress") => list("episodes", &self.in_progress.borrow()),
            ("GET", "/player/recent-completed") => list("episodes", &self.completed.borrow()),
            ("POST", "/player/session/claim") => Reply::json(r#"{"session_token":"p1"}"#),
            ("POST", "/player/session/validate") => Reply::ok(),
            ("GET", "/player/episodes/10/progress") => {
                if self.completed.borrow().is_empty() {
                    Reply::json(
                        r#"{"position_ms":0,"duration_ms":null,"completed":false,"last_played_at":null}"#,
                    )
                } else {
                    Reply::json(
                        r#"{"position_ms":120000,"duration_ms":120000,"completed":true,"last_played_at":"2026-12-21T08:00:00Z"}"#,
                    )
                }
            }
            ("POST", "/player/episodes/10/progress") => {
                if call.body.contains(r#""completed":true"#) {
                    self.in_progress.borrow_mut().clear();
                    *self.completed.borrow_mut() = vec![recent_json(10, 120_000)];
                }
                Reply::ok()
            }
            ("DELETE", "/player/episodes/10/progress") => {
                self.in_progress.borrow_mut().clear();
                Reply::ok()
            }
            _ => Reply::Status(404),
        }
    }
}

struct Fixture {
    _dir: TempDir,
    script: Rc<Script>,
    server: FakeServer,
    player: Rc<FakePlayer>,
    auth: Rc<Auth>,
    model: Model,
}

impl Fixture {
    /// The app as a launch makes it: signed in or not, with or without the
    /// player session.
    fn new(signed_in: bool, with_session: bool) -> Self {
        let script = Rc::new(Script {
            favorite: Cell::new(false),
            favorite_status: Cell::new(200),
            in_progress: RefCell::new(Vec::new()),
            completed: RefCell::new(Vec::new()),
        });
        let answering = script.clone();
        let server = FakeServer::new(move |call| answering.answer(call));
        let settings = Rc::new(MemorySettings::default());
        if signed_in {
            settings.set(keys::HOST, Some(server.url().as_str()));
            settings.set(keys::TOKEN, Some("site-token"));
        }
        let dir = tempfile::tempdir().unwrap();
        let changes = Changes::new();
        let auth = Auth::new(
            settings.clone(),
            server.client(),
            Rc::new(FakeP2p::default()),
            AuthTimings {
                heartbeat_interval: Duration::from_secs(3600),
                ..AuthTimings::default()
            },
            changes.clone(),
        );
        if with_session {
            auth.set_player_session_token(Some("p1"));
        }
        let player = Rc::new(FakePlayer::default());
        let playback = Playback::new(
            auth.clone(),
            player.clone(),
            AudioDownloader::new(server.client(), dir.path().join("episodes")),
            SnapshotStore::new(dir.path().join("playback-snapshot.json")),
            PendingProgressStore::new(dir.path().join("pending-progress.json")),
            settings,
            Duration::from_secs(3600),
            changes.clone(),
        );
        let model = Model::new(
            auth.clone(),
            playback,
            player.clone(),
            changes,
            Duration::from_secs(3600),
        );
        Self {
            _dir: dir,
            script,
            server,
            player,
            auth,
            model,
        }
    }

    fn view(&self) -> ViewState {
        self.model.sync();
        self.model.view()
    }

    fn act(&self, action: Action) {
        self.model.handle(Command::ui(action));
    }

    fn act_on(&self, action: Action, index: i32) {
        self.model.handle(Command::Ui {
            action,
            index,
            text: String::new(),
            value: 0.0,
        });
    }

    fn type_into(&self, action: Action, text: &str) {
        self.model.handle(Command::Ui {
            action,
            index: 0,
            text: text.to_owned(),
            value: 0.0,
        });
    }

    async fn until(&self, what: &str, condition: impl Fn(&ViewState) -> bool) -> ViewState {
        wait_until(|| condition(&self.view()), what).await;
        self.view()
    }

    /// Home, with its stations and rails loaded.
    async fn home(&self) -> ViewState {
        self.until("home", |view| {
            view.screen == Screen::Main
                && view.page == Page::Home
                && view.list.phase == LoadPhase::Ready
                && view.in_progress_section.phase != LoadPhase::Loading
        })
        .await
    }

    /// From home down to the one episode's page, with its details loaded.
    async fn open_episode(&self) -> ViewState {
        self.home().await;
        self.act_on(Action::OpenRow, 0);
        self.until("the shows", |view| {
            view.page == Page::Shows && !view.rows.is_empty()
        })
        .await;
        self.act_on(Action::OpenRow, 0);
        self.until("the months", |view| {
            view.page == Page::Months && !view.rows.is_empty()
        })
        .await;
        self.act_on(Action::OpenRow, 1);
        self.until("the episodes", |view| {
            view.page == Page::Episodes && !view.rows.is_empty()
        })
        .await;
        self.act_on(Action::OpenRow, 0);
        self.until("the episode", |view| {
            view.page == Page::Episode && view.episode.details.phase == LoadPhase::Ready
        })
        .await
    }
}

fn ids(rows: &[crate::ui::RowState]) -> Vec<String> {
    rows.iter().map(|row| row.id.to_string()).collect()
}

#[test]
fn a_launch_without_a_sign_in_shows_the_form_and_signs_in_through_it() {
    run(async {
        let f = Fixture::new(false, false);
        let view = f.view();
        assert_eq!(view.screen, Screen::Login);
        assert!(!view.login.p2p);

        let host = f.server.url().to_string();
        f.type_into(Action::HostEdited, &host);
        f.type_into(Action::PasswordEdited, "wrong");
        // The app has taken in both edits: the window may show its text.
        let view = f.view();
        assert_eq!(view.fields.edits_seen, 2);
        assert_eq!(view.fields.host, host);
        f.act(Action::Login);
        let view = f
            .until("the refusal", |view| {
                !view.login.error.is_empty() && !view.login.busy
            })
            .await;
        assert_eq!(view.screen, Screen::Login);

        f.type_into(Action::PasswordEdited, "right");
        f.act(Action::Login);
        let view = f.home().await;
        assert_eq!(ids(&view.rows), ["Station_radio1", "Station_radio2"]);
        assert_eq!(view.header.title, "Stations");
        assert!(!view.header.can_go_back);
        // A new sign-in holds no player session.
        assert_eq!(view.mini.action, MiniAction::TakeOver);
    });
}

#[test]
fn browsing_goes_down_to_an_episode_and_back_up() {
    run(async {
        let f = Fixture::new(true, true);
        let view = f.home().await;
        assert_eq!(view.rows[0].title, "radio1");

        f.act_on(Action::OpenRow, 0);
        let view = f
            .until("the shows", |view| {
                view.page == Page::Shows && !view.rows.is_empty()
            })
            .await;
        assert_eq!(view.header.title, "radio1");
        assert!(view.header.can_go_back);
        assert_eq!(ids(&view.rows), ["Show_1"]);
        assert_eq!(view.rows[0].title, "晨早新聞");

        f.act_on(Action::OpenRow, 0);
        let view = f
            .until("the months", |view| {
                view.page == Page::Months && !view.rows.is_empty()
            })
            .await;
        assert_eq!(view.header.title, "晨早新聞");
        // The oldest month first, whatever order the server gave them in.
        assert_eq!(ids(&view.rows), ["Month_2026_11", "Month_2026_12"]);

        f.act_on(Action::OpenRow, 1);
        let view = f
            .until("the episodes", |view| {
                view.page == Page::Episodes && !view.rows.is_empty()
            })
            .await;
        assert_eq!(ids(&view.rows), ["Episode_10"]);
        assert_eq!(view.rows[0].title, "2026-12-20");
        assert_eq!(view.rows[0].subtitle, "冬至特輯");
        assert_eq!(view.rows[0].label, "2026-12-20 冬至特輯");

        f.act_on(Action::OpenRow, 0);
        let view = f
            .until("the episode", |view| {
                view.page == Page::Episode
                    && view.episode.details.phase == LoadPhase::Ready
                    && !view.episode_summaries.is_empty()
            })
            .await;
        assert_eq!(view.header.title, "Episode");
        assert_eq!(view.episode.show_name, "晨早新聞");
        assert_eq!(view.episode.title, "冬至特輯");
        assert_eq!(view.episode.date, "2026-12-20");
        let chapters: Vec<_> = view
            .episode_chapters
            .iter()
            .map(|chapter| (chapter.id.to_string(), chapter.title.to_string()))
            .collect();
        assert_eq!(
            chapters,
            [
                ("EpisodeChapter_0".to_owned(), "開場".to_owned()),
                ("EpisodeChapter_1".to_owned(), "粵曲選段".to_owned()),
            ]
        );
        assert_eq!(view.episode_summaries[0].content, "The **news**.");

        f.act(Action::Back);
        assert_eq!(f.view().page, Page::Episodes);
        f.act(Action::Home);
        let view = f.view();
        assert_eq!(view.page, Page::Home);
        assert!(!view.header.can_go_back);
    });
}

#[test]
fn a_star_is_filled_at_once_and_emptied_again_when_the_server_refuses() {
    run(async {
        let f = Fixture::new(true, true);
        f.home().await;
        f.act_on(Action::OpenRow, 0);
        let view = f
            .until("the shows", |view| {
                view.page == Page::Shows && !view.rows.is_empty()
            })
            .await;
        assert_eq!(view.rows[0].star, 1);

        f.act_on(Action::ToggleFavorite, 0);
        // Before the server has answered.
        assert_eq!(f.view().rows[0].star, 2);
        wait_until(
            || f.script.favorite.get(),
            "the server to hold the favorite",
        )
        .await;
        assert_eq!(f.view().rows[0].star, 2);

        f.script.favorite_status.set(500);
        f.act_on(Action::ToggleFavorite, 0);
        assert_eq!(f.view().rows[0].star, 1);
        f.until("the star to be put back", |view| view.rows[0].star == 2)
            .await;
        assert!(f.script.favorite.get());

        // Home shows the favorite.
        f.act(Action::Home);
        let view = f
            .until("the favorite on home", |view| !view.favorites.is_empty())
            .await;
        assert!(view.has_favorites);
        assert_eq!(view.favorites[0].id, "Favorite_1");
    });
}

#[test]
fn an_episode_in_progress_is_taken_out_only_with_the_player_session() {
    run(async {
        let f = Fixture::new(true, false);
        *f.script.in_progress.borrow_mut() = vec![recent_json(10, 30_000)];
        let view = f.home().await;
        assert_eq!(view.in_progress.len(), 1);
        assert_eq!(view.in_progress[0].id, "InProgress_10");
        assert_eq!(view.in_progress[0].remove_id, "InProgressRemove_10");
        assert_eq!(view.in_progress[0].fraction, 0.25);
        assert_eq!(view.in_progress[0].subtitle, "冬至特輯");
        assert_eq!(view.in_progress[0].caption, "2026-12-20 · 06:00–07:00");

        // Without the session the app only says why not.
        f.act_on(Action::RemoveInProgress, 0);
        let view = f.view();
        assert_eq!(view.dialog.kind, DialogKind::Message);
        assert_eq!(view.dialog.title, "No active player session");
        assert_eq!(view.dialog.primary, "");
        f.act(Action::DialogClose);
        assert_eq!(f.view().dialog.kind, DialogKind::None);
        assert!(f.server.calls_to("DELETE", "/progress").is_empty());

        f.act(Action::ClaimSession);
        f.until("the session", |view| view.mini.badge == Badge::Active)
            .await;
        f.act_on(Action::RemoveInProgress, 0);
        let view = f.view();
        assert_eq!(view.dialog.title, "Remove from Continue listening?");
        assert_eq!(view.dialog.primary, "Mark as Completed");
        assert_eq!(view.dialog.secondary, "Delete Progress");
        f.act(Action::DialogSecondary);
        let view = f
            .until("the card to go", |view| {
                view.in_progress.is_empty() && view.in_progress_section.phase == LoadPhase::Empty
            })
            .await;
        assert_eq!(view.dialog.kind, DialogKind::None);
        let deleted = f.server.calls_to("DELETE", "/player/episodes/10/progress");
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0].player_session.as_deref(), Some("p1"));
    });
}

#[test]
fn marking_an_episode_as_completed_moves_it_to_recently_completed() {
    run(async {
        let f = Fixture::new(true, true);
        *f.script.in_progress.borrow_mut() = vec![recent_json(10, 30_000)];
        let view = f.open_episode().await;
        assert!(!view.episode.completed);
        assert!(view.episode.can_mark);

        f.act(Action::MarkEpisodeCompleted);
        let view = f
            .until("the completion", |view| view.episode.completed)
            .await;
        assert_eq!(view.episode.mark_error, "");
        let saved = f.server.calls_to("POST", "/player/episodes/10/progress");
        assert!(saved.last().unwrap().body.contains(r#""completed":true"#));

        f.act(Action::Home);
        let view = f
            .until("home's rails", |view| !view.completed.is_empty())
            .await;
        assert_eq!(view.completed[0].id, "Completed_10");
        assert!(view.in_progress.is_empty());
    });
}

#[test]
fn playing_an_episode_opens_the_player_which_follows_and_scrubs_by_chapter() {
    run(async {
        let f = Fixture::new(true, true);
        f.open_episode().await;

        f.act(Action::PlayEpisode);
        let view = f
            .until("the transport", |view| {
                view.player.expanded
                    && view.player.controls == Controls::Transport
                    && view.player.play_label == "Pause"
                    && view.player.has_chapters
            })
            .await;
        assert_eq!(view.player.show_name, "晨早新聞");
        assert_eq!(view.player.episode_title, "冬至特輯");
        assert_eq!(view.player.episode_line, "2026-12-20 · 06:00–07:00");
        assert!(view.player.live);
        assert!(view.player.chapter_mode);
        assert!(view.player.chapter_label.starts_with("Chapter 1 of 2"));
        assert_eq!(view.player_chapters.len(), 2);
        assert!(view.player_chapters[0].current);

        // Next chapter shows the next one and seeks nowhere.
        f.act(Action::NextChapter);
        let view = f.view();
        assert!(view.player.chapter_label.starts_with("Chapter 2 of 2"));
        assert_eq!(view.player.chapter_minimum, 60.0);
        assert_eq!(view.player.chapter_maximum, 120.0);
        assert!(view.player.dimmed);
        assert_eq!(f.player.elapsed.get(), 0.0);

        // Letting the scrubber go there does.
        f.act(Action::ScrubStart);
        f.model.handle(Command::Ui {
            action: Action::ScrubCommit,
            index: 0,
            text: String::new(),
            value: 90.0,
        });
        assert_eq!(f.player.elapsed.get(), 90.0);
        let view = f.view();
        assert!(!view.player.dimmed);
        assert_eq!(view.fields.chapter_value, 90.0);
        assert!(view.player_chapters[1].current);

        // A chapter of the list is gone to at once.
        f.act_on(Action::SeekChapter, 0);
        assert_eq!(f.player.elapsed.get(), 0.0);

        // A slider that went away while it was held holds nothing any more.
        f.act(Action::NextChapter);
        f.act(Action::ScrubStart);
        f.act(Action::ToggleSeekMode);
        f.view();
        f.act(Action::ToggleSeekMode);
        let view = f.view();
        assert!(view.player.chapter_label.starts_with("Chapter 1 of 2"));

        f.act(Action::Collapse);
        let view = f.view();
        assert!(!view.player.expanded);
        assert!(view.mini.has_episode);
        assert_eq!(view.mini.action, MiniAction::PlayPause);
        assert!(view.mini.playing);
        f.act(Action::MiniPlayPause);
        f.until("the pause", |view| !view.mini.playing).await;
    });
}

#[test]
fn the_status_dialog_asks_the_server_for_its_version() {
    run(async {
        let f = Fixture::new(true, true);
        f.home().await;
        f.act(Action::OpenStatus);
        let view = f
            .until("the server's version", |view| {
                view.status.server_version == "1.2.3"
            })
            .await;
        assert_eq!(view.dialog.kind, DialogKind::Status);
        assert_eq!(view.status.app_version, crate::VERSION);
        assert!(!view.status.p2p);
        assert_eq!(view.status.connection_value, f.server.url().as_str());
        f.act(Action::DialogClose);
        assert_eq!(f.view().dialog.kind, DialogKind::None);
    });
}

#[test]
fn signing_out_asks_first() {
    run(async {
        let f = Fixture::new(true, true);
        f.home().await;
        f.act(Action::AskSignOut);
        let view = f.view();
        assert_eq!(view.dialog.kind, DialogKind::Message);
        assert_eq!(view.screen, Screen::Main);
        f.act(Action::DialogClose);
        assert_eq!(f.view().screen, Screen::Main);
        assert!(f.auth.is_authenticated());

        f.act(Action::AskSignOut);
        f.act(Action::DialogPrimary);
        let view = f
            .until("the sign-in form", |view| view.screen == Screen::Login)
            .await;
        assert_eq!(view.dialog.kind, DialogKind::None);
        assert!(!f.auth.is_authenticated());
    });
}
