//! The screens' state, driven as the window drives it, against a fake server.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use ownplayer_desktop_base::audio_player::AudioPlayer;
use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_base::testing::{run, wait_until};
use ownplayer_desktop_client::auth::{Auth, AuthTimings, keys};
use ownplayer_desktop_client::downloader::AudioDownloader;
use ownplayer_desktop_client::playback::Playback;
use ownplayer_desktop_client::settings::SettingsStore;
use ownplayer_desktop_client::stores::{PendingProgressStore, SnapshotStore};
use ownplayer_desktop_client::testing::{
    Call, FakeP2p, FakePlayer, FakeServer, Gate, MemorySettings, Reply,
};
use ownplayer_desktop_window::command::Command;
use ownplayer_desktop_window::view::ViewState;
use ownplayer_desktop_window::{
    Action, Badge, Controls, DialogKind, LoadPhase, Page, Screen, Section,
};
use tempfile::TempDir;

use super::{Model, Shell};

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
    /// The uploads the server holds, oldest first, each its file name and its
    /// position.
    uploads: RefCell<Vec<(String, i64)>>,
    uploads_enabled: Cell<bool>,
    truncated: Cell<bool>,
    delete_status: Cell<u16>,
}

/// The key of an upload of the script's: all are of one day.
fn upload_key(name: &str) -> String {
    format!("2026/12/28/153000-{name}")
}

#[derive(Default)]
struct FakeShell {
    choices: Cell<u32>,
    quits: Cell<u32>,
}

impl Shell for FakeShell {
    fn choose_audio_files(&self) {
        self.choices.set(self.choices.get() + 1);
    }

