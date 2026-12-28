//! The s3player desktop client: everything but the window.
//!
//! The sign-in ([`auth`]) and the player ([`playback`]) live on one thread,
//! the core's, and are not `Send`: their state is in cells, and what they
//! start runs as local tasks of that thread ([`start`]). The window talks to
//! them through channels.

pub mod api;
pub mod audio;
pub mod audio_player;
pub mod auth;
pub mod catalog;
pub mod changes;
pub mod desktop;
pub mod downloader;
pub mod instance;
pub mod logging;
pub mod media_controls;
pub mod model;
pub mod now_playing;
pub mod p2p;
pub mod paths;
pub mod playback;
pub mod player;
pub mod scrubber;
pub mod secrets;
pub mod settings;
pub mod stores;
#[cfg(feature = "test-driver")]
pub mod test_driver;
pub mod ui;

#[cfg(test)]
mod testing;

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Waker};

use tokio_util::sync::CancellationToken;

/// A future of the core thread.
/// The app's version, as its release carries it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Run `work` on the core thread without waiting for it. It runs here and
/// now up to the first point where it has to wait, and as a local task from
/// there: whoever starts it sees everything it does before that point, as a
/// plain call would have it.
pub(crate) fn start(work: impl Future<Output = ()> + 'static) {
    let mut work = Box::pin(work);
    let mut context = Context::from_waker(Waker::noop());
    if work.as_mut().poll(&mut context).is_pending() {
        // The task polls it again at once, which is what registers its waker.
        tokio::task::spawn_local(work);
    }
}

/// `work`'s result, or `None` when `cancel` came first.
pub(crate) async fn unless_cancelled<T>(
    cancel: &CancellationToken,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        result = work => Some(result),
    }
}
