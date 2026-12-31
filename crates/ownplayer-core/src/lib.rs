//! What the OwnPlayer server and its clients share: the version of the API they
//! speak, and [`p2p`], the iroh transport that carries it.
//!
//! Every client links this crate, the iOS app included, so nothing only one
//! side needs belongs here: no web server, database or S3 on the one hand, no
//! window or audio on the other.
//!
//! Its errors are typed, each function's its own: `Display` says what failed,
//! and what caused it is the error's `source`, so a caller that wants the
//! whole story prints the chain.

#[cfg(any(target_os = "ios", test))]
pub mod ffi;
pub mod p2p;

/// The one API version there is; every API route lives under it. Only one
/// version is ever active: bumping this retires the previous one, and the
/// server answers every other `/api/*` path with 400. Bump it only for a change
/// that breaks existing clients; an addition they can ignore, such as a new
/// endpoint, stays on the current version.
pub const API_PREFIX: &str = "/api/v1";