    fn quit(&self) {
        self.quits.set(self.quits.get() + 1);
    }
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
            ("GET", "/status") => Reply::Json(format!(
                r#"{{"version":"1.2.3","uploads_enabled":{}}}"#,
                self.uploads_enabled.get()
            )),
            ("GET", "/uploads") => {
                let uploads: Vec<_> = self
                    .uploads
                    .borrow()
                    .iter()
                    .map(|(name, position_ms)| {
                        format!(
                            r#"{{"key":"{}","filename":"{name}","uploaded_at":"2026-12-28T15:30:00Z","position_ms":{position_ms},"duration_ms":120000,"completed":{},"last_played_at":null}}"#,
                            upload_key(name),
                            *position_ms == 120_000
                        )
                    })
                    .collect();
                Reply::Json(format!(
                    r#"{{"uploads":[{}],"truncated":{}}}"#,
                    uploads.join(","),
                    self.truncated.get()
                ))
            }
            ("POST", "/uploads") => {
                let name = call.path.split_once("filename=").unwrap().1.to_owned();
                if name.starts_with("refused") {
                    return Reply::Refused("not today");
                }
                self.uploads.borrow_mut().push((name.clone(), 0));
                Reply::Json(format!(
                    r#"{{"key":"{}","filename":"{name}","uploaded_at":"2026-12-28T15:30:00Z"}}"#,
                    upload_key(&name)
                ))
            }
            ("DELETE", "/uploads") => {
                if self.delete_status.get() != 200 {
                    return Reply::Status(self.delete_status.get());
                }
                let key = urlencoding::decode(call.path.split_once("key=").unwrap().1).unwrap();
                self.uploads
                    .borrow_mut()
                    .retain(|(name, _)| upload_key(name) != key);
                Reply::ok()
            }
            ("GET", "/uploads/audio") => Reply::Audio(vec![1, 2, 3, 4], "audio/mpeg"),
            ("GET", "/uploads/progress") => Reply::json(
                r#"{"position_ms":30000,"duration_ms":120000,"completed":false,"last_played_at":null}"#,
            ),
            ("POST", "/uploads/progress") => Reply::ok(),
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
    dir: TempDir,
    shell: Rc<FakeShell>,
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
            uploads: RefCell::new(Vec::new()),
            uploads_enabled: Cell::new(true),
            truncated: Cell::new(false),
            delete_status: Cell::new(200),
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
        let shell = Rc::new(FakeShell::default());
        let model = Model::new(
            auth.clone(),
            playback,
            player.clone(),
            shell.clone(),
            changes,
            Duration::from_secs(3600),
        );
        Self {
            dir,
            shell,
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

    /// Home, with its rails loaded.
    async fn home(&self) -> ViewState {
        self.until("home", |view| {
            view.screen == Screen::Main
                && view.page == Page::Home
                && view.in_progress_section.phase != LoadPhase::Loading
        })
        .await
    }

    /// From home to the stations, with their list loaded.
    async fn stations(&self) -> ViewState {
        self.home().await;
        self.act(Action::OpenStations);
        self.until("the stations", |view| {
            view.page == Page::Stations && view.list.phase == LoadPhase::Ready
        })
        .await
    }

    /// The uploads' page, with its list loaded.
    async fn open_uploads(&self) -> ViewState {
        self.home().await;
        self.until("the way to the uploads", |view| view.header.has_uploads)
            .await;
        self.act(Action::OpenUploads);
        self.until("the uploads", |view| {
            view.page == Page::Uploads
                && matches!(view.list.phase, LoadPhase::Ready | LoadPhase::Empty)
        })
        .await
    }

    /// Upload files of these names, as if chosen in the system's dialog.
    fn upload(&self, names: &[&str]) {
        let paths = names.iter().map(|name| {
            let path = self.dir.path().join(name);
            std::fs::write(&path, "sound").unwrap();
            path
        });
        self.model.handle(Command::Upload(paths.collect()));
    }

    /// From the stations down to the one episode's page, with its details
    /// loaded.
    async fn open_episode(&self) -> ViewState {
        self.stations().await;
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

/// The names of the pages under the one shown, the root first.
fn crumbs(view: &ViewState) -> Vec<&str> {
    view.crumbs
        .iter()
        .map(|crumb| crumb.text.as_str())
        .collect()
}

fn ids(rows: &[ownplayer_desktop_window::RowState]) -> Vec<String> {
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
        // It starts on the home page: a root, with nothing to go back to.
        let view = f.home().await;
        assert_eq!(view.header.title, "Home");
        assert_eq!(view.header.section, Section::Home);
        assert!(view.crumbs.is_empty() && view.rows.is_empty());
        assert!(!view.header.can_go_back);
        // A new sign-in holds no player session, and has nothing loaded: the
        // bar offers the session alone, and there is no page to open.
        assert_eq!(view.transport.controls, Controls::Claim);
        assert_eq!(view.transport.claim_text, "Take over");
        assert!(!view.transport.has_track);
        assert_eq!(view.transport.name, "Nothing loaded");
        assert_eq!(
            view.transport.line,
            "Take over to start listening on this device"
        );
        f.act(Action::Expand);
        assert!(!f.view().player.expanded);

        f.act(Action::TakeOver);
        let view = f
            .until("the session", |view| view.transport.badge == Badge::Active)
            .await;
        assert_eq!(view.transport.controls, Controls::Transport);
        assert!(!view.transport.can_toggle);
        assert_eq!(view.transport.line, "Pick an episode to start");
    });
}

#[test]
fn browsing_goes_down_to_an_episode_and_back_up() {
    run(async {
        let f = Fixture::new(true, true);
        // The stations are a root of their own: nothing to go back to.
        let view = f.stations().await;
        assert_eq!(ids(&view.rows), ["Station_radio1", "Station_radio2"]);
        assert_eq!(view.rows[0].title, "radio1");
        assert_eq!(view.rows[0].count, "1 show");
        assert_eq!(view.header.title, "Stations");
        assert_eq!(view.header.section, Section::Stations);
        assert!(view.crumbs.is_empty());
        assert!(!view.header.can_go_back);
        f.act(Action::Back);
        assert_eq!(f.view().page, Page::Stations);

        f.act_on(Action::OpenRow, 0);
        let view = f
            .until("the shows", |view| {
                view.page == Page::Shows && !view.rows.is_empty()
            })
            .await;
        assert_eq!(view.header.title, "radio1");
        assert_eq!(crumbs(&view), ["Stations"]);
        assert!(view.header.can_go_back);
        assert_eq!(ids(&view.rows), ["Show_1"]);
        assert_eq!(view.rows[0].title, "晨早新聞");
        assert_eq!(view.rows[0].count, "2 episodes");

        f.act_on(Action::OpenRow, 0);
        let view = f
            .until("the months", |view| {
                view.page == Page::Months && !view.rows.is_empty()
            })
            .await;
        assert_eq!(view.header.title, "晨早新聞");
        // The oldest month first, whatever order the server gave them in.
        assert_eq!(ids(&view.rows), ["Month_2026_11", "Month_2026_12"]);
        // Each by its name, under its year.
        assert_eq!(view.rows[0].heading, "2026");
        assert_eq!(view.rows[0].title, "November");
        assert_eq!(view.rows[1].heading, "");
        assert_eq!(view.rows[1].title, "December");
        assert_eq!(view.rows[1].label, "December 2026");

        f.act_on(Action::OpenRow, 1);
        let view = f
            .until("the episodes", |view| {
                view.page == Page::Episodes && !view.rows.is_empty()
            })
            .await;
        assert_eq!(ids(&view.rows), ["Episode_10"]);
        assert_eq!(view.header.title, "December 2026");
        assert_eq!(crumbs(&view), ["Stations", "radio1", "晨早新聞"]);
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
        // The top bar says where the episode is, all the way from the root.
        assert_eq!(view.header.title, "2026-12-20");
        assert_eq!(
            crumbs(&view),
            ["Stations", "radio1", "晨早新聞", "December 2026"]
        );
        assert_eq!(view.crumbs[0].id, "Crumb_0");
        assert_eq!(view.header.section, Section::Stations);
        assert_eq!(view.episode.show_name, "晨早新聞");
        assert_eq!(view.episode.title, "冬至特輯");
        assert_eq!(view.episode.station, "RADIO1");
        assert_eq!(view.episode.line, "2026-12-20 · 06:00–07:00");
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
        // A crumb leads straight back to its page, which is as it was left.
        f.act_on(Action::OpenCrumb, 1);
        let view = f.view();
        assert_eq!(view.page, Page::Shows);
        assert_eq!(ids(&view.rows), ["Show_1"]);
        assert_eq!(crumbs(&view), ["Stations"]);
        // The sidebar's entry leads to the root of its part of the app.
        f.act_on(Action::OpenRow, 0);
        assert_eq!(f.view().page, Page::Months);
        f.act(Action::OpenStations);
        let view = f.view();
        assert_eq!(view.page, Page::Stations);
        assert!(!view.header.can_go_back);
        f.act(Action::Home);
        let view = f.view();
        assert_eq!(view.page, Page::Home);
        assert_eq!(view.header.section, Section::Home);
        assert!(!view.header.can_go_back);
    });
}

#[test]
fn a_star_is_filled_at_once_and_emptied_again_when_the_server_refuses() {
    run(async {
        let f = Fixture::new(true, true);
        f.stations().await;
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

        f.act(Action::TakeOver);
        f.until("the session", |view| view.transport.badge == Badge::Active)
            .await;
        f.act_on(Action::RemoveInProgress, 0);
        let view = f.view();
        assert_eq!(view.dialog.title, "Remove from Continue listening?");
        assert_eq!(view.dialog.primary, "Mark as completed");
        assert!(!view.dialog.destructive);
        assert_eq!(view.dialog.secondary, "Delete progress");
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
                    && view.transport.controls == Controls::Transport
                    && view.transport.play_label == "Pause"
                    && view.player.has_chapters
            })
            .await;
        assert_eq!(view.player.show_name, "晨早新聞");
        assert_eq!(view.player.episode_title, "冬至特輯");
        assert_eq!(view.player.episode_line, "2026-12-20 · 06:00–07:00");
        // The header is that of the episode's page under it, word for word.
        assert_eq!(view.page, Page::Episode);
        assert_eq!(
            (
                &view.player.station,
                &view.player.show_name,
                &view.player.episode_title,
                &view.player.episode_line
            ),
            (
                &view.episode.station,
                &view.episode.show_name,
                &view.episode.title,
                &view.episode.line
            )
        );
        assert_eq!(view.player.station, "RADIO1");
        assert!(view.episode.playing_here);
        assert!(view.player.live);
        assert_eq!(view.player.title, "Now playing");
        // The top bar names the page, which is no part of the sidebar's, and
        // Back leaves it.
        assert_eq!(view.header.title, "Now playing");
        assert_eq!(view.header.section, Section::None);
        assert!(view.crumbs.is_empty());
        assert!(view.header.can_go_back);
        assert_eq!(view.player.status, "");
        // The bar has the same track, and the whole of its timeline.
        assert!(view.transport.has_track);
        assert_eq!(view.transport.name, "晨早新聞");
        assert_eq!(view.transport.line, "2026-12-20 · 06:00–07:00");
        assert!(view.transport.can_toggle && view.transport.can_skip);
        assert_eq!(view.transport.elapsed, "0:00");
        assert_eq!(view.transport.duration, "2:00");
        assert!(view.player.chapter_label.starts_with("Chapter 1 of 2"));
        assert_eq!(view.player_chapters.len(), 2);
        assert!(view.player_chapters[0].current);

        // Without a sound device it can still be marked completed.
        f.player.lose_output();
        let view = f.view();
        assert!(view.player.status.contains("no sound device"));
        assert!(view.player.show_mark && view.player.can_mark);
        f.act(Action::TogglePlayback);
        f.until("it to play again", |view| view.player.status.is_empty())
            .await;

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
        f.act(Action::Collapse);
        f.view();
        f.act(Action::Expand);
        let view = f.view();
        assert!(view.player.chapter_label.starts_with("Chapter 1 of 2"));

        // Back leaves the page for the one under it, where the bar plays on.
        assert!(!view.header.can_go_back || view.page == Page::Episode);
        f.act(Action::Back);
        let view = f.view();
        assert!(!view.player.expanded);
        assert_eq!(view.page, Page::Episode);
        assert!(view.transport.has_track);
        assert_eq!(view.transport.controls, Controls::Transport);
        assert_eq!(view.transport.play_label, "Pause");
        f.act(Action::TogglePlayback);
        f.until("the pause", |view| view.transport.play_label == "Play")
            .await;

        // Refresh, on the page, asks for its chapters and summaries again.
        f.act(Action::Expand);
        f.until("the page", |view| view.player.expanded).await;
        let asked = f.server.calls_to("GET", "/chapter_summaries").len();
        f.act(Action::Refresh);
        wait_until(
            || f.server.calls_to("GET", "/chapter_summaries").len() > asked,
            "the summaries to be asked for again",
        )
        .await;
        // Going home leaves it too.
        f.act(Action::Home);
        let view = f.view();
        assert!(!view.player.expanded);
        assert_eq!(view.page, Page::Home);
    });
}

