//! The audio player the playback controller drives: one local file at a time.

use std::path::Path;
use std::rc::Rc;

/// What a player tells its listener, on the core thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerEvent {
    /// [`AudioPlayer::is_playing`] changed.
    PlayingChanged,
    /// [`AudioPlayer::has_finished_playback`] changed.
    FinishedChanged,
    /// [`AudioPlayer::playback_unsupported`] changed.
    UnsupportedChanged,
    /// Playback has paused, or did not start, because there is no sound device
    /// to play on. The file is fine, and Play tries again.
    OutputUnavailable,
    /// The system's media controls (media keys, the media overlay) ask for
    /// audio to start. The player does not start it itself: whether it may is
    /// for the listener to decide, which asks the server first whether this
    /// app still holds the player session, and then calls
    /// [`AudioPlayer::toggle_playback`].
    StartRequested,
    /// A Pause from the system's media controls found nothing playing. A
    /// start asked for with [`PlayerEvent::StartRequested`] may still be
    /// waiting for its answer, and the Pause is meant for it.
    PauseWhilePaused,
}

pub type PlayerListener = Rc<dyn Fn(PlayerEvent)>;

pub trait AudioPlayer {
    fn is_playing(&self) -> bool;
    fn elapsed_seconds(&self) -> f64;
    fn duration_seconds(&self) -> f64;

    /// Playback ran to the end of the file.
    fn has_finished_playback(&self) -> bool;

    /// The file cannot be played: it failed to open, or reports no duration.
    fn playback_unsupported(&self) -> bool;

    /// Why it cannot, for the user, where there is more to say than that.
    fn unsupported_reason(&self) -> Option<String>;

    /// A file has been handed over since the last [`Self::stop`].
    fn has_loaded_audio(&self) -> bool;

    /// Who hears the player's events. They are raised from inside the call
    /// that causes them, or from the player's own task when the audio does.
    fn set_listener(&self, listener: Option<PlayerListener>);

    /// Load a file, paused, with the playhead at `resume_at_seconds`.
    fn prepare(&self, path: &Path, resume_at_seconds: f64, title: &str, artist: &str);

    fn toggle_playback(&self);

    /// Unload the file.
    fn stop(&self);

    /// Seek to a fraction, 0 to 1, of the duration.
    fn seek_to_progress(&self, progress: f64);
    fn seek_to_seconds(&self, seconds: f64);
    fn skip(&self, seconds: f64);

    /// Move the playhead, whether or not the file is ready yet.
    fn set_resume_position(&self, seconds: f64);

    /// Whether the system's media controls offer Play.
    fn set_remote_play_command_enabled(&self, enabled: bool);

    /// Play, asked for by the system's media controls: for the listener to
    /// decide ([`PlayerEvent::StartRequested`]).
    fn remote_play(&self);

    /// Pause, asked for by the system's media controls: done here while
    /// playing, else told to the listener ([`PlayerEvent::PauseWhilePaused`]).
    fn remote_pause(&self);

    fn has_duration(&self) -> bool {
        let duration = self.duration_seconds();
        duration.is_finite() && duration > 0.0
    }

    /// The playhead as a fraction, 0 to 1, of the duration.
    fn progress(&self) -> f64 {
        if self.has_duration() {
            (self.elapsed_seconds() / self.duration_seconds()).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}
