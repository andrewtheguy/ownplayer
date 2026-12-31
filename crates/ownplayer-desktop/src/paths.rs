//! Where the app keeps its files.

use std::path::{Path, PathBuf};

use anyhow::Context;

pub const APP_NAME: &str = "ownplayer";

/// The variable that names another data directory than the account's own:
/// for a test run, or a second profile.
pub const DATA_DIR_ENV: &str = "OWNPLAYER_DATA_DIR";

#[derive(Clone, Debug)]
pub struct AppPaths {
    root: PathBuf,
}

impl AppPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory [`DATA_DIR_ENV`] names, or the account's: `ownplayer`
    /// under `~/Library/Application Support`, `%LOCALAPPDATA%` or
    /// `~/.local/share`.
    pub fn from_environment() -> anyhow::Result<Self> {
        let root = match std::env::var_os(DATA_DIR_ENV).filter(|dir| !dir.is_empty()) {
            Some(dir) => std::path::absolute(PathBuf::from(dir))
                .with_context(|| format!("{DATA_DIR_ENV} is not a usable path"))?,
            None => dirs::data_local_dir()
                .context("this account has no data directory")?
                .join(APP_NAME),
        };
        Ok(Self::new(root))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn settings(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    pub fn playback_snapshot(&self) -> PathBuf {
        self.root.join("playback-snapshot.json")
    }

    pub fn pending_progress(&self) -> PathBuf {
        self.root.join("pending-progress.json")
    }

    /// The downloaded episode.
    pub fn audio_cache(&self) -> PathBuf {
        self.root.join("audio-cache")
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn instance_lock(&self) -> PathBuf {
        self.root.join(".instance.lock")
    }
}
