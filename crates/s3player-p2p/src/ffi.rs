//! The C interface the apps use. The Apple app links it, through
//! `apple/s3player_p2p.h`; the Windows app loads it as a DLL, through
//! `src/S3Player.Core/Interop/S3PlayerP2PNative.cs` in `../s3player-windows`.
//! Both declare these functions by hand, so the three change together.
//!
//! A session owns its tokio runtime. Every call blocks the calling thread
//! until it is done, so the app makes them off the main thread, and never two
//! at once with [`s3player_p2p_stop`], which frees the session.
//!
//! Strings are NUL-terminated UTF-8. One returned by a function here is freed
//! with [`s3player_p2p_free_string`] and nothing else.

use std::ffi::{CStr, CString, c_char};
use std::ptr;
use std::time::Duration;

use anyhow::Context;
use iroh::SecretKey;
use tokio::runtime::Runtime;

use crate::client::{ClientConfig, Session, Snapshot, State};
use crate::{parse_endpoint_id, parse_secret_key, secret_key_to_string};

/// How long a quiet session's connection carries nothing before it is let
/// go: long enough for the requests an app makes together to share one
/// connection, and short of the next ping that would keep it alive.
const QUIET_IDLE: Duration = Duration::from_secs(2);

/// A running session: the value behind the pointer the app holds.
pub struct Handle {
    runtime: Runtime,
    session: Session,
}

fn into_c(text: String) -> *mut c_char {
    CString::new(text).map_or(ptr::null_mut(), CString::into_raw)
}

/// # Safety
/// `text` is null or a valid NUL-terminated string.
unsafe fn from_c<'a>(text: *const c_char) -> anyhow::Result<&'a str> {
    if text.is_null() {
        anyhow::bail!("missing argument");
    }
    unsafe { CStr::from_ptr(text) }
        .to_str()
        .context("argument is not UTF-8")
}

fn state_name(state: State) -> &'static str {
    match state {
        State::Connecting => "connecting",
        State::Connected => "connected",
        State::Unreachable => "unreachable",
        State::Idle => "idle",
    }
}

fn state_code(state: State) -> i32 {
    match state {
        State::Connecting => 0,
        State::Connected => 1,
        State::Unreachable => 2,
        State::Idle => 3,
    }
}

/// Log to stderr at `RUST_LOG`'s level, or warnings plus this crate's own
/// messages. Safe to call more than once.
#[unsafe(no_mangle)]
pub extern "C" fn s3player_p2p_init_logging() {
    let _ = env_logger::Builder::from_env(
        env_logger::Env::default()
            .default_filter_or("warn,s3player_p2p=info,swarm_discovery::socket=error"),
    )
    .try_init();
}

/// Whether `server_id` is a well-formed endpoint ID.
///
/// # Safety
/// `server_id` is null or a valid NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_is_endpoint_id(server_id: *const c_char) -> bool {
    unsafe { from_c(server_id) }
        .and_then(parse_endpoint_id)
        .is_ok()
}

/// A new secret key for [`s3player_p2p_start`], as 64 hex characters. The app
/// makes one when it signs in and keeps it until it signs out.
#[unsafe(no_mangle)]
pub extern "C" fn s3player_p2p_generate_secret_key() -> *mut c_char {
    into_c(secret_key_to_string(&SecretKey::generate()))
}

