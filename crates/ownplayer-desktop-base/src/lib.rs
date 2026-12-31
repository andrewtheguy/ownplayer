//! What the crates of the desktop client share: how work runs on the core
//! thread, and what the player, the sign-in and the window know of each other.
//!
//! The sign-in, the player session and the player live on one thread, the
//! core's, and are not `Send`: their state is in cells, and what they start
//! runs as local tasks of that thread ([`start`]). The window talks to them
//! through channels.

pub mod audio_player;
pub mod changes;
pub mod now_playing;
pub mod testing;

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Waker};

use tokio_util::sync::CancellationToken;

/// A future of the core thread.
pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Run `work` on the core thread without waiting for it. It runs here and
/// now up to the first point where it has to wait, and as a local task from
/// there: whoever starts it sees everything it does before that point, as a
/// plain call would have it.
pub fn start(work: impl Future<Output = ()> + 'static) {
    let mut work = Box::pin(work);
    let mut context = Context::from_waker(Waker::noop());
    if work.as_mut().poll(&mut context).is_pending() {
        // The task polls it again at once, which is what registers its waker.
        tokio::task::spawn_local(work);
    }
}

/// `work`'s result, or `None` when `cancel` came first.
pub async fn unless_cancelled<T>(
    cancel: &CancellationToken,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        result = work => Some(result),
    }
}
