//! The system's media controls: the media keys and the media overlay on
//! Windows, Now Playing on macOS, MPRIS on Linux. Made and used on the
//! window's thread; what the user asks for there is handed on as a
//! [`RemoteCommand`].

use std::ffi::c_void;
use std::time::Duration;

use anyhow::{anyhow, bail};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

use crate::now_playing::{NowPlayingState, NowPlayingUpdate};

/// How far the controls' next and previous buttons move the playhead, as the
/// player's own skip buttons do.
pub const SKIP_FORWARD: Duration = Duration::from_secs(30);
pub const SKIP_BACK: Duration = Duration::from_secs(15);

/// What the system's media controls ask of the player.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RemoteCommand {
    Play,
    Pause,
    Toggle,
    /// Move the playhead by this many seconds.
    Skip(f64),
    /// Move the playhead to this position.
    Seek(Duration),
}

impl RemoteCommand {
    fn from_event(event: MediaControlEvent) -> Option<Self> {
        let signed = |direction, amount: Duration| match direction {
            SeekDirection::Forward => amount.as_secs_f64(),
            SeekDirection::Backward => -amount.as_secs_f64(),
        };
        Some(match event {
            MediaControlEvent::Play => Self::Play,
            MediaControlEvent::Pause | MediaControlEvent::Stop => Self::Pause,
            MediaControlEvent::Toggle => Self::Toggle,
            MediaControlEvent::Next => Self::Skip(SKIP_FORWARD.as_secs_f64()),
            MediaControlEvent::Previous => Self::Skip(-SKIP_BACK.as_secs_f64()),
            MediaControlEvent::Seek(SeekDirection::Forward) => {
                Self::Skip(SKIP_FORWARD.as_secs_f64())
            }
            MediaControlEvent::Seek(SeekDirection::Backward) => {
                Self::Skip(-SKIP_BACK.as_secs_f64())
            }
            MediaControlEvent::SeekBy(direction, amount) => Self::Skip(signed(direction, amount)),
            MediaControlEvent::SetPosition(MediaPosition(position)) => Self::Seek(position),
            _ => return None,
        })
    }
}

pub struct SystemMediaControls {
    controls: MediaControls,
    /// The episode shown, kept because the controls take it whole each time.
    episode: Option<(String, String, Duration)>,
}

impl SystemMediaControls {
    /// `window` is the window's native handle, which Windows ties its media
    /// controls to; the other systems take none. `on_command` is called on a
    /// thread of the system's.
    pub fn new(
        window: Option<*mut c_void>,
        on_command: impl Fn(RemoteCommand) + Send + 'static,
    ) -> anyhow::Result<Self> {
        // The library panics without one.
        if cfg!(windows) && window.is_none() {
            bail!("the system's media controls need the window's native handle");
        }
        let mut controls = MediaControls::new(PlatformConfig {
            display_name: "s3player",
            dbus_name: "s3player",
            hwnd: window,
        })
        .map_err(|error| anyhow!("cannot use the system's media controls: {error:?}"))?;
        controls
            .attach(move |event| {
                if let Some(command) = RemoteCommand::from_event(event) {
                    on_command(command);
                }
            })
            .map_err(|error| anyhow!("cannot listen to the system's media controls: {error:?}"))?;
        Ok(Self {
            controls,
            episode: None,
        })
    }

    /// Show what the player says. A system that refuses is left as it is: the
    /// app plays the same without its media controls.
    pub fn apply(&mut self, update: NowPlayingUpdate) {
        match update {
            NowPlayingUpdate::Episode {
                title,
                artist,
                duration,
            } => {
                self.episode = Some((title, artist, duration));
                self.show_episode();
            }
            NowPlayingUpdate::State(state, position) => {
                let progress = Some(MediaPosition(position));
                let _ = self.controls.set_playback(match state {
                    NowPlayingState::Playing => MediaPlayback::Playing { progress },
                    NowPlayingState::Paused => MediaPlayback::Paused { progress },
                    NowPlayingState::Stopped => MediaPlayback::Stopped,
                });
            }
            NowPlayingUpdate::Clear => {
                self.episode = None;
                let _ = self.controls.set_metadata(MediaMetadata::default());
                let _ = self.controls.set_playback(MediaPlayback::Stopped);
            }
            // None of the three systems lets one command be switched off
            // through this library. A Play that arrives while it is off is
            // turned down by the player's owner, as the app's own button is.
            NowPlayingUpdate::PlayEnabled(_) => {}
        }
    }

    fn show_episode(&mut self) {
        let Some((title, artist, duration)) = &self.episode else {
            return;
        };
        let _ = self.controls.set_metadata(MediaMetadata {
            title: Some(title),
            artist: Some(artist),
            duration: Some(*duration),
            ..MediaMetadata::default()
        });
    }
}
