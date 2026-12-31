//! The desktop client's playback: a track's file decoded ([`audio`]) and
//! played ([`player`]), and the system's media controls ([`media_controls`]).
//! What it plays, and when, is decided by its users.

pub mod audio;
pub mod media_controls;
pub mod player;
