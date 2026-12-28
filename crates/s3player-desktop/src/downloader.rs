//! Downloads an episode's audio file whole, with the bearer token, into the
//! app's cache folder, where it is played from. One episode is kept: asking
//! for another removes the rest. A file that is there is used as it is, which
//! is also what makes a downloaded episode playable offline.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use reqwest::header::{ACCEPT, CONTENT_DISPOSITION, CONTENT_TYPE, HeaderMap};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::api::transport_message;
use crate::unless_cancelled;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DownloadError {
    #[error("Session expired. Please sign in again.")]
    Unauthorized,
    #[error("Download failed (HTTP {0}).")]
    Http(u16),
    #[error("{0}")]
    Transport(String),
    #[error("Download cancelled.")]
    Cancelled,
    #[error("File error: {0}")]
    FileSystem(String),
}

impl From<std::io::Error> for DownloadError {
    fn from(error: std::io::Error) -> Self {
        Self::FileSystem(error.to_string())
    }
}

pub struct AudioDownloader {
    http: reqwest::Client,
    cache_directory: PathBuf,
    /// The download in flight and its number, which tells it from the next.
    active: RefCell<Option<(u64, CancellationToken)>>,
    downloads: Cell<u64>,
}

impl AudioDownloader {
    /// `http` is a client without a timeout: an episode takes as long as it
    /// takes.
    pub fn new(http: reqwest::Client, cache_directory: impl Into<PathBuf>) -> Self {
        Self {
            http,
            cache_directory: cache_directory.into(),
            active: RefCell::new(None),
            downloads: Cell::new(0),
        }
    }

    /// The local file of an episode, downloading it first if it is not there.
    /// A download in flight, for any episode, is cancelled first. `progress`
    /// is told the fraction done, 0 to 1.
    pub async fn ensure_downloaded(
        &self,
        episode_id: i64,
        remote_url: &str,
        bearer_token: &str,
        progress: impl Fn(f64),
        cancel: &CancellationToken,
    ) -> Result<PathBuf, DownloadError> {
        self.purge_all_except(episode_id);

        if let Some(cached) = self.cached_file_path(episode_id) {
            progress(1.0);
            return Ok(cached);
        }

        self.cancel_active();
        let active = cancel.child_token();
        let number = self.downloads.get() + 1;
        self.downloads.set(number);
        *self.active.borrow_mut() = Some((number, active.clone()));
        // Not "<id>.…": a partial file must never be taken for the episode.
        let partial = self
            .cache_directory
            .join(format!("download-{episode_id}.part"));
        let download = self.download(episode_id, remote_url, bearer_token, &partial, |fraction| {
            if !active.is_cancelled() {
                progress(fraction);
            }
        });
        let result = unless_cancelled(&active, download)
            .await
            .unwrap_or(Err(DownloadError::Cancelled));
        if result.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        let mut current = self.active.borrow_mut();
        if current
            .as_ref()
            .is_some_and(|(current, _)| *current == number)
        {
            *current = None;
        }
        result
    }

    pub fn cancel_active(&self) {
        if let Some((_, active)) = self.active.take() {
            active.cancel();
        }
    }

    async fn download(
        &self,
        episode_id: i64,
        remote_url: &str,
        bearer_token: &str,
        partial: &Path,
        progress: impl Fn(f64),
    ) -> Result<PathBuf, DownloadError> {
        let transport = |error: reqwest::Error| DownloadError::Transport(transport_message(&error));
        let mut response = self
            .http
            .get(remote_url)
            .bearer_auth(bearer_token)
            .header(ACCEPT, "audio/*")
            .send()
            .await
            .map_err(transport)?;
        let status = response.status();
        if status.as_u16() == 401 {
            return Err(DownloadError::Unauthorized);
        }
        if !status.is_success() {
            return Err(DownloadError::Http(status.as_u16()));
        }

        let total = response.content_length().filter(|total| *total > 0);
        let extension = file_extension(response.headers());
        tokio::fs::create_dir_all(&self.cache_directory).await?;

        let mut target = tokio::fs::File::create(partial).await?;
        let mut written: u64 = 0;
        let mut reported = None;
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            target.write_all(&chunk).await?;
            written += chunk.len() as u64;
            if let Some(total) = total {
                // Whole percents only: a report per chunk would flood the window.
                let percent = written * 100 / total;
                if reported != Some(percent) {
                    reported = Some(percent);
                    progress((written as f64 / total as f64).min(1.0));
                }
            }
        }
        target.flush().await?;
        drop(target);
        // A body cut short (the server's upstream broke) is not the episode.
        if let Some(expected) = total
            && written != expected
        {
            return Err(DownloadError::Transport(format!(
                "The download ended early ({written} of {expected} bytes)."
            )));
        }

