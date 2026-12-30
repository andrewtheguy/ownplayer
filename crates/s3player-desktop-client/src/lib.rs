//! The desktop client's side of the server: the API ([`api`]), the sign-in
//! ([`auth`]) by URL or over P2P ([`p2p`]), the player session ([`playback`])
//! with the one cached file, and what is kept between runs.

pub mod api;
pub mod auth;
pub mod catalog;
pub mod downloader;
pub mod p2p;
pub mod playback;
pub mod scrubber;
pub mod settings;
pub mod stores;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
