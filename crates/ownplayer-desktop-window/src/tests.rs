//! The window itself, without a display: what it shows for a view, and what
//! its controls and shortcuts send. One test, because Slint has one event
//! loop per process.

use std::cell::RefCell;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementRoot};
use slint::ComponentHandle;

use super::probe::{self, press_key};
use super::*;
use crate::view::FieldValues;

type Sent = Rc<RefCell<Vec<(Action, i32, String, f32)>>>;

/// Let the event loop run: `changed` handlers and focus moves happen there.
async fn settle() {
    let (done, waited) = tokio::sync::oneshot::channel();
    slint::Timer::single_shot(Duration::from_millis(30), move || {
        let _ = done.send(());
    });
    let _ = waited.await;
}

fn take(sent: &Sent) -> Vec<(Action, i32, String, f32)> {
    std::mem::take(&mut sent.borrow_mut())
}

fn actions(sent: &Sent) -> Vec<Action> {
    take(sent).into_iter().map(|(action, ..)| action).collect()
}

fn label(window: &AppWindow, id: &str) -> String {
    let element = probe::find(window, id).unwrap_or_else(|| {
        panic!("no element {id}; on screen: {:?}", probe::ids(window));
    });
    probe::label(&element)
}

fn click(window: &AppWindow, id: &str) {
    let element = probe::find(window, id)
        .unwrap_or_else(|| panic!("no element {id}; on screen: {:?}", probe::ids(window)));
    probe::click(window, &element).unwrap();
}

fn invoke(window: &AppWindow, id: &str) {
    probe::find(window, id)
        .unwrap_or_else(|| panic!("no element {id}; on screen: {:?}", probe::ids(window)))
        .invoke_accessible_default_action();
}

/// Every control on screen says what it is, and can be found by an id.
fn assert_controls_are_named(window: &AppWindow, screen: &str) {
    window
        .root_element()
        .visit_descendants(|element| -> ControlFlow<()> {
            let control = matches!(
                element.accessible_role(),
                Some(AccessibleRole::Button | AccessibleRole::Slider)
            );
            // The parts of Slint's own widgets (a scroll bar's arrows) are
            // not this app's controls.
            let ours = element.accessible_id().is_some_and(|id| !id.is_empty());
            if control && (ours || element.accessible_label().is_some_and(|l| !l.is_empty())) {
                assert!(
                    ours,
                    "{screen}: the control {:?} has no accessible-id",
                    element.accessible_label()
                );
                assert!(
                    element.accessible_label().is_some_and(|l| !l.is_empty()),
                    "{screen}: the control {:?} has no accessible label",
                    element.accessible_id()
                );
            }
            ControlFlow::Continue(())
        });
}

