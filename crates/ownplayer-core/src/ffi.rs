//! The C interface the iOS app uses. The app links it, through
//! `apple/ownplayer_p2p.h`, which declares these functions by hand, so the two
//! change together.
//!
//! A session owns its tokio runtime. Every call blocks the calling thread
//! until it is done, so the app makes them off the main thread, and never two
//! at once with [`ownplayer_p2p_stop`], which frees the session.
//!
//! Strings are NUL-terminated UTF-8. One returned by a function here is freed
//! with [`ownplayer_p2p_free_string`] and nothing else.

use std::error::Error;
use std::ffi::{CStr, CString, c_char};
use std::ptr;
use std::str::Utf8Error;
use std::time::Duration;

use iroh::SecretKey;
use tokio::runtime::Runtime;

use crate::p2p::client::{ClientConfig, Session, Snapshot, StartError, State};
use crate::p2p::{
    ParseEndpointIdError, ParseSecretKeyError, parse_endpoint_id, parse_secret_key,
    secret_key_to_string,
};

/// A running session: the value behind the pointer the app holds.
pub struct Handle {
    runtime: Runtime,
    session: Session,
}

/// Why a string from the app could not be read.
#[derive(Debug, thiserror::Error)]
enum ArgumentError {
    #[error("missing argument")]
    Missing,
    #[error("argument is not UTF-8")]
    NotUtf8(#[source] Utf8Error),
}

/// Why [`ownplayer_p2p_start`] started no session. The app gets it as text.
#[derive(Debug, thiserror::Error)]
enum FfiStartError {
    #[error(transparent)]
    Argument(#[from] ArgumentError),
    #[error(transparent)]
    EndpointId(#[from] ParseEndpointIdError),
    #[error(transparent)]
    SecretKey(#[from] ParseSecretKeyError),
    #[error("failed to start the runtime")]
    Runtime(#[source] std::io::Error),
    #[error(transparent)]
    Session(#[from] StartError),
}

/// `error` and everything that caused it, on one line.
fn error_chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

fn into_c(text: String) -> *mut c_char {
    CString::new(text).map_or(ptr::null_mut(), CString::into_raw)
}

/// # Safety
/// `text` is null or a valid NUL-terminated string.
unsafe fn from_c<'a>(text: *const c_char) -> Result<&'a str, ArgumentError> {
    if text.is_null() {
        return Err(ArgumentError::Missing);
    }
    unsafe { CStr::from_ptr(text) }
        .to_str()
        .map_err(ArgumentError::NotUtf8)
}

fn state_name(state: State) -> &'static str {
    match state {
        State::Connecting => "connecting",
        State::Connected => "connected",
        State::Unreachable => "unreachable",
    }
}

fn state_code(state: State) -> i32 {
    match state {
        State::Connecting => 0,
        State::Connected => 1,
        State::Unreachable => 2,
    }
}

/// Log to stderr at `RUST_LOG`'s level, or warnings plus this crate's own
/// messages. Safe to call more than once.
#[unsafe(no_mangle)]
pub extern "C" fn ownplayer_p2p_init_logging() {
    let _ = env_logger::Builder::from_env(
        env_logger::Env::default()
            .default_filter_or("warn,ownplayer_core=info,swarm_discovery::socket=error"),
    )
    .try_init();
}

/// Whether `server_id` is a well-formed endpoint ID.
///
/// # Safety
/// `server_id` is null or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_is_endpoint_id(server_id: *const c_char) -> bool {
    unsafe { from_c(server_id) }.is_ok_and(|id| parse_endpoint_id(id).is_ok())
}

/// A new secret key for [`ownplayer_p2p_start`], as 64 hex characters. The app
/// makes one when it signs in and keeps it until it signs out.
#[unsafe(no_mangle)]
pub extern "C" fn ownplayer_p2p_generate_secret_key() -> *mut c_char {
    into_c(secret_key_to_string(&SecretKey::generate()))
}

/// Start a session towards the server `server_id`, as the endpoint of
/// `secret_key` (from [`ownplayer_p2p_generate_secret_key`]): bind the loopback
/// bridge and the iroh endpoint. The server is not contacted yet; see
/// [`ownplayer_p2p_wait_connected`]. The server is found through n0's address
/// lookup alone: iOS has no mDNS.
///
/// Returns null on failure, with a message in `*error` when `error` is not
/// null.
///
/// # Safety
/// `server_id` and `secret_key` are each null or a valid NUL-terminated
/// string, and `error` is null or points to writable storage for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_start(
    server_id: *const c_char,
    secret_key: *const c_char,
    error: *mut *mut c_char,
) -> *mut Handle {
    let started = (|| {
        let server = parse_endpoint_id(unsafe { from_c(server_id) }?)?;
        let secret_key = parse_secret_key(unsafe { from_c(secret_key) }?)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(FfiStartError::Runtime)?;
        let session = runtime.block_on(Session::start(ClientConfig {
            server: server.into(),
            secret_key,
            mdns: false,
            relay: true,
        }))?;
        Ok::<_, FfiStartError>(Handle { runtime, session })
    })();
    match started {
        Ok(handle) => Box::into_raw(Box::new(handle)),
        Err(e) => {
            if !error.is_null() {
                unsafe { *error = into_c(error_chain(&e)) };
            }
            ptr::null_mut()
        }
    }
}

/// The loopback port to send requests to: `http://127.0.0.1:<port>`.
///
/// # Safety
/// `handle` came from [`ownplayer_p2p_start`] and has not been stopped.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_port(handle: *const Handle) -> u16 {
    unsafe { &*handle }.session.port()
}

/// Connect to the server now and wait up to `timeout_ms` for the outcome:
/// 0 still connecting, 1 connected, 2 unreachable.
///
/// # Safety
/// As [`ownplayer_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_wait_connected(
    handle: *const Handle,
    timeout_ms: u32,
) -> i32 {
    let handle = unsafe { &*handle };
    let timeout = Duration::from_millis(timeout_ms.into());
    state_code(
        handle
            .runtime
            .block_on(handle.session.wait_connected(timeout)),
    )
}

/// Where the connection stands, without waiting; the codes of
/// [`ownplayer_p2p_wait_connected`].
///
/// # Safety
/// As [`ownplayer_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_state(handle: *const Handle) -> i32 {
    state_code(unsafe { &*handle }.session.state())
}

