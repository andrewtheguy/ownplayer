//! One running app per data directory.
//!
//! The first launch holds an exclusive lock on the directory's
//! `.instance.lock` and listens on a local socket named after the directory
//! (a Unix domain socket, or a named pipe on Windows). A later launch fails
//! to take the lock, connects to that socket to ask the running app to show
//! itself, waits for its answer, and exits.
//!
//! The answer is what makes the request arrive: Windows throws away what a
//! client wrote to a named pipe if it has closed its end before the listener
//! took the connection, which a launch that only wrote and left often had.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use interprocess::local_socket::{
    GenericNamespaced, ListenerNonblockingMode, ListenerOptions, Stream, ToNsName, prelude::*,
};
use sha2::{Digest, Sha256};

use crate::paths::{APP_NAME, AppPaths};

const ACTIVATE_MESSAGE: u8 = 0;
const ACCEPT_POLL: Duration = Duration::from_millis(100);
const CONNECT_RETRY: Duration = Duration::from_millis(50);
const CLIENT_IO_TIMEOUT: Duration = Duration::from_millis(250);
/// How long past its deadline a launch waits for an exchange under way.
const ANSWER_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("OwnPlayer is already running")]
    AlreadyRunning,
    #[error("could not open the instance lock: {0}")]
    Io(#[from] io::Error),
}

/// Held for the app's lifetime; dropping it releases the lock.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

/// Take the data directory's lock without blocking.
pub fn acquire_instance_lock(paths: &AppPaths) -> Result<InstanceLock, LockError> {
    std::fs::create_dir_all(paths.root())?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(paths.instance_lock())?;
    match file.try_lock() {
        Ok(()) => Ok(InstanceLock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(LockError::AlreadyRunning),
        Err(TryLockError::Error(error)) => Err(LockError::Io(error)),
    }
}

/// A stable local socket name of the data directory's own.
pub fn instance_socket_name(paths: &AppPaths) -> String {
    let root = paths.root().to_string_lossy();
    let root = if cfg!(windows) {
        root.to_lowercase()
    } else {
        root.into_owned()
    };
    let digest = Sha256::digest(root.as_bytes());
    let hex: String = digest[..10]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{APP_NAME}-{hex}")
}

/// Ask the running app to show itself; true if it was reached.
///
/// Retries for up to `timeout`, to cover the moment in which the first
/// launch holds its lock but does not listen yet.
pub fn activate_running_instance(paths: &AppPaths, timeout: Duration) -> bool {
    let name = instance_socket_name(paths);
    let deadline = Instant::now() + timeout;
    let (reached, is_reached) = mpsc::channel();
    // On a thread of its own: a Windows named pipe has no I/O timeouts, and
    // this launch has to end even if the running app never answers.
    std::thread::spawn(move || {
        loop {
            if send_activation(&name).is_ok() {
                let _ = reached.send(true);
                return;
            }
            if Instant::now() >= deadline {
                let _ = reached.send(false);
                return;
            }
            std::thread::sleep(CONNECT_RETRY);
        }
    });
    is_reached
        .recv_timeout(timeout + ANSWER_GRACE)
        .unwrap_or(false)
}

fn send_activation(name: &str) -> io::Result<()> {
    let mut stream = Stream::connect(name.to_ns_name::<GenericNamespaced>()?)?;
    timeout_if_supported(stream.set_send_timeout(Some(CLIENT_IO_TIMEOUT)))?;
    timeout_if_supported(stream.set_recv_timeout(Some(CLIENT_IO_TIMEOUT)))?;
    stream.write_all(&[ACTIVATE_MESSAGE])?;
    // Stay until the running app has taken it.
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer)
}

/// Windows named pipes have no I/O timeouts, and `interprocess` reports that
/// as `Unsupported` instead of ignoring it.
fn timeout_if_supported(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(()),
        other => other,
    }
}

/// Receives the requests of later launches on a thread of its own.
#[derive(Debug)]
pub struct ActivationServer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ActivationServer {
    /// Listen for later launches, calling `on_activate` for each one.
    ///
    /// The instance lock must already be held: anything with this name can
    /// then only be left over from an app that has ended, so it is replaced.
    pub fn start(
        paths: &AppPaths,
        _lock: &InstanceLock,
        on_activate: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let name = instance_socket_name(paths);
        let listener = ListenerOptions::new()
            .name(name.to_ns_name::<GenericNamespaced>()?)
            .try_overwrite(true)
            .nonblocking(ListenerNonblockingMode::Accept)
            .create_sync()?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("activation-server".into())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok(mut stream) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = timeout_if_supported(
                                stream.set_recv_timeout(Some(CLIENT_IO_TIMEOUT)),
                            );
                            let mut message = [0u8; 1];
                            if stream.read_exact(&mut message).is_ok()
                                && message[0] == ACTIVATE_MESSAGE
                            {
                                on_activate();
                                // The launch waits for this before it leaves.
                                let _ = stream.write_all(&message);
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(ACCEPT_POLL);
                        }
                        Err(error) => {
                            log::warn!("Listening for a second launch failed: {error}");
                            std::thread::sleep(ACCEPT_POLL);
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for ActivationServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn profile() -> (tempfile::TempDir, AppPaths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(dir.path());
        (dir, paths)
    }

    #[test]
    fn the_socket_name_is_stable_and_the_directorys_own() {
        let (_a, first) = profile();
        let (_b, second) = profile();

        assert_eq!(instance_socket_name(&first), instance_socket_name(&first));
        assert_ne!(instance_socket_name(&first), instance_socket_name(&second));
        assert!(instance_socket_name(&first).starts_with("ownplayer-"));
    }

    #[test]
    fn a_second_lock_is_refused_until_the_first_is_released() {
        let (_dir, paths) = profile();
        let lock = acquire_instance_lock(&paths).unwrap();

        assert!(matches!(
            acquire_instance_lock(&paths),
            Err(LockError::AlreadyRunning)
        ));

        drop(lock);
        acquire_instance_lock(&paths).unwrap();
    }

    #[test]
    fn a_second_launch_reaches_the_running_app() {
        let (_dir, paths) = profile();
        let lock = acquire_instance_lock(&paths).unwrap();
        let (tx, rx) = mpsc::channel();
        let server = ActivationServer::start(&paths, &lock, move || {
            let _ = tx.send(());
        })
        .unwrap();

        assert!(activate_running_instance(&paths, Duration::from_secs(2)));
        rx.recv_timeout(Duration::from_secs(2)).unwrap();

        drop(server);
        // A child that another test forked but has not yet exec'd holds a
        // copy of every open descriptor, the listener's included, so the
        // socket can outlive the server for a moment.
        let deadline = Instant::now() + Duration::from_secs(5);
        while activate_running_instance(&paths, Duration::ZERO) {
            assert!(Instant::now() < deadline, "still reached after the end");
            std::thread::sleep(CONNECT_RETRY);
        }
    }
}