fn login_view() -> ViewState {
    ViewState {
        screen: Screen::Login,
        login: LoginState {
            subtitle: "Enter the server's URL and the site password.".into(),
            submit_text: "Sign in".into(),
            version: "Version 1.0.0".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn row(id: &str, title: &str) -> RowState {
    RowState {
        id: id.into(),
        label: title.into(),
        title: title.into(),
        fraction: -1.0,
        ..Default::default()
    }
}

fn home_view() -> ViewState {
    ViewState {
        screen: Screen::Main,
        page: Page::Home,
        version: "Version 1.2.3".into(),
        header: HeaderState {
            title: "Home".into(),
            section: Section::Home,
            ..Default::default()
        },
        in_progress_section: SectionState {
            phase: LoadPhase::Ready,
            ..Default::default()
        },
        in_progress: vec![CardState {
            id: "InProgress_10".into(),
            label: "晨早新聞, 2026-12-20".into(),
            title: "晨早新聞".into(),
            fraction: 0.25,
            playing_here: true,
            remove_id: "InProgressRemove_10".into(),
            remove_label: "Remove 晨早新聞 from Continue listening".into(),
            ..Default::default()
        }],
        completed_section: SectionState {
            phase: LoadPhase::Empty,
            message: "No recently completed episodes yet.".into(),
        },
        transport: TransportState {
            has_track: true,
            name: "晨早新聞".into(),
            line: "2026-12-20 · 06:00–07:00".into(),
            controls: Controls::Transport,
            can_skip: true,
            play_icon: PlayIcon::Play,
            play_label: "Play".into(),
            can_toggle: true,
            can_seek: true,
            elapsed: "0:30".into(),
            duration: "2:00".into(),
            fraction: 0.25,
            badge: Badge::Active,
            badge_text: "Active".into(),
            ..Default::default()
        },
        fields: FieldValues {
            timeline_value: 0.25,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn stations_view() -> ViewState {
    ViewState {
        page: Page::Stations,
        page_id: 1,
        header: HeaderState {
            title: "Stations".into(),
            section: Section::Stations,
            ..Default::default()
        },
        list: SectionState {
            phase: LoadPhase::Ready,
            ..Default::default()
        },
        rows: vec![
            RowState {
                count: "2 shows".into(),
                ..row("Station_radio1", "radio1")
            },
            row("Station_radio2", "radio2"),
        ],
        ..home_view()
    }
}

/// A station's shows, as many as `count`, with the way back to the stations.
fn shows_view(count: usize) -> ViewState {
    ViewState {
        page: Page::Shows,
        page_id: 2,
        header: HeaderState {
            title: "radio1".into(),
            section: Section::Stations,
            can_go_back: true,
            ..Default::default()
        },
        crumbs: vec![CrumbState {
            id: "Crumb_0".into(),
            text: "Stations".into(),
        }],
        rows: (0..count)
            .map(|i| row(&format!("Show_{i}"), &format!("Show {i}")))
            .collect(),
        ..stations_view()
    }
}

/// An episode's page, opened from the home page: begun, with two chapters.
fn episode_view() -> ViewState {
    let chapter = |index: usize, title: &str, time: &str| ChapterState {
        id: format!("EpisodeChapter_{index}").into(),
        label: title.into(),
        title: title.into(),
        time: time.into(),
        ..Default::default()
    };
    ViewState {
        page: Page::Episode,
        page_id: 5,
        header: HeaderState {
            title: "2026-12-20".into(),
            section: Section::Home,
            can_go_back: true,
            ..Default::default()
        },
        crumbs: vec![CrumbState {
            id: "Crumb_0".into(),
            text: "Home".into(),
        }],
        episode: EpisodeState {
            station: "RADIO1".into(),
            show_name: "晨早新聞".into(),
            title: "冬至特輯".into(),
            line: "2026-12-20 · 06:00–07:00".into(),
            play_text: "Resume".into(),
            saved_position: "Saved position 0:30 / 2:00".into(),
            can_mark: true,
            details: SectionState {
                phase: LoadPhase::Ready,
                ..Default::default()
            },
            summaries: SectionState {
                phase: LoadPhase::Ready,
                ..Default::default()
            },
            summary_count: "1".into(),
            ..Default::default()
        },
        episode_chapters: vec![
            chapter(0, "開場", "0:00 - 1:00"),
            chapter(1, "粵曲選段", "1:00 - 2:00"),
        ],
        episode_summaries: vec![SummaryState {
            id: "Summary_1".into(),
            title: "Chapter 01".into(),
            content: "The **news**.".into(),
        }],
        ..home_view()
    }
}

fn uploads_view() -> ViewState {
    let upload = |name: &str, caption: &str, fraction: f32| RowState {
        caption: caption.into(),
        fraction,
        plays: true,
        delete_id: format!("UploadDelete_{name}").into(),
        delete_label: format!("Delete {name}").into(),
        ..row(&format!("Upload_{name}"), name)
    };
    let sending = |number: i32, name: &str, text: &str, failed: bool| SendingState {
        number,
        id: format!("Sending_{number}").into(),
        status_id: format!("SendingStatus_{number}").into(),
        dismiss_id: format!("SendingDismiss_{number}").into(),
        dismiss_label: format!("Take {name} off the list").into(),
        name: name.into(),
        text: text.into(),
        failed,
        fraction: if failed { -1.0 } else { 0.5 },
    };
    let mut view = home_view();
    view.page = Page::Uploads;
    view.page_id = 3;
    view.header = HeaderState {
        title: "Uploads".into(),
        section: Section::Uploads,
        has_uploads: true,
        ..Default::default()
    };
    view.uploads.types = ".m4a, .ogg, .mp3, up to 5 GB each".into();
    view.uploads.truncated = true;
    view.sending = vec![
        sending(4, "c.mp3", "50%", false),
        sending(7, "d.txt", "Not a supported type.", true),
    ];
    view.rows = vec![
        RowState {
            playing_here: true,
            playing_id: "UploadPlayingHere_b.ogg".into(),
            ..upload("b.ogg", "Uploaded 2026-12-28 15:30  ·  1:00 / 2:00", 0.5)
        },
        upload("a.mp3", "Uploaded 2026-12-27 08:00", -1.0),
    ];
    view
}

fn player_view() -> ViewState {
    let chapter = |index: usize, title: &str, current: bool| ChapterState {
        id: format!("PlayerChapter_{index}").into(),
        label: format!("{title}, 1:00").into(),
        title: title.into(),
        time: "1:00".into(),
        current,
        fraction: 0.5,
    };
    ViewState {
        header: HeaderState {
            title: "Now playing".into(),
            section: Section::None,
            can_go_back: true,
            ..Default::default()
        },
        player: PlayerState {
            expanded: true,
            title: "Now playing".into(),
            station: "RADIO1".into(),
            show_name: "晨早新聞".into(),
            episode_title: "冬至特輯".into(),
            episode_line: "2026-12-20 · 06:00–07:00".into(),
            details_text: "Show episode details".into(),
            format: "M4A".into(),
            live: true,
            has_chapters: true,
            chapter_title: "開場".into(),
            chapter_label: "Chapter 1 of 2: 開場".into(),
            can_next: true,
            can_seek: true,
            chapter_minimum: 0.0,
            chapter_maximum: 60.0,
            chapter_end: "1:00".into(),
            show_mark: true,
            can_mark: true,
            ..Default::default()
        },
        player_chapters: vec![chapter(0, "開場", true), chapter(1, "粵曲選段", false)],
        transport: TransportState {
            play_icon: PlayIcon::Pause,
            play_label: "Pause".into(),
            ..home_view().transport
        },
        fields: FieldValues {
            chapter_value: 30.0,
            timeline_value: 0.25,
            ..Default::default()
        },
        ..home_view()
    }
}

#[test]
fn the_window_shows_a_view_and_sends_what_its_controls_and_shortcuts_ask_for() {
    i_slint_backend_testing::init_integration_test_with_system_time();
    let window = AppWindow::new().unwrap();
    let sent: Sent = Rc::default();
    let sending = sent.clone();
    let mut presenter = Presenter::new(&window, move |command| {
        if let Command::Ui {
            action,
            index,
            text,
            value,
        } = command
        {
            sending.borrow_mut().push((action, index, text, value));
        }
    });
    window.show().unwrap();

    let script = async move {
        // ---- Sign-in ----
        presenter.show(login_view());
        settle().await;
        assert_eq!(label(&window, "LoginSubmit"), "Sign in");
        assert!(probe::find(&window, "LoginHost").is_some());
        assert!(probe::find(&window, "LoginServerId").is_none());
        assert_controls_are_named(&window, "login");

        // What is typed is sent, and stays: a view made before the app saw
        // the edit does not put the old text back.
        probe::find(&window, "LoginHost")
            .unwrap()
            .set_accessible_value("http://server");
        assert_eq!(
            take(&sent),
            [(Action::HostEdited, 0, "http://server".to_owned(), 0.0)]
        );
        presenter.show(ViewState {
            login: LoginState {
                busy: false,
                error: "Old news".into(),
                ..login_view().login
            },
            ..login_view()
        });
        assert_eq!(window.global::<Fields>().get_host(), "http://server");
        // One that has seen it is the app's word.
        let mut seen = login_view();
        seen.fields.edits_seen = 1;
        seen.fields.host = "http://server/".to_owned();
        presenter.show(seen);
        assert_eq!(window.global::<Fields>().get_host(), "http://server/");

        // The keyboard is in the host field, which the other mode does not
        // have: the shortcuts still answer once it is gone.
        click(&window, "LoginHost");
        let mut other_mode = login_view();
        other_mode.login.p2p = true;
        presenter.show(other_mode);
        assert!(probe::find(&window, "LoginHost").is_none());
        press_key(&window, "1", &["control"]).unwrap();
        assert_eq!(actions(&sent), [Action::ModeUrl]);
        presenter.show(login_view());

        press_key(&window, "2", &["control"]).unwrap();
        invoke(&window, "LoginSubmit");
        // The mouse: one click is one press, on a button that has not been
        // touched before.
        click(&window, "LoginModeUrl");
        click(&window, "LoginSubmit");
        assert_eq!(
            actions(&sent),
            [
                Action::ModeP2p,
                Action::Login,
                Action::ModeUrl,
                Action::Login
            ]
        );

        // ---- Home ----
        presenter.show(home_view());
        settle().await;
        assert_eq!(label(&window, "PageTitle"), "Home");
        assert!(label(&window, "InProgress_10").contains("晨早新聞"));
        // The sidebar: the parts of the app by name, the one shown marked.
        assert_eq!(label(&window, "SidebarTitle"), "OwnPlayer");
        assert_eq!(label(&window, "AppVersion"), "Version 1.2.3");
        assert_eq!(label(&window, "NavHome"), "Home");
        assert_eq!(label(&window, "NavStations"), "Stations");
        assert_eq!(label(&window, "MenuStatus"), "Status");
        assert_eq!(label(&window, "MenuSignOut"), "Sign out");
        let current = |id: &str| {
            let item = probe::find(&window, id).unwrap();
            item.accessible_checked() == Some(true)
        };
        assert!(current("NavHome") && !current("NavStations"));
        // Home is a root: nothing under it, and nowhere to go back to.
        assert!(probe::find(&window, "Crumb_0").is_none());
        assert!(probe::find(&window, "Station_radio1").is_none());
        // The player bar: what is loaded, and the one set of controls.
        assert_eq!(label(&window, "PlayerTrackName"), "晨早新聞");
        assert_eq!(
            label(&window, "PlayerTrackLine"),
            "2026-12-20 · 06:00–07:00"
        );
        assert_eq!(label(&window, "PlayerElapsed"), "0:30");
        assert_eq!(label(&window, "PlayerDuration"), "2:00");
        assert_eq!(label(&window, "PlayerPlayPause"), "Play");
        assert_eq!(label(&window, "PlayerSessionBadge"), "Active");
        assert_eq!(label(&window, "PlayerOpen"), "Open Now playing");
        assert_controls_are_named(&window, "home");

        invoke(&window, "InProgressRemove_10");
        invoke(&window, "InProgress_10");
        // By mouse: the button that lies on a card, which must not open the
        // card.
        click(&window, "InProgressRemove_10");
        click(&window, "PlayerPlayPause");
        click(&window, "PlayerOpen");
        let got: Vec<_> = take(&sent).into_iter().map(|(a, i, ..)| (a, i)).collect();
        assert_eq!(
            got,
            [
                (Action::RemoveInProgress, 0),
                (Action::OpenInProgress, 0),
                (Action::RemoveInProgress, 0),
                (Action::TogglePlayback, 0),
                (Action::Expand, 0),
            ]
        );
        // The sidebar, by mouse and by its keys.
        click(&window, "NavStations");
        click(&window, "NavHome");
        click(&window, "MenuStatus");
        click(&window, "MenuSignOut");
        press_key(&window, "s", &["control"]).unwrap();
        press_key(&window, "0", &["control"]).unwrap();
        assert_eq!(
            actions(&sent),
            [
                Action::OpenStations,
                Action::Home,
                Action::OpenStatus,
                Action::AskSignOut,
                Action::OpenStations,
                Action::Home,
            ]
        );

        // ---- Stations ----
        presenter.show(stations_view());
        settle().await;
        assert_eq!(label(&window, "PageTitle"), "Stations");
        assert_eq!(label(&window, "Station_radio2"), "radio2");
        assert!(current("NavStations") && !current("NavHome"));
        assert!(probe::find(&window, "InProgress_10").is_none());
        assert_controls_are_named(&window, "stations");
        invoke(&window, "Station_radio2");
        click(&window, "Station_radio1");
        let got: Vec<_> = take(&sent).into_iter().map(|(a, i, ..)| (a, i)).collect();
        assert_eq!(got, [(Action::OpenRow, 1), (Action::OpenRow, 0)]);

        // A row that stays the same stays the element it was.
        let before = probe::find(&window, "Station_radio1").unwrap();
        let mut again = stations_view();
        again.rows[1].count = "3 shows".into();
        presenter.show(again);
        settle().await;
        assert!(before.is_valid());

        // The keyboard: rows, play and skip, status, sign out, refresh.
        press_key(&window, "down", &["control"]).unwrap();
        press_key(&window, "down", &["control"]).unwrap();
        press_key(&window, "return", &["control"]).unwrap();
        press_key(&window, "p", &["control"]).unwrap();
        press_key(&window, "right", &["control"]).unwrap();
        // Nothing to take over while this device plays.
        press_key(&window, "t", &["control"]).unwrap();
        press_key(&window, "i", &["control"]).unwrap();
        press_key(&window, "r", &["control"]).unwrap();
        press_key(&window, "x", &["control", "shift"]).unwrap();
        press_key(&window, "e", &["control"]).unwrap();
        // A root has nowhere to go back to.
        press_key(&window, "b", &["control"]).unwrap();
        click(&window, "NavBack");
        let got: Vec<_> = take(&sent).into_iter().map(|(a, i, ..)| (a, i)).collect();
        assert_eq!(
            got,
            [
                (Action::OpenRow, 1),
                (Action::TogglePlayback, 0),
                (Action::SkipForward, 0),
                (Action::OpenStatus, 0),
                (Action::Refresh, 0),
                (Action::AskSignOut, 0),
                (Action::Expand, 0),
            ]
        );

        // ---- A long list ----
        let in_view = |window: &AppWindow, id: &str| {
            // One that is scrolled out of view may not be found at all.
            let Some(row) = probe::find(window, id) else {
                return false;
            };
            let (top, bottom) = (
                row.absolute_position().y,
                row.absolute_position().y + row.size().height,
            );
            let header = probe::find(window, "PageTitle").unwrap();
            let bar = probe::find(window, "PlayerPlayPause").unwrap();
            top > header.absolute_position().y + header.size().height
                && bottom < bar.absolute_position().y
        };
        let long = shows_view(60);
        presenter.show(long.clone());
        settle().await;
        assert!(in_view(&window, "Show_0"));
        assert!(!in_view(&window, "Show_49"));
        // The top bar: the page's name, and before it the way back.
        assert_eq!(label(&window, "PageTitle"), "radio1");
        assert_eq!(label(&window, "Crumb_0"), "Stations");
        assert!(current("NavStations"));
        let left_of = |id: &str| probe::find(&window, id).unwrap().absolute_position().x;
        assert!(left_of("NavBack") < left_of("Crumb_0"));
        assert!(left_of("Crumb_0") < left_of("PageTitle"));
        click(&window, "Crumb_0");
        click(&window, "NavBack");
        press_key(&window, "left", &["alt"]).unwrap();
        let got: Vec<_> = take(&sent).into_iter().map(|(a, i, ..)| (a, i)).collect();
        assert_eq!(
            got,
            [(Action::OpenCrumb, 0), (Action::Back, 0), (Action::Back, 0)]
        );

        // The page follows the row the keyboard is on, both ways.
        for _ in 0..50 {
            press_key(&window, "down", &["control"]).unwrap();
            settle().await;
        }
        assert!(in_view(&window, "Show_49"));
        assert!(!in_view(&window, "Show_0"));
        let row_49 = |window: &AppWindow| {
            let row = probe::find(window, "Show_49").unwrap();
            row.absolute_position().y
        };
        let scrolled_to = row_49(&window);

        // The next page starts at its top, and back on the list it is where
        // it was, with the player opened over it in between too.
        let mut next = long.clone();
        next.page = Page::Months;
        next.page_id = 3;
        next.rows.truncate(30);
        presenter.show(next.clone());
        settle().await;
        assert!(in_view(&window, "Show_0"));
        presenter.show(long.clone());
        settle().await;
        assert_eq!(row_49(&window), scrolled_to);
        let mut player_open = long.clone();
        player_open.player = player_view().player;
        presenter.show(player_open);
        settle().await;
        presenter.show(long.clone());
        settle().await;
        assert_eq!(row_49(&window), scrolled_to);

        for _ in 0..60 {
            press_key(&window, "down", &["control"]).unwrap();
        }
        settle().await;
        assert!(in_view(&window, "Show_59"));
        for _ in 0..60 {
            press_key(&window, "up", &["control"]).unwrap();
        }
        settle().await;
        assert!(in_view(&window, "Show_0"));
        take(&sent);

        // ---- Uploads ----
        // Without them on the server there is no way there.
        presenter.show(home_view());
        settle().await;
        assert!(probe::find(&window, "NavUploads").is_none());
        press_key(&window, "u", &["control"]).unwrap();
        let mut with_uploads = home_view();
        with_uploads.header.has_uploads = true;
        presenter.show(with_uploads);
        settle().await;
        assert_eq!(label(&window, "NavUploads"), "Uploads");
        click(&window, "NavUploads");
        press_key(&window, "u", &["control"]).unwrap();
        // Only the uploads page chooses files and deletes them.
        press_key(&window, "o", &["control"]).unwrap();
        press_key(&window, "d", &["control", "shift"]).unwrap();
        assert_eq!(actions(&sent), [Action::OpenUploads, Action::OpenUploads]);

        presenter.show(uploads_view());
        settle().await;
        assert_eq!(
            label(&window, "UploadsTypes"),
            ".m4a, .ogg, .mp3, up to 5 GB each"
        );
        assert!(probe::find(&window, "UploadsTruncated").is_some());
        // The one this device plays says so, and only that one.
        assert_eq!(label(&window, "UploadPlayingHere_b.ogg"), "Playing here");
        assert!(probe::find(&window, "UploadPlayingHere_a.mp3").is_none());
        assert_eq!(label(&window, "SendingStatus_4"), "50%");
        assert_eq!(label(&window, "SendingStatus_7"), "Not a supported type.");
        assert_controls_are_named(&window, "uploads");
        // What the page is for is in the top bar, beside Refresh.
        let top = |id: &str| probe::find(&window, id).unwrap().absolute_position().y;
        assert!((top("UploadsChoose") - top("NavRefresh")).abs() < 1.0);
        assert_eq!(label(&window, "UploadsChoose"), "Choose audio files…");
        click(&window, "UploadsChoose");
        click(&window, "SendingDismiss_7");
        // The button on a row does not open the row.
        click(&window, "UploadDelete_a.mp3");
        click(&window, "Upload_b.ogg");
        press_key(&window, "o", &["control"]).unwrap();
        press_key(&window, "down", &["control"]).unwrap();
        press_key(&window, "d", &["control", "shift"]).unwrap();
        press_key(&window, "return", &["control"]).unwrap();
        let got: Vec<_> = take(&sent).into_iter().map(|(a, i, ..)| (a, i)).collect();
        assert_eq!(
            got,
            [
                (Action::ChooseUploads, 0),
                (Action::DismissSending, 7),
                (Action::AskDeleteUpload, 1),
                (Action::OpenRow, 0),
                (Action::ChooseUploads, 0),
                (Action::AskDeleteUpload, 0),
                (Action::OpenRow, 0),
            ]
        );

        // ---- An episode ----
        presenter.show(episode_view());
        settle().await;
        assert_eq!(label(&window, "PageTitle"), "2026-12-20");
        assert!(probe::find(&window, "UploadsChoose").is_none());
        // The header: where it is from, what it is, when it aired.
        let header = |prefix: &str| {
            ["Station", "Name", "Title", "Line"]
                .map(|part| label(&window, &format!("{prefix}{part}")))
        };
        let episode_header = header("Episode");
        assert_eq!(
            episode_header,
            ["RADIO1", "晨早新聞", "冬至特輯", "2026-12-20 · 06:00–07:00"]
        );
        assert!(probe::find(&window, "EpisodePlayingHere").is_none());
        assert!(probe::find(&window, "EpisodeCompleted").is_none());
        // What can be done with it, side by side.
        assert_eq!(label(&window, "EpisodePlay"), "Resume");
        assert_eq!(
            label(&window, "EpisodeSavedPosition"),
            "Saved position 0:30 / 2:00"
        );
        assert!((top("EpisodePlay") - top("EpisodeMarkCompleted")).abs() < 1.0);
        assert!(left_of("EpisodePlay") < left_of("EpisodeMarkCompleted"));
        // Its chapters are read, not pressed: nothing is loaded to seek in.
        let chapter = probe::find(&window, "EpisodeChapter_1").unwrap();
        assert_eq!(chapter.accessible_role(), Some(AccessibleRole::Text));
        assert_eq!(label(&window, "EpisodeChapter_1"), "粵曲選段");
        assert!(probe::find(&window, "Summary_1").is_some());
        assert_controls_are_named(&window, "episode");
        click(&window, "EpisodeChapter_1");
        click(&window, "EpisodePlay");
        click(&window, "EpisodeMarkCompleted");
        press_key(&window, "return", &["control"]).unwrap();
        press_key(&window, "k", &["control"]).unwrap();
        assert_eq!(
            actions(&sent),
            [
                Action::PlayEpisode,
                Action::MarkEpisodeCompleted,
                Action::PlayEpisode,
                Action::MarkEpisodeCompleted,
            ]
        );
        // Played here and listened to: the marks say so, and neither button
        // is offered.
        let mut done = episode_view();
        done.episode.playing_here = true;
        done.episode.format = "M4A".into();
        done.episode.completed = true;
        presenter.show(done);
        settle().await;
        assert_eq!(label(&window, "EpisodePlayingHere"), "Playing here");
        assert_eq!(label(&window, "EpisodeFormat"), "M4A");
        assert_eq!(label(&window, "EpisodeCompleted"), "Completed");
        assert!(probe::find(&window, "EpisodePlay").is_none());
        assert!(probe::find(&window, "EpisodeMarkCompleted").is_none());
        assert!(probe::find(&window, "EpisodeSavedPosition").is_none());

        // ---- A dialog takes the keyboard ----
        let mut asking = home_view();
        asking.dialog = DialogState {
            kind: DialogKind::Message,
            title: "Sign out?".into(),
            message: "The app forgets this server.".into(),
            primary: "Sign out".into(),
            destructive: true,
            close: "Cancel".into(),
            ..Default::default()
        };
        presenter.show(asking);
        settle().await;
        assert_eq!(label(&window, "PrimaryButton"), "Sign out");
        assert_eq!(label(&window, "CloseButton"), "Cancel");
        // The way out first, what the dialog is for last.
        assert!(left_of("CloseButton") < left_of("PrimaryButton"));
        assert!(probe::find(&window, "SecondaryButton").is_none());
        assert_controls_are_named(&window, "dialog");
        press_key(&window, "r", &["control"]).unwrap();
        press_key(&window, "return", &["control"]).unwrap();
        press_key(&window, "escape", &[]).unwrap();
        invoke(&window, "PrimaryButton");
        assert_eq!(
            actions(&sent),
            [
                Action::DialogPrimary,
                Action::DialogClose,
                Action::DialogPrimary
            ]
        );

        // ---- The player bar, with nothing to play ----
        let mut unclaimed = home_view();
        unclaimed.transport = TransportState {
            name: "Nothing loaded".into(),
            line: "Take over to start listening on this device".into(),
            controls: Controls::Claim,
            claim_text: "Take over".into(),
            fraction: -1.0,
            badge: Badge::Inactive,
            badge_text: "Inactive".into(),
            ..Default::default()
        };
        presenter.show(unclaimed);
        settle().await;
        assert_eq!(label(&window, "PlayerTakeOver"), "Take over");
        assert_eq!(label(&window, "PlayerTrackName"), "Nothing loaded");
        assert!(probe::find(&window, "PlayerPlayPause").is_none());
        assert!(probe::find(&window, "PlayerTimelineSlider").is_none());
        assert_controls_are_named(&window, "an empty player bar");
        // There is no page to open, and nothing to play.
        click(&window, "PlayerOpen");
        press_key(&window, "e", &["control"]).unwrap();
        press_key(&window, "p", &["control"]).unwrap();
        press_key(&window, "t", &["control"]).unwrap();
        click(&window, "PlayerTakeOver");
        assert_eq!(actions(&sent), [Action::TakeOver, Action::TakeOver]);

        // However long the name, the timeline keeps its length: beside the
        // buttons it is longer than the track's block.
        let mut long_name = home_view();
        long_name.transport.name = "An interview recorded on the phone ".repeat(8).into();
        presenter.show(long_name);
        for width in [860.0, 900.0, 1280.0, 1920.0] {
            window
                .window()
                .set_size(slint::LogicalSize::new(width, 600.0));
            settle().await;
            let place = |id: &str| {
                let element = probe::find(&window, id).unwrap();
                (element.absolute_position(), element.size())
            };
            let (track, slider) = (place("PlayerOpen"), place("PlayerTimelineSlider"));
            let play = place("PlayerPlayPause");
            assert!(
                slider.1.width > track.1.width && slider.1.width >= 190.0,
                "at {width}: {slider:?} beside {track:?}"
            );
            assert!(slider.0.x >= play.0.x + play.1.width);
            let badge = place("PlayerSessionBadge");
            assert!(badge.0.x + badge.1.width <= width);
        }

        // Every page takes the width of a large window.
        let sidebar = 220.0;
        for (view, id) in [
            (stations_view(), "Station_radio1"),
            (shows_view(1), "Show_0"),
            (uploads_view(), "UploadsTypes"),
            (episode_view(), "EpisodeChapter_0"),
            (player_view(), "PlayerChapter_0"),
        ] {
            presenter.show(view);
            settle().await;
            let element = probe::find(&window, id).unwrap_or_else(|| panic!("no {id}"));
            let (left, width) = (element.absolute_position().x, element.size().width);
            assert!(
                left <= sidebar + 24.0 && left + width >= 1920.0 - 40.0,
                "{id} is from {left}, {width} wide"
            );
        }

        // An opened summary's text keeps to a width that reads well, and
        // narrows nothing else.
        let mut read = episode_view();
        read.episode.summaries.phase = LoadPhase::Ready;
        presenter.show(read);
        settle().await;
        invoke(&window, "Summary_1");
        settle().await;
        let width = |id: &str| probe::find(&window, id).unwrap().size().width;
        assert!(width("Text_Summary_1") <= 760.0);
        assert!(width("Summary_1") >= 1920.0 - sidebar - 60.0);
        assert!(width("EpisodeChapter_0") >= 1920.0 - sidebar - 60.0);

        // A window too narrow for the timeline beside the buttons has it
        // under them, with its clocks: the position is still read and set.
        presenter.show(home_view());
        window
            .window()
            .set_size(slint::LogicalSize::new(480.0, 600.0));
        settle().await;
        assert_eq!(label(&window, "PlayerPlayPause"), "Play");
        assert_eq!(label(&window, "PlayerBack15"), "Back 15 seconds");
        let edges = |id: &str| {
            let element = probe::find(&window, id).unwrap();
            let (corner, size) = (element.absolute_position(), element.size());
            (
                corner.x,
                corner.y,
                corner.x + size.width,
                corner.y + size.height,
            )
        };
        let (play, slider) = (edges("PlayerPlayPause"), edges("PlayerTimelineSlider"));
        assert!(slider.1 >= play.3, "the timeline is under the buttons");
        assert!(slider.0 >= 0.0 && slider.2 <= 480.0 && slider.3 <= 600.0);
        assert!(edges("PlayerElapsed").2 <= slider.0 && edges("PlayerDuration").0 >= slider.2);
        // And the sidebar its entries, as icons that still say what they are.
        assert!(probe::find(&window, "SidebarTitle").is_none());
        assert!(probe::find(&window, "AppVersion").is_none());
        assert_eq!(label(&window, "NavStations"), "Stations");
        assert_eq!(label(&window, "MenuSignOut"), "Sign out");
        assert_controls_are_named(&window, "a narrow window");
        // A way back too long for the top bar gives way to the page's name:
        // the crumbs are cut short, and in a narrow window only the last is
        // left; the name and Refresh stay whole.
        let mut deep = shows_view(1);
        deep.header.title = "2026-12-20".into();
        deep.crumbs = [
            "Stations",
            "radio1",
            "晨早新聞與時事評論節目",
            "December 2026",
        ]
        .iter()
        .enumerate()
        .map(|(index, text)| CrumbState {
            id: format!("Crumb_{index}").into(),
            text: (*text).into(),
        })
        .collect();
        let edges = |id: &str| {
            let element = probe::find(&window, id).unwrap();
            let left = element.absolute_position().x;
            (left, left + element.size().width)
        };
        window
            .window()
            .set_size(slint::LogicalSize::new(1400.0, 600.0));
        presenter.show(deep);
        settle().await;
        let roomy = edges("PageTitle");
        let crumb = edges("Crumb_2");
        let width = |(left, right): (f32, f32)| right - left;
        for size in [800.0, 480.0] {
            window
                .window()
                .set_size(slint::LogicalSize::new(size, 600.0));
            settle().await;
            let (title, refresh) = (edges("PageTitle"), edges("NavRefresh"));
            assert_eq!(width(title), width(roomy), "at {size}");
            assert!(title.1 <= refresh.0 && refresh.1 <= size, "at {size}");
            assert!(edges("Crumb_3").1 <= title.0, "at {size}");
            if size > 480.0 {
                assert!(width(edges("Crumb_2")) < width(crumb));
            } else {
                assert!(probe::find(&window, "Crumb_2").is_none());
                assert_eq!(label(&window, "Crumb_3"), "December 2026");
            }
        }
        click(&window, "Crumb_3");
        let got: Vec<_> = take(&sent).into_iter().map(|(a, i, ..)| (a, i)).collect();
        assert_eq!(got, [(Action::OpenCrumb, 3)]);
        presenter.show(home_view());
        window
            .window()
            .set_size(slint::LogicalSize::new(900.0, 820.0));
        settle().await;

        // ---- Now playing: a page between the top bar and the player bar ----
        presenter.show(player_view());
        settle().await;
        assert_eq!(label(&window, "PageTitle"), "Now playing");
        assert_eq!(label(&window, "PlayerOpen"), "Close Now playing");
        assert_eq!(label(&window, "PlayerPlayPause"), "Pause");
        // The track's header is the episode's page's: the same parts, saying
        // the same.
        assert_eq!(header("Player"), episode_header);
        assert_eq!(label(&window, "PlayerFormat"), "M4A");
        assert!(probe::find(&window, "PlayerPlayingHere").is_none());
        // What can be done with it, side by side, as on the episode's page.
        assert!((top("PlayerMarkCompleted") - top("PlayerEpisodeDetails")).abs() < 1.0);
        // Its chapters are buttons here: they seek in what is loaded.
        let chapter = probe::find(&window, "PlayerChapter_1").unwrap();
        assert_eq!(chapter.accessible_role(), Some(AccessibleRole::Button));
        // The browse page is gone from under it; the sidebar, which marks no
        // part of the app now, the top bar and the player bar stay.
        assert!(probe::find(&window, "InProgress_10").is_none());
        assert!(probe::find(&window, "MenuStatus").is_some());
        assert!(!current("NavHome") && !current("NavStations"));
        assert!(probe::find(&window, "PlayerTimelineSlider").is_some());
        assert_eq!(
            label(&window, "PlayerEpisodeDetails"),
            "Show episode details"
        );
        assert_eq!(label(&window, "PlayerChapterTitle"), "Chapter 1 of 2: 開場");
        assert_eq!(label(&window, "PlayerChapterElapsed"), "0:30");
        assert_controls_are_named(&window, "now playing");
        // Back, in the top bar, leaves it; so does the bar's own block.
        click(&window, "NavBack");
        click(&window, "PlayerOpen");
        assert_eq!(actions(&sent), [Action::Back, Action::Collapse]);

        // Letting the scrubber go sends where; while it is held the app's
        // position does not move it.
        probe::find(&window, "PlayerChapterSlider")
            .unwrap()
            .set_accessible_value("45");
        let got = take(&sent);
        assert_eq!(got.last().unwrap().0, Action::ScrubCommit);
        assert_eq!(got.last().unwrap().3, 45.0);
        assert!(!window.global::<Fields>().get_scrubbing_chapter());

        // Held while another device takes over: the slider that comes back
        // shows the app's position again.
        let fields = window.global::<Fields>();
        fields.set_scrubbing_chapter(true);
        fields.set_chapter_value(55.0);
        let mut displaced = player_view();
        displaced.player.live = false;
        presenter.show(displaced);
        settle().await;
        presenter.show(player_view());
        settle().await;
        assert_eq!(label(&window, "PlayerChapterElapsed"), "0:30");

        invoke(&window, "PlayerChapter_1");
        press_key(&window, "]", &["control"]).unwrap();
        press_key(&window, "right", &["control"]).unwrap();
        press_key(&window, "left", &["control"]).unwrap();
        press_key(&window, "p", &["control"]).unwrap();
        press_key(&window, "k", &["control"]).unwrap();
        // The rows of the page under it are out of reach; the top bar is not.
        press_key(&window, "down", &["control"]).unwrap();
        press_key(&window, "return", &["control"]).unwrap();
        press_key(&window, "r", &["control"]).unwrap();
        press_key(&window, "b", &["control"]).unwrap();
        press_key(&window, "escape", &[]).unwrap();
        let got: Vec<_> = take(&sent).into_iter().map(|(a, i, ..)| (a, i)).collect();
        assert_eq!(
            got,
            [
                (Action::SeekChapter, 1),
                (Action::NextChapter, 0),
                (Action::SkipForward, 0),
                (Action::SkipBack, 0),
                (Action::TogglePlayback, 0),
                (Action::MarkCompleted, 0),
                (Action::Refresh, 0),
                (Action::Back, 0),
                (Action::Collapse, 0),
            ]
        );

        // The whole timeline is the bar's, on every page.
        presenter.show(home_view());
        settle().await;
        assert_eq!(label(&window, "PlayerElapsed"), "0:30");
        probe::find(&window, "PlayerTimelineSlider")
            .unwrap()
            .set_accessible_value("0.5");
        let got = take(&sent);
        assert_eq!(got.last().unwrap().0, Action::SeekProgress);
        assert_eq!(got.last().unwrap().3, 0.5);

        slint::quit_event_loop().unwrap();
    };
    slint::spawn_local(script).unwrap();
    slint::run_event_loop_until_quit().unwrap();
}