/// Where the connection stands, how long it has been up and how it reaches
/// the server right now, for a status view, as JSON:
///
/// ```json
/// { "state": "connected",
///   "connected_ms": 83000,
///   "previous_connected_ms": null,
///   "paths": [
///     { "kind": "direct", "display": "Direct 192.0.2.7:52186 (rtt 12ms)", "selected": true },
///     { "kind": "relay", "display": "Relay https://… (rtt 42ms)", "selected": false } ] }
/// ```
///
/// `state` is `connecting`, `connected` or `unreachable`. `connected_ms` is
/// how long the connection has been up, null unless connected, and
/// `previous_connected_ms` how long the last connection that ended was up,
/// null when none has ended in this session. `paths` has every open path of
/// the connection, empty unless connected; `kind` is `direct`, `relay` or
/// `other`, and `selected` marks the one traffic goes over. It is a snapshot:
/// nothing connects or waits for it.
///
/// # Safety
/// As [`ownplayer_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_connection(handle: *const Handle) -> *mut c_char {
    into_c(snapshot_json(&unsafe { &*handle }.session.snapshot()))
}

fn snapshot_json(snapshot: &Snapshot) -> String {
    let paths: Vec<_> = snapshot
        .paths
        .iter()
        .map(|path| {
            serde_json::json!({
                "kind": path.kind.as_str(),
                "display": path.display,
                "selected": path.selected,
            })
        })
        .collect();
    let milliseconds = |time: Option<Duration>| time.map(|time| time.as_millis() as u64);
    serde_json::json!({
        "state": state_name(snapshot.state),
        "connected_ms": milliseconds(snapshot.connected_for),
        "previous_connected_ms": milliseconds(snapshot.previous_connected_for),
        "paths": paths,
    })
    .to_string()
}

