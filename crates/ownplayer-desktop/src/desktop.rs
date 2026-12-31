//! The app: its window on the main thread, and everything else (sign-in,
//! playback, the browse pages' state) on one thread of its own.

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use anyhow::Context;
use ownplayer_desktop_audio::media_controls::SystemMediaControls;
use ownplayer_desktop_audio::player::{DevicePlayer, OutputTarget};
use ownplayer_desktop_base::changes::Changes;
use ownplayer_desktop_base::now_playing::{NowPlayingSink, NowPlayingUpdate};
use ownplayer_desktop_client::api::http_client;
use ownplayer_desktop_client::auth::{Auth, AuthTimings, keys};
use ownplayer_desktop_client::downloader::AudioDownloader;
use ownplayer_desktop_client::p2p::P2pCore;
use ownplayer_desktop_client::playback::Playback;
use ownplayer_desktop_client::settings::{JsonFileSettings, LaunchSettings, SettingsStore};
use ownplayer_desktop_client::stores::{PendingProgressStore, SnapshotStore};
#[cfg(windows)]
use ownplayer_desktop_window::AppTray;
use ownplayer_desktop_window::command::Command;
use ownplayer_desktop_window::view::ViewState;
use ownplayer_desktop_window::{Action, AppWindow, Presenter};
use slint::ComponentHandle;
use tokio::sync::mpsc;
use tokio::task::LocalSet;
use tokio_util::sync::CancellationToken;

use crate::VERSION;
use crate::instance::{
    ActivationServer, LockError, acquire_instance_lock, activate_running_instance,
};
use crate::logging;
use crate::model::library::REFRESH_INTERVAL;
use crate::model::uploads::EXTENSIONS;
use crate::model::{Model, Shell};
use crate::paths::{APP_NAME, AppPaths};
use crate::secrets::{KeychainProtector, init_keychain};

/// The variable that names a file to play into instead of the sound device
/// ([`OutputTarget::File`]): for a test on a machine without one.
pub const AUDIO_OUT_ENV: &str = "OWNPLAYER_AUDIO_OUT";

/// How often the position is saved to the server while playing.
const PROGRESS_SAVE_INTERVAL: Duration = Duration::from_secs(5);
/// How long an API request may take.
const API_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the window's closing waits for the sessions to end.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a second launch tries to reach the first.
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
/// How long between looks for the window's native handle, and how many.
const MEDIA_CONTROLS_WAIT: Duration = Duration::from_millis(100);
const MEDIA_CONTROLS_TRIES: u32 = 50;

thread_local! {
    /// What the app's thread writes to, on the window's thread.
    static WINDOW_SIDE: RefCell<Option<WindowSide>> = const { RefCell::new(None) };
}

struct WindowSide {
    presenter: Presenter,
    media: MediaSide,
    /// The dialog to choose files is open.
    choosing: bool,
    #[cfg(windows)]
    tray: Option<AppTray>,
}

/// What the app's thread asks of the window's thread besides showing things.
struct WindowShell {
    window: slint::Weak<AppWindow>,
    commands: mpsc::UnboundedSender<Command>,
}

impl Shell for WindowShell {
    fn choose_audio_files(&self) {
        let commands = self.commands.clone();
        let _ = self
            .window
            .upgrade_in_event_loop(move |window| choose_audio_files(&window, commands));
    }

    fn quit(&self) {
        let _ = self
            .window
            .upgrade_in_event_loop(|window| leave_event_loop(&window));
    }
}

/// End the app, unless that would stop something the user is asked about: then
/// ask first.
fn request_quit(window: &AppWindow, commands: &mpsc::UnboundedSender<Command>) {
    let confirm = WINDOW_SIDE.with_borrow(|side| {
        side.as_ref()
            .is_some_and(|side| side.presenter.confirm_close())
    });
    if confirm {
        // The question is in the window, which may be minimized or closed.
        bring_forward(window);
        let _ = commands.send(Command::ui(Action::AskQuit));
    } else {
        leave_event_loop(window);
    }
}

/// The app ends after this: see the end of [`run`]. What is on screen does not
/// wait for that.
fn leave_event_loop(window: &AppWindow) {
    let _ = window.hide();
    #[cfg(windows)]
    WINDOW_SIDE.with_borrow_mut(|side| side.as_mut().and_then(|side| side.tray.take()));
    let _ = slint::quit_event_loop();
}

