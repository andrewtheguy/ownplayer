//! What the player tells the system's media controls (the media keys and the
//! media overlay), which episode and whether it plays, and what they ask of
//! it. The controls themselves belong to the window's thread
//! (`media_controls` of the audio crate); the player, on the core thread,
//! only says what to show.

use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NowPlayingState {
    Playing,
    Paused,
    /// Nothing is loaded, or what is cannot be played.
    Stopped,
}

/// One thing to show; they are applied in the order they are made.
#[derive(Clone, Debug, PartialEq)]
pub enum NowPlayingUpdate {
    Episode {
        title: String,
        artist: String,
        duration: Duration,
    },
    State(NowPlayingState, Duration),
    /// No episode any more.
    Clear,
    /// Whether the controls offer Play.
    PlayEnabled(bool),
}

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

pub trait NowPlaying {
    fn update(&self, update: NowPlayingUpdate);

    fn set_episode(&self, title: &str, artist: &str, duration: Duration) {
        self.update(NowPlayingUpdate::Episode {
            title: title.to_owned(),
            artist: artist.to_owned(),
            duration,
        });
    }

    fn set_state(&self, state: NowPlayingState, position: Duration) {
        self.update(NowPlayingUpdate::State(state, position));
    }

    fn clear(&self) {
        self.update(NowPlayingUpdate::Clear);
    }

    fn set_play_enabled(&self, enabled: bool) {
        self.update(NowPlayingUpdate::PlayEnabled(enabled));
    }
}

/// Media controls that show nothing: for tests, and for a system that has
/// none.
pub struct NoNowPlaying;

impl NowPlaying for NoNowPlaying {
    fn update(&self, _update: NowPlayingUpdate) {}
}

/// Passes every update to a function, which takes it to where the controls
/// live.
pub struct NowPlayingSink<F: Fn(NowPlayingUpdate)>(pub F);

impl<F: Fn(NowPlayingUpdate)> NowPlaying for NowPlayingSink<F> {
    fn update(&self, update: NowPlayingUpdate) {
        (self.0)(update);
    }
}