/// Start a session towards the server `server_id`, as the endpoint of
/// `secret_key` (from [`s3player_p2p_generate_secret_key`]): bind the loopback
/// bridge and the iroh endpoint. The server is not contacted yet; see
/// [`s3player_p2p_wait_connected`]. `mdns` also looks the server up on the
/// local network (ignored on iOS).
///
/// Returns null on failure, with a message in `*error` when `error` is not
/// null.
///
/// # Safety
/// `server_id` and `secret_key` are each null or a valid NUL-terminated
/// string, and `error` is null or points to writable storage for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_start(
    server_id: *const c_char,
    secret_key: *const c_char,
    mdns: bool,
    error: *mut *mut c_char,
) -> *mut Handle {
    let started = (|| {
        let server = parse_endpoint_id(unsafe { from_c(server_id) }?)?;
        let secret_key = parse_secret_key(unsafe { from_c(secret_key) }?)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .context("failed to start the runtime")?;
        let session = runtime.block_on(Session::start(ClientConfig {
            server: server.into(),
            secret_key,
            mdns,
            relay: true,
            quiet_idle: QUIET_IDLE,
        }))?;
        Ok::<_, anyhow::Error>(Handle { runtime, session })
    })();
    match started {
        Ok(handle) => Box::into_raw(Box::new(handle)),
        Err(e) => {
            if !error.is_null() {
                unsafe { *error = into_c(format!("{e:#}")) };
            }
            ptr::null_mut()
        }
    }
}

/// The loopback port to send requests to: `http://127.0.0.1:<port>`.
///
/// # Safety
/// `handle` came from [`s3player_p2p_start`] and has not been stopped.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_port(handle: *const Handle) -> u16 {
    unsafe { &*handle }.session.port()
}

/// Connect to the server now and wait up to `timeout_ms` for the outcome:
/// 0 still connecting, 1 connected, 2 unreachable. A session that has not
/// been asked to connect since it went idle is 3, which only
/// [`s3player_p2p_state`] returns.
///
/// # Safety
/// As [`s3player_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_wait_connected(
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
/// [`s3player_p2p_wait_connected`].
///
/// # Safety
/// As [`s3player_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_state(handle: *const Handle) -> i32 {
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
/// `state` is `connecting`, `connected`, `unreachable` or `idle` (a quiet
/// session let its connection go, and the next request connects; see
/// [`s3player_p2p_set_quiet`]). `connected_ms` is
/// how long the connection has been up, null unless connected, and
/// `previous_connected_ms` how long the last connection that ended was up,
/// null when none has ended in this session. `paths` has every open path of
/// the connection, empty unless connected; `kind` is `direct`, `relay` or
/// `other`, and `selected` marks the one traffic goes over. It is a snapshot:
/// nothing connects or waits for it.
///
/// # Safety
/// As [`s3player_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_connection(handle: *const Handle) -> *mut c_char {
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

/// Make the session quiet, or end that. A quiet session lets its connection
/// and its endpoint go once nothing has crossed the bridge for 2 seconds,
/// instead of keeping them alive with a packet every few seconds, and makes
/// them again for the next request, which waits for that. For an app that
/// asks for little for a while and would rather let the radio sleep: playing
/// in the background. Ending the quiet connects nothing by itself;
/// [`s3player_p2p_wait_connected`] does. A session starts not quiet.
///
/// # Safety
/// As [`s3player_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_set_quiet(handle: *const Handle, quiet: bool) {
    unsafe { &*handle }.session.set_quiet(quiet);
}

/// Tell the session the device's network changed.
///
/// # Safety
/// As [`s3player_p2p_port`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_network_changed(handle: *const Handle) {
    let handle = unsafe { &*handle };
    handle.runtime.block_on(handle.session.network_changed());
}

/// Stop the session and free it. `handle` is invalid afterwards.
///
/// # Safety
/// `handle` is null, or came from [`s3player_p2p_start`], has not been stopped,
/// and no other call on it is running.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn s3player_p2p_stop(handle: *mut Handle) {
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
pub unsafe extern "C" fn s3player_p2p_free_string(text: *mut c_char) {
    if !text.is_null() {
        drop(unsafe { CString::from_raw(text) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{ConnPath, ConnPathKind};

    #[test]
    fn the_states_keep_the_codes_and_the_names_the_apps_read() {
        let states = [
            (State::Connecting, 0, "connecting"),
            (State::Connected, 1, "connected"),
            (State::Unreachable, 2, "unreachable"),
            (State::Idle, 3, "idle"),
        ];
        for (state, code, name) in states {
            assert_eq!((state_code(state), state_name(state)), (code, name));
        }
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