/// Tell the session the device's network changed.
///
/// # Safety
/// As [`ownplayer_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_network_changed(handle: *const Handle) {
    let handle = unsafe { &*handle };
    handle.runtime.block_on(handle.session.network_changed());
}

/// Stop the session and free it. `handle` is invalid afterwards.
///
/// # Safety
/// `handle` is null, or came from [`ownplayer_p2p_start`], has not been stopped,
/// and no other call on it is running.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_stop(handle: *mut Handle) {
    if handle.is_null() {
        return;
    }
    let Handle { runtime, session } = *unsafe { Box::from_raw(handle) };
    runtime.block_on(session.stop());
    runtime.shutdown_timeout(Duration::from_secs(2));
}

/// Free a string a function here returned. Null is ignored.
///
/// # Safety
/// `text` is null or a string returned by this library, not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ownplayer_p2p_free_string(text: *mut c_char) {
    if !text.is_null() {
        drop(unsafe { CString::from_raw(text) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p2p::paths::{ConnPath, ConnPathKind};

    /// What [`ownplayer_p2p_start`] tells the app about arguments it refuses.
    fn start_error(server_id: Option<&CStr>, secret_key: Option<&CStr>) -> String {
        let pointer = |text: Option<&CStr>| text.map_or(ptr::null(), CStr::as_ptr);
        let mut error = ptr::null_mut();
        let handle =
            unsafe { ownplayer_p2p_start(pointer(server_id), pointer(secret_key), &mut error) };
        assert!(handle.is_null());
        let text = unsafe { from_c(error) }.unwrap().to_owned();
        unsafe { ownplayer_p2p_free_string(error) };
        text
    }

    #[test]
    fn a_refused_start_says_why() {
        let id = CString::new(SecretKey::from_bytes(&[7; 32]).public().to_string()).unwrap();

        assert_eq!(start_error(None, None), "missing argument");
        assert!(start_error(Some(c"\xff"), None).starts_with("argument is not UTF-8: "));
        assert_eq!(
            start_error(Some(c"abc"), None),
            "an endpoint ID is 64 hex characters, got 3"
        );
        let not_hex = CString::new("z".repeat(64)).unwrap();
        assert_eq!(
            start_error(Some(&not_hex), None),
            "not a valid endpoint ID (64 hex characters): failed to decode hex string"
        );
        assert_eq!(
            start_error(Some(&id), Some(c"abc")),
            "not a valid secret key (64 hex characters)"
        );
    }

    #[test]
    fn an_error_is_told_with_its_causes_and_none_twice() {
        let error = FfiStartError::from(StartError::Listener(std::io::Error::other("no ports")));
        assert_eq!(
            error_chain(&error),
            "failed to bind the loopback listener: no ports"
        );
    }

    #[test]
    fn a_snapshot_is_written_as_the_json_the_app_reads() {
        let snapshot = Snapshot {
            state: State::Connected,
            paths: vec![ConnPath {
                kind: ConnPathKind::Relay,
                display: "Relay https://relay.example/ (rtt 42ms)".to_owned(),
                selected: true,
            }],
            connected_for: Some(Duration::from_millis(83_400)),
            previous_connected_for: None,
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&snapshot_json(&snapshot)).unwrap(),
            serde_json::json!({
                "state": "connected",
                "connected_ms": 83_400,
                "previous_connected_ms": null,
                "paths": [{
                    "kind": "relay",
                    "display": "Relay https://relay.example/ (rtt 42ms)",
                    "selected": true,
                }],
            })
        );
    }
}
