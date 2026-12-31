//! The app's log: a file in the data directory, started anew past a size.
//! `RUST_LOG` sets what is logged, as for the server.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
pub const LOG_FILE: &str = "ownplayer.log";
const ROTATED_FILE: &str = "ownplayer.log.old";

/// Warnings from everywhere, and what the app and its P2P core have to say. A
/// name stands for all that start with it: `ownplayer_desktop` is every crate of
/// the app.
const DEFAULT_FILTER: &str = "warn,ownplayer_desktop=info,ownplayer_core=info";

struct Sink {
    filter: env_filter::Filter,
    file: Mutex<Option<LogFile>>,
    /// Also to standard error: a debug build is run from a terminal.
    stderr: bool,
}

struct LogFile {
    file: File,
    written: u64,
    dir: PathBuf,
}

/// Never panic inside the logger: recover the guard from a poisoned mutex.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn open_log(dir: PathBuf) -> Option<LogFile> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(LOG_FILE))
        .ok()?;
    let written = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some(LogFile { file, written, dir })
}

impl LogFile {
    fn write_line(&mut self, line: &str) {
        if self.written > MAX_LOG_BYTES {
            let _ = fs::rename(self.dir.join(LOG_FILE), self.dir.join(ROTATED_FILE));
            match open_log(self.dir.clone()) {
                Some(fresh) => *self = fresh,
                None => return,
            }
        }
        if writeln!(self.file, "{line}").is_ok() {
            self.written += line.len() as u64 + 1;
        }
    }
}

impl log::Log for Sink {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.filter.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if !self.filter.matches(record) {
            return;
        }
        let thread = std::thread::current();
        let line = format!(
            "{} {:5} [{}] {}: {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            record.level(),
            thread.name().unwrap_or("?"),
            record.target(),
            record.args()
        );
        if self.stderr {
            eprintln!("{line}");
        }
        if let Some(file) = lock(&self.file).as_mut() {
            file.write_line(&line);
        }
    }

    fn flush(&self) {
        if let Some(file) = lock(&self.file).as_mut() {
            let _ = file.file.flush();
        }
    }
}

/// Install the logger, writing into `dir`. Without the directory the app
/// runs unlogged.
pub fn init(dir: &Path) {
    let spec = std::env::var("RUST_LOG").unwrap_or_else(|_| DEFAULT_FILTER.to_owned());
    let filter = env_filter::Builder::new().parse(&spec).build();
    let max_level = filter.filter();
    let file = fs::create_dir_all(dir)
        .ok()
        .and_then(|()| open_log(dir.to_owned()));
    let sink = Box::new(Sink {
        filter,
        file: Mutex::new(file),
        stderr: cfg!(debug_assertions),
    });
    if log::set_boxed_logger(sink).is_ok() {
        log::set_max_level(max_level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_log_is_set_aside_and_a_new_one_started() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = open_log(dir.path().to_owned()).unwrap();

        log.write_line("first");
        log.written = MAX_LOG_BYTES + 1;
        log.write_line("second");
        log.write_line("third");

        let read = |name| fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read(ROTATED_FILE), "first\n");
        assert_eq!(read(LOG_FILE), "second\nthird\n");
    }
}