        let destination = self
            .cache_directory
            .join(format!("{episode_id}.{extension}"));
        tokio::fs::rename(partial, &destination).await?;
        Ok(destination)
    }

    /// The local file of an episode if it is there and not empty, else `None`.
    pub fn cached_file_path(&self, episode_id: i64) -> Option<PathBuf> {
        let stem = format!("{episode_id}.");
        for file in self.all_files() {
            if !file_name_starts_with(&file, &stem) {
                continue;
            }
            match std::fs::metadata(&file) {
                Ok(metadata) if metadata.len() > 0 => return Some(file),
                // Empty, from a move that was cut short: a miss.
                Ok(_) => {
                    let _ = std::fs::remove_file(&file);
                }
                Err(_) => {}
            }
        }
        None
    }

    pub fn purge_all_except(&self, episode_id: i64) {
        let keep = format!("{episode_id}.");
        for file in self.all_files() {
            if !file_name_starts_with(&file, &keep) {
                // One in use (still playing) stays: the next purge takes it.
                let _ = std::fs::remove_file(&file);
            }
        }
    }

    pub fn purge_all(&self) {
        for file in self.all_files() {
            let _ = std::fs::remove_file(&file);
        }
    }

    fn all_files(&self) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(&self.cache_directory) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect()
    }
}

fn file_name_starts_with(path: &Path, prefix: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(prefix))
}

/// The file extension for a response, which is how the player tells the
/// format: from its Content-Type, else from the file name it suggests. The
/// server serves .m4a and .ogg.
fn file_extension(headers: &HeaderMap) -> String {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let media_type = header(CONTENT_TYPE)
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase());
    match media_type.as_deref() {
        Some("audio/mp4" | "audio/x-m4a") => return "m4a".to_owned(),
        Some("audio/ogg") => return "ogg".to_owned(),
        _ => {}
    }
    header(CONTENT_DISPOSITION)
        .and_then(suggested_extension)
        .unwrap_or_else(|| "m4a".to_owned())
}

/// The extension of the file name in a Content-Disposition value.
fn suggested_extension(disposition: &str) -> Option<String> {
    let name = disposition
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case("filename"))?
        .1
        .trim()
        .trim_matches('"');
    let extension = Path::new(name).extension()?.to_str()?;
    (!extension.is_empty() && extension.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| extension.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    fn headers(pairs: &[(reqwest::header::HeaderName, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (name.clone(), HeaderValue::from_static(value)))
            .collect()
    }

    #[test]
    fn the_extension_comes_from_the_content_type_else_the_suggested_name() {
        assert_eq!(
            file_extension(&headers(&[(CONTENT_TYPE, "audio/mp4")])),
            "m4a"
        );
        assert_eq!(
            file_extension(&headers(&[(CONTENT_TYPE, "Audio/Ogg; codecs=opus")])),
            "ogg"
        );
        assert_eq!(
            file_extension(&headers(&[
                (CONTENT_TYPE, "application/octet-stream"),
                (CONTENT_DISPOSITION, "attachment; filename=\"show.OGG\""),
            ])),
            "ogg"
        );
        assert_eq!(file_extension(&headers(&[])), "m4a");
    }
}