/// Show the window, also when it was minimized or closed.
fn bring_forward(window: &AppWindow) {
    window.window().set_minimized(false);
    let _ = window.show();
    #[cfg(target_os = "macos")]
    crate::macos::after_showing(window);
    #[cfg(windows)]
    if let Some(handle) = native_window(window) {
        crate::windows::to_front(handle);
    }
}

/// Open the system's dialog for audio files, unless it is open.
fn choose_audio_files(window: &AppWindow, commands: mpsc::UnboundedSender<Command>) {
    let set_choosing = |choosing| {
        WINDOW_SIDE.with_borrow_mut(|side| {
            side.as_mut()
                .map(|side| std::mem::replace(&mut side.choosing, choosing))
        })
    };
    if set_choosing(true) != Some(false) {
        return;
    }
    // In capitals too: the dialogs of Linux tell them apart.
    let capitals = EXTENSIONS.map(str::to_uppercase);
    let extensions: Vec<&str> = EXTENSIONS
        .into_iter()
        .chain(capitals.iter().map(String::as_str))
        .collect();
    let dialog = rfd::AsyncFileDialog::new()
        .set_title("Choose audio files")
        .add_filter("Audio", &extensions)
        .set_parent(&window.window().window_handle());
    let opened = slint::spawn_local(async move {
        let files = dialog.pick_files().await.unwrap_or_default();
        set_choosing(false);
        let paths: Vec<_> = files.iter().map(|file| file.path().to_owned()).collect();
        if !paths.is_empty() {
            let _ = commands.send(Command::Upload(paths));
        }
    });
    if let Err(error) = opened {
        log::error!("Cannot open the dialog for files: {error}");
        set_choosing(false);
    }
}

/// The system's media controls, which wait for the window: see
/// `attach_media_controls`.
enum MediaSide {
    /// Not there yet: what the player said meanwhile, to show once they are.
    Waiting(Vec<NowPlayingUpdate>),
    Ready(SystemMediaControls),
    /// The system has none for the app, which plays the same without.
    Unavailable,
}

impl MediaSide {
    fn apply(&mut self, update: NowPlayingUpdate) {
        match self {
            Self::Waiting(missed) => missed.push(update),
            Self::Ready(controls) => controls.apply(update),
            Self::Unavailable => {}
        }
    }
}

/// Run on the window's thread with what it keeps there.
fn on_window_thread(work: impl FnOnce(&mut WindowSide) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        WINDOW_SIDE.with_borrow_mut(|side| {
            if let Some(side) = side {
                work(side);
            }
        });
    });
}

/// Run the app until it is quit (see [`handle_closing`]).
/// `arguments` are the launch arguments after the program's name.
pub fn run(arguments: Vec<String>) -> anyhow::Result<()> {
    let paths = AppPaths::from_environment()?;
    logging::init(&paths.logs());
    let lock = match acquire_instance_lock(&paths) {
        Err(LockError::AlreadyRunning) => {
            // The app is running: bring its window forward and leave.
            #[cfg(windows)]
            crate::windows::give_foreground_away();
            if activate_running_instance(&paths, ACTIVATION_TIMEOUT) {
                return Ok(());
            }
            // Without an answer it may have been ending.
            acquire_instance_lock(&paths)
        }
        lock => lock,
    };
    let lock = match lock {
        Ok(lock) => lock,
        Err(LockError::AlreadyRunning) => {
            log::warn!("OwnPlayer is running but did not answer");
            return Ok(());
        }
        Err(error) => return Err(error).context("cannot tell whether OwnPlayer is running"),
    };
    log::info!(
        "OwnPlayer {VERSION} starting, data in {}",
        paths.root().display()
    );
    if let Err(error) = init_keychain() {
        // Without it the sign-in is not kept from one run to the next.
        log::error!("{error:#}");
    }

    let window = AppWindow::new().context("cannot open the window")?;
    let (commands, receiver) = mpsc::unbounded_channel();
    let ui_commands = commands.clone();
    let presenter = Presenter::new(&window, move |command| {
        let _ = ui_commands.send(command);
    });
    // The name of linux/ownplayer.desktop, by which a Linux desktop gives the
    // window its name and icon. Nothing elsewhere.
    slint::set_xdg_app_id(APP_NAME).context("cannot name the window's application")?;
    window.show().context("cannot show the window")?;
    #[cfg(feature = "test-driver")]
    if let Err(error) = crate::test_driver::start(&window, commands.clone()) {
        log::error!("{error:#}");
    }
    WINDOW_SIDE.set(Some(WindowSide {
        presenter,
        media: MediaSide::Waiting(Vec::new()),
        choosing: false,
        #[cfg(windows)]
        tray: None,
    }));
    handle_closing(&window, &commands);
    let shell = WindowShell {
        window: window.as_weak(),
        commands: commands.clone(),
    };
    attach_media_controls(window.as_weak(), commands.clone(), MEDIA_CONTROLS_TRIES);

    let weak = window.as_weak();
    let activation = ActivationServer::start(&paths, &lock, move || {
        log::info!("A second launch asks for the window");
        let _ = weak.upgrade_in_event_loop(|window| bring_forward(&window));
    })
    .inspect_err(|error| log::warn!("A second launch will not find this one: {error}"));

    let stop = CancellationToken::new();
    let (stopped, has_stopped) = std_mpsc::channel();
    let core_stop = stop.clone();
    let core = std::thread::Builder::new()
        .name("core".to_owned())
        .spawn(move || {
            if let Err(error) = run_core(&paths, &arguments, shell, receiver, &core_stop) {
                log::error!("The app's thread ended: {error:#}");
            }
            let _ = stopped.send(());
        })
        .context("cannot start the app's thread")?;

    // Not `run_event_loop`, which ends when the window is closed.
    let result = slint::run_event_loop_until_quit().context("the window's event loop failed");
    stop.cancel();
    // There is no window left to show: a launch from now on waits for the lock.
    drop(activation);
    // The sessions get a moment to end; the process does not wait for a
    // network that is gone.
    if has_stopped.recv_timeout(SHUTDOWN_TIMEOUT).is_ok() {
        let _ = core.join();
    }
    WINDOW_SIDE.set(None);
    log::info!("OwnPlayer stopped");
    log::logger().flush();
    drop(lock);
    result
}

