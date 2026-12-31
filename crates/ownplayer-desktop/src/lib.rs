//! The OwnPlayer desktop client: what its window shows and does ([`model`]) and
//! its start-up ([`desktop`]). The rest is in the `ownplayer-desktop-*` crates,
//! so that a change here does not build them again.

pub mod desktop;
pub mod instance;
pub mod logging;
#[cfg(target_os = "macos")]
mod macos;
pub mod model;
pub mod paths;
pub mod secrets;
#[cfg(feature = "test-driver")]
pub mod test_driver;
#[cfg(windows)]
mod windows;

/// The app's version, as its release carries it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