#[test]
fn playing_without_the_session_downloads_nothing_and_the_bar_says_what_claiming_does() {
    run(async {
        let f = Fixture::new(true, false);
        assert_eq!(f.home().await.transport.claim_text, "Take over");
        f.open_episode().await;

        f.act(Action::PlayEpisode);
        let view = f
            .until("the way to start it", |view| {
                view.transport.claim_text == "Start playback"
            })
            .await;
        assert_eq!(view.transport.controls, Controls::Claim);
        assert!(view.transport.has_track && view.player.expanded);
        assert!(view.player.status.starts_with("Start playback"));
        assert!(f.server.calls_to("GET", "/audio").is_empty());

        f.act(Action::TakeOver);
        f.until("the transport", |view| view.transport.play_label == "Pause")
            .await;

        // Paused here and then taken: taking it back leaves it paused.
        f.act(Action::TogglePlayback);
        f.auth.set_player_session_token(None);
        assert_eq!(f.view().transport.claim_text, "Take over");
        f.act(Action::TakeOver);
        let view = f
            .until("the transport", |view| {
                view.transport.controls == Controls::Transport
            })
            .await;
        assert_eq!(view.transport.play_label, "Play");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!f.player.is_playing());
    });
}

#[test]
fn what_plays_is_marked_only_while_this_device_holds_the_session() {
    run(async {
        let f = Fixture::new(true, true);
        *f.script.in_progress.borrow_mut() = vec![recent_json(10, 30_000)];
        f.open_episode().await;
        assert!(!f.view().episode.playing_here);

        f.act(Action::PlayEpisode);
        f.until("the transport", |view| view.transport.play_label == "Pause")
            .await;
        f.act(Action::Collapse);
        assert!(f.view().episode.playing_here);
        f.act(Action::Home);
        let view = f
            .until("the card", |view| {
                view.page == Page::Home && !view.in_progress.is_empty()
            })
            .await;
        assert!(view.in_progress[0].playing_here);

        // Another device takes the session: the episode is still the one
        // loaded here, and nothing says that it plays here.
        f.auth.set_player_session_token(None);
        let view = f.view();
        assert_eq!(view.transport.badge, Badge::Displaced);
        assert!(view.transport.has_track);
        assert!(!view.in_progress[0].playing_here);
        // The bar offers to take it back, and the page says why it is silent.
        assert_eq!(view.transport.controls, Controls::Claim);
        assert_eq!(view.transport.claim_text, "Take over and play");
        assert!(view.player.status.starts_with("Another device is playing"));
        assert!(view.player.status_warning);
        assert!(!view.player.live);
        f.act_on(Action::OpenInProgress, 0);
        let view = f
            .until("the episode", |view| view.page == Page::Episode)
            .await;
        assert!(!view.episode.playing_here);
        // Opened from a home card, it is under home, with its month's list
        // between: that one says whose month it is.
        f.act(Action::Collapse);
        let view = f.view();
        assert_eq!(view.header.title, "2026-12-20");
        assert_eq!(crumbs(&view), ["Home", "晨早新聞 · December 2026"]);
        assert_eq!(view.header.section, Section::Home);
        f.act_on(Action::OpenCrumb, 0);
        let view = f.view();
        assert_eq!(view.page, Page::Home);
        assert!(!view.header.can_go_back);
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
        assert_eq!(view.dialog.primary, "Sign out");
        assert!(view.dialog.destructive);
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

#[test]
fn a_server_without_uploads_shows_no_way_to_them() {
    run(async {
        let f = Fixture::new(true, true);
        f.script.uploads_enabled.set(false);
        f.home().await;
        wait_until(
            || !f.server.calls_to("GET", "/status").is_empty(),
            "the server to be asked",
        )
        .await;
        f.until("home", |view| !view.header.refreshing).await;
        assert!(!f.view().header.has_uploads);
        f.act(Action::OpenUploads);
        assert_eq!(f.view().page, Page::Home);
    });
}

#[test]
fn uploads_are_listed_newest_first_with_how_far_each_was_listened_to() {
    run(async {
        let f = Fixture::new(true, true);
        *f.script.uploads.borrow_mut() = vec![
            ("old.m4a".to_owned(), 0),
            ("half.ogg".to_owned(), 60_000),
            ("done.mp3".to_owned(), 120_000),
        ];
        f.script.truncated.set(true);

        let view = f.open_uploads().await;

        // A root, like home and the stations.
        assert_eq!(view.header.title, "Uploads");
        assert_eq!(view.header.section, Section::Uploads);
        assert!(view.crumbs.is_empty());
        assert!(!view.header.can_go_back);
        assert!(view.uploads.truncated);
        let titles: Vec<_> = view.rows.iter().map(|row| row.title.as_str()).collect();
        assert_eq!(titles, ["done.mp3", "half.ogg", "old.m4a"]);
        for row in &view.rows {
            assert!(row.caption.starts_with("Uploaded 2026-12-2"), "{row:?}");
        }
        assert!(view.rows[0].caption.ends_with("·  Completed"));
        assert_eq!(view.rows[0].fraction, -1.0);
        assert!(view.rows[1].caption.ends_with("·  1:00 / 2:00"));
        assert_eq!(view.rows[1].fraction, 0.5);
        assert!(!view.rows[2].caption.contains('·'));
        assert_eq!(view.rows[2].fraction, -1.0);
    });
}

#[test]
fn files_are_uploaded_one_by_one_and_what_fails_says_why() {
    run(async {
        let f = Fixture::new(true, true);
        let view = f.open_uploads().await;
        assert_eq!(view.list.message, "Nothing uploaded yet.");
        assert!(!view.confirm_close);

        f.act(Action::ChooseUploads);
        assert_eq!(f.shell.choices.get(), 1);
        let gate = Gate::default();
        let release = gate.clone();
        f.server.hold(move |call| {
            if call.method == "POST" {
                release.passed()
            } else {
                Box::pin(async {})
            }
        });
        std::fs::write(f.dir.path().join("empty.mp3"), "").unwrap();
        f.upload(&["one.mp3", "two.M4A", "notes.txt", "refused.ogg"]);
        f.model
            .handle(Command::Upload(vec![f.dir.path().join("empty.mp3")]));
        let view = f
            .until("the first to be on its way", |view| {
                view.sending[0].text == "Finishing…"
            })
            .await;
        assert_eq!(view.sending.len(), 5);
        assert_eq!(view.sending[1].text, "Waiting…");
        assert!(view.sending[2].failed);
        assert!(view.confirm_close);
        // One at a time.
        assert_eq!(f.server.calls_to("POST", "").len(), 1);

        // Storing a file that is all sent may take longer than one on its way
        // may stand still.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(10 * 60)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(f.view().sending[0].text, "Finishing…");

        gate.open();
        let view = f
            .until("the uploads to end", |view| {
                view.rows.len() == 2 && !view.confirm_close
            })
            .await;
        let titles: Vec<_> = view.rows.iter().map(|row| row.title.as_str()).collect();
        assert_eq!(titles, ["two.M4A", "one.mp3"]);
        let left: Vec<_> = view
            .sending
            .iter()
            .map(|file| (file.name.as_str(), file.text.as_str()))
            .collect();
        assert_eq!(
            left,
            [
                ("notes.txt", "Not a supported type (.m4a, .ogg, .mp3)."),
                ("refused.ogg", "not today"),
                ("empty.mp3", "The file is empty."),
            ]
        );

        f.act_on(Action::DismissSending, view.sending[1].number);
        assert_eq!(f.view().sending.len(), 2);
    });
}

#[test]
fn a_file_taken_off_while_it_is_sent_makes_way_for_the_next() {
    run(async {
        let f = Fixture::new(true, true);
        f.open_uploads().await;
        f.server.leave_unread("stuck.mp3");
        // More than the connection takes on its own.
        let stuck = f.dir.path().join("stuck.mp3");
        let file = std::fs::File::create(&stuck).unwrap();
        file.set_len(64 << 20).unwrap();
        f.model.handle(Command::Upload(vec![stuck]));
        f.upload(&["next.mp3"]);
        let view = f
            .until("the first to be on its way", |view| {
                view.sending[0].text.starts_with("Uploading ") && view.sending[0].fraction > 0.0
            })
            .await;
        // The window's own button asks first.
        f.act(Action::AskQuit);
        assert_eq!(f.view().dialog.title, "Quit while uploading?");
        f.act(Action::DialogClose);
        assert_eq!(f.shell.quits.get(), 0);

        f.act_on(Action::DismissSending, view.sending[0].number);
        let view = f
            .until("the next", |view| {
                view.rows.len() == 1 && view.sending.is_empty()
            })
            .await;
        assert_eq!(view.rows[0].title, "next.mp3");

        // All sent, the server may have stored it: too late to take it back.
        f.upload(&["stuck.mp3"]);
        let view = f
            .until("the file to be sent", |view| {
                view.sending[0].text == "Finishing…"
            })
            .await;
        assert_eq!(view.sending[0].dismiss_id, "");
        f.act_on(Action::DismissSending, view.sending[0].number);
        assert_eq!(f.view().sending.len(), 1);
        f.act(Action::AskQuit);
        f.act(Action::DialogPrimary);
        assert_eq!(f.shell.quits.get(), 1);

        // Signed out, nothing is sent any more.
        f.auth.logout();
        assert!(!f.view().confirm_close);
    });
}

#[test]
fn an_upload_plays_from_its_row_and_shows_how_far_it_is() {
    run(async {
        let f = Fixture::new(true, true);
        *f.script.uploads.borrow_mut() = vec![("memo.mp3".to_owned(), 0)];
        f.open_uploads().await;

        f.act_on(Action::OpenRow, 0);
        let view = f
            .until("the transport", |view| {
                view.player.expanded && view.transport.play_label == "Pause"
            })
            .await;
        assert_eq!(view.player.show_name, "memo.mp3");
        assert!(view.player.episode_line.starts_with("Uploaded 2026-12-2"));
        assert_eq!(view.player.episode_title, "");
        assert_eq!(view.player.station, "");
        assert_eq!(view.player.format, "MP3");
        assert_eq!(view.player.details_text, "Show uploads");
        assert!(!view.player.has_chapters);
        assert!(f.server.calls_to("GET", "/chapter_summaries").is_empty());

        // Paused and left: its row has the position it was left at.
        f.player.elapsed.set(90.0);
        f.act(Action::TogglePlayback);
        f.act(Action::ShowTrackDetails);
        let view = f
            .until("the position", |view| {
                view.page == Page::Uploads
                    && view
                        .rows
                        .first()
                        .is_some_and(|row| row.caption.ends_with("1:30 / 2:00"))
            })
            .await;
        assert!(!view.player.expanded);
        assert!(view.rows[0].playing_here);
        assert!(view.rows[0].playing_id.starts_with("UploadPlayingHere_"));
        assert_eq!(view.rows[0].count, "");
        assert_eq!(view.rows[0].fraction, 0.75);

        // Its row opens the player again and starts nothing.
        f.act_on(Action::OpenRow, 0);
        assert!(f.view().player.expanded);
        assert!(!f.player.is_playing());
        assert_eq!(f.server.calls_to("GET", "progress").len(), 0);
    });
}

/// On a Mac and on Windows closing the window does not quit.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn quitting_while_something_plays_asks_nothing() {
    run(async {
        let f = Fixture::new(true, true);
        *f.script.uploads.borrow_mut() = vec![("memo.mp3".to_owned(), 0)];
        f.open_uploads().await;
        f.act_on(Action::OpenRow, 0);
        f.until("it to play", |view| view.transport.play_label == "Pause")
            .await;
        assert!(!f.view().confirm_close);
        f.act(Action::AskQuit);
        assert_eq!(f.view().dialog.kind, DialogKind::None);
        assert_eq!(f.shell.quits.get(), 1);
    });
}

#[cfg(not(any(target_os = "macos", windows)))]
#[test]
fn closing_while_something_plays_asks_first() {
    run(async {
        let f = Fixture::new(true, true);
        *f.script.uploads.borrow_mut() = vec![("memo.mp3".to_owned(), 0)];
        f.open_uploads().await;
        assert!(!f.view().confirm_close);

        // From the click on, not only once it is heard.
        f.act_on(Action::OpenRow, 0);
        assert!(f.view().confirm_close);
        f.until("it to play", |view| view.transport.play_label == "Pause")
            .await;
        assert!(f.view().confirm_close);
        f.act(Action::AskQuit);
        let view = f.view();
        assert_eq!(view.dialog.title, "Quit while playing?");
        assert_eq!(view.dialog.close, "Keep playing");
        f.act(Action::DialogClose);
        assert!(f.player.is_playing());
        assert_eq!(f.shell.quits.get(), 0);

        f.act(Action::AskQuit);
        f.act(Action::DialogPrimary);
        assert_eq!(f.shell.quits.get(), 1);

        // Paused, nothing is lost. It may pause just as the window asks.
        f.act(Action::TogglePlayback);
        let view = f.view();
        assert!(!view.confirm_close);
        f.act(Action::AskQuit);
        assert_eq!(f.view().dialog.kind, DialogKind::None);
        assert_eq!(f.shell.quits.get(), 2);
    });
}

#[test]
fn an_upload_is_deleted_only_once_confirmed() {
    run(async {
        let f = Fixture::new(true, true);
        *f.script.uploads.borrow_mut() = vec![("a.mp3".to_owned(), 0), ("b.mp3".to_owned(), 0)];
        f.open_uploads().await;

        f.act_on(Action::AskDeleteUpload, 0);
        let view = f.view();
        assert_eq!(view.dialog.title, "Delete this upload?");
        assert!(view.dialog.destructive);
        assert!(view.dialog.message.starts_with("b.mp3\nUploaded 2026-"));
        f.act(Action::DialogClose);
        assert!(f.server.calls_to("DELETE", "").is_empty());

        f.script.delete_status.set(502);
        f.act_on(Action::AskDeleteUpload, 0);
        f.act(Action::DialogPrimary);
        let view = f
            .until("the failure", |view| {
                view.dialog.title == "Couldn't delete the upload"
            })
            .await;
        assert_eq!(view.rows.len(), 2);
        f.act(Action::DialogClose);

        f.script.delete_status.set(200);
        f.act_on(Action::AskDeleteUpload, 0);
        f.act(Action::DialogPrimary);
        let view = f.until("the row to go", |view| view.rows.len() == 1).await;
        assert_eq!(view.rows[0].title, "a.mp3");
    });
}

#[test]
fn a_file_that_cannot_be_played_says_why() {
    run(async {
        let f = Fixture::new(true, true);
        *f.script.uploads.borrow_mut() = vec![("memo.mp3".to_owned(), 0)];
        *f.player.unsupported_reason.borrow_mut() = Some("Too large.".to_owned());
        f.open_uploads().await;

        f.act_on(Action::OpenRow, 0);
        let view = f.until("the failure", |view| view.player.unplayable).await;
        assert_eq!(view.player.unplayable_title, "Cannot play this upload");
        assert_eq!(view.player.unplayable_text, "Too large.");
    });
}