/// Closing the window quits the app.
#[cfg(not(any(target_os = "macos", windows)))]
fn handle_closing(window: &AppWindow, commands: &mpsc::UnboundedSender<Command>) {
    let (weak, commands) = (window.as_weak(), commands.clone());
    window.window().on_close_requested(move || {
        if let Some(window) = weak.upgrade() {
            request_quit(&window, &commands);
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
}

/// Closing the window only puts it away, and the app plays on. The system's own
/// place for running apps brings it back or quits: the Dock on a Mac, the
/// notification area on Windows. Without an icon there, closing quits.
#[cfg(any(target_os = "macos", windows))]
fn handle_closing(window: &AppWindow, commands: &mpsc::UnboundedSender<Command>) {
    #[cfg(windows)]
    {
        let (weak, commands) = (window.as_weak(), commands.clone());
        window.window().on_close_requested(move || {
            let has_tray = WINDOW_SIDE
                .with_borrow(|side| side.as_ref().is_some_and(|side| side.tray.is_some()));
            if has_tray {
                return slint::CloseRequestResponse::HideWindow;
            }
            if let Some(window) = weak.upgrade() {
                request_quit(&window, &commands);
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }
    #[cfg(target_os = "macos")]
    crate::macos::put_away_on_close(window);
    let commands = commands.clone();
    let (quitting, opening) = (window.as_weak(), window.as_weak());
    // Both in the event loop, not in the middle of the system's own call.
    let quit = move || {
        let commands = commands.clone();
        let _ = quitting.upgrade_in_event_loop(move |window| request_quit(&window, &commands));
    };
    let open = move || {
        let _ = opening.upgrade_in_event_loop(|window| bring_forward(&window));
    };
    #[cfg(target_os = "macos")]
    if let Err(error) = crate::macos::handle_app_requests(quit, open) {
        log::error!("The app does not hear Cmd+Q or its Dock icon: {error:#}");
    }
    #[cfg(windows)]
    match AppTray::new() {
        Ok(tray) => {
            tray.on_quit(quit);
            tray.on_open(open);
            WINDOW_SIDE.with_borrow_mut(|side| {
                if let Some(side) = side {
                    side.tray = Some(tray);
                }
            });
        }
        Err(error) => log::error!("No icon in the notification area: {error}"),
    }
}

/// What Cmd+Q does on a Mac, and Quit in the tray's menu on Windows.
#[cfg(feature = "test-driver")]
pub fn press_quit() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    crate::macos::press_quit();
    #[cfg(windows)]
    WINDOW_SIDE.with_borrow(|side| {
        let tray = side.as_ref().and_then(|side| side.tray.as_ref());
        tray.context("no tray icon").map(AppTray::invoke_quit)
    })?;
    #[cfg(not(any(target_os = "macos", windows)))]
    anyhow::bail!("only the close button quits here");
    #[cfg(any(target_os = "macos", windows))]
    Ok(())
}

/// Bring up the system's media controls once the window has its native
/// handle. Windows ties them to it, and the window has none before the event
/// loop runs, so this waits for it there, a few times over.
fn attach_media_controls(
    window: slint::Weak<AppWindow>,
    commands: mpsc::UnboundedSender<Command>,
    tries_left: u32,
) {
    slint::Timer::single_shot(MEDIA_CONTROLS_WAIT, move || {
        let Some(app) = window.upgrade() else {
            return;
        };
        let handle = native_window(&app);
        #[cfg(windows)]
        if let Some(handle) = handle
            && let Err(error) = crate::windows::end_with_session(handle)
        {
            log::warn!("{error:#}");
        }
        let media = if cfg!(windows) && handle.is_none() {
            if tries_left > 0 {
                return attach_media_controls(window, commands, tries_left - 1);
            }
            log::warn!("The window has no native handle: no media keys");
            None
        } else {
            SystemMediaControls::new(handle, move |command| {
                let _ = commands.send(Command::Remote(command));
            })
            .inspect_err(|error| log::warn!("{error:#}"))
            .ok()
        };
        WINDOW_SIDE.with_borrow_mut(|side| {
            let Some(side) = side else {
                return;
            };
            let waiting = std::mem::replace(&mut side.media, MediaSide::Unavailable);
            if let Some(mut controls) = media {
                if let MediaSide::Waiting(missed) = waiting {
                    missed.into_iter().for_each(|update| controls.apply(update));
                }
                side.media = MediaSide::Ready(controls);
            }
        });
    });
}

/// The window's native handle, on Windows, where the media controls and what is
/// in `windows.rs` need it.
fn native_window(window: &AppWindow) -> Option<*mut c_void> {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = window.window().window_handle();
        match handle.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as *mut c_void),
            _ => None,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        None
    }
}

/// The app's own thread: everything but the window.
fn run_core(
    paths: &AppPaths,
    arguments: &[String],
    shell: WindowShell,
    mut commands: mpsc::UnboundedReceiver<Command>,
    stop: &CancellationToken,
) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the runtime")?;
    let api_http = http_client()
        .timeout(API_TIMEOUT)
        .build()
        .context("cannot make the HTTP client")?;
    // An episode takes as long as it takes, but a connection that has gone
    // silent is given up.
    let download_http = http_client()
        .read_timeout(API_TIMEOUT)
        .build()
        .context("cannot make the HTTP client")?;
    let output = match std::env::var_os(AUDIO_OUT_ENV).filter(|path| !path.is_empty()) {
        Some(path) => OutputTarget::File(path.into()),
        None => OutputTarget::Device,
    };

    LocalSet::new().block_on(&runtime, async move {
        let changes = Changes::new();
        let settings: Rc<dyn SettingsStore> = Rc::new(LaunchSettings::new(
            Rc::new(JsonFileSettings::new(
                paths.settings(),
                Some(Box::new(KeychainProtector::new())),
                keys::SECRETS,
            )),
            arguments,
        ));
        let auth = Auth::new(
            settings.clone(),
            api_http,
            Rc::new(P2pCore::new()),
            AuthTimings::default(),
            changes.clone(),
        );
        let player = DevicePlayer::new(
            output,
            Rc::new(NowPlayingSink(|update: NowPlayingUpdate| {
                on_window_thread(move |side| side.media.apply(update));
            })),
            changes.clone(),
        );
        let playback = Playback::new(
            auth.clone(),
            player.clone(),
            AudioDownloader::new(download_http, paths.audio_cache()),
            SnapshotStore::new(paths.playback_snapshot()),
            PendingProgressStore::new(paths.pending_progress()),
            settings,
            PROGRESS_SAVE_INTERVAL,
            changes.clone(),
        );
        let model = Model::new(
            auth,
            playback,
            player,
            Rc::new(shell),
            changes.clone(),
            REFRESH_INTERVAL,
        );

        let mut changed = changes.subscribe();
        let mut shown: Option<ViewState> = None;
        loop {
            model.sync();
            let view = model.view();
            if shown.as_ref() != Some(&view) {
                shown = Some(view.clone());
                on_window_thread(move |side| side.presenter.show(view));
            }
            tokio::select! {
                () = stop.cancelled() => break,
                command = commands.recv() => match command {
                    Some(command) => model.handle(command),
                    None => break,
                },
                _ = changed.changed() => {}
            }
        }
        model.shutdown().await;
    });
    Ok(())
}
