//! What playback keeps on disk: the last track, for the next launch to
//! show, and the progress writes the server has not had yet.

use std::cell::RefCell;
use std::io;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::catalog::{Chapter, Progress, Track, TrackId};
use crate::settings::atomic_write;

/// What Now Playing shows of the last track, kept on disk so that the next
/// launch, online or not, can show it before any request.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct PlaybackSnapshot {
    pub track: Track,
    pub chapters: Vec<Chapter>,
    pub progress: Progress,
    pub downloaded_file_extension: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// A progress write kept back for when the server can be reached again.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct PendingProgressEntry {
    pub track: TrackId,
    pub position_ms: i64,
    pub duration_ms: Option<i64>,
    pub completed: bool,
    pub recorded_at: DateTime<Utc>,
}

pub struct SnapshotStore {
    path: PathBuf,
}

impl SnapshotStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The snapshot on disk; `None` when there is none or it cannot be read.
    pub fn load(&self) -> Option<PlaybackSnapshot> {
        serde_json::from_slice(&std::fs::read(&self.path).ok()?).ok()
    }

    pub fn save(&self, snapshot: &PlaybackSnapshot) -> io::Result<()> {
        atomic_write(&self.path, &serde_json::to_vec(snapshot)?)
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The queue of progress writes the server has not had yet: at most one per
/// track.
pub struct PendingProgressStore {
    path: PathBuf,
    entries: RefCell<Vec<PendingProgressEntry>>,
}

impl PendingProgressStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            entries: RefCell::new(entries),
        }
    }

    pub fn entries(&self) -> Vec<PendingProgressEntry> {
        self.entries.borrow().clone()
    }

    pub fn len(&self) -> usize {
        self.entries.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.borrow().is_empty()
    }

    pub fn append(&self, entry: PendingProgressEntry) {
        {
            let mut entries = self.entries.borrow_mut();
            entries.retain(|e| e.track != entry.track);
            entries.push(entry);
        }
        self.persist();
    }

    /// The newest entry of each track, oldest first.
    pub fn snapshot_for_flush(&self) -> Vec<PendingProgressEntry> {
        let mut newest: Vec<PendingProgressEntry> = Vec::new();
        for entry in self.entries.borrow().iter() {
            match newest.iter_mut().find(|e| e.track == entry.track) {
                Some(kept) if kept.recorded_at < entry.recorded_at => *kept = entry.clone(),
                Some(_) => {}
                None => newest.push(entry.clone()),
            }
        }
        newest.sort_by_key(|e| e.recorded_at);
        newest
    }

    /// Forget what was queued for a track at or before a moment.
    pub fn remove(&self, track: &TrackId, recorded_at_or_before: DateTime<Utc>) {
        let removed = {
            let mut entries = self.entries.borrow_mut();
            let before = entries.len();
            entries.retain(|e| e.track != *track || e.recorded_at > recorded_at_or_before);
            entries.len() != before
        };
        if removed {
            self.persist();
        }
    }

    pub fn clear(&self) {
        self.entries.borrow_mut().clear();
        let _ = std::fs::remove_file(&self.path);
    }

    fn persist(&self) {
        // A write that fails is not reported: the entries are kept in memory
        // and the next change writes them all again.
        if let Ok(json) = serde_json::to_vec(&*self.entries.borrow()) {
            let _ = atomic_write(&self.path, &json);
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use super::*;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap()
    }

    fn entry(
        episode_id: i64,
        position_ms: i64,
        duration_ms: Option<i64>,
        completed: bool,
        recorded_at: DateTime<Utc>,
    ) -> PendingProgressEntry {
        PendingProgressEntry {
            track: TrackId::Episode(episode_id),
            position_ms,
            duration_ms,
            completed,
            recorded_at,
        }
    }

    #[test]
    fn one_entry_per_track_oldest_first_and_kept_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending-progress.json");
        let store = PendingProgressStore::new(&path);

        store.append(entry(1, 1000, None, false, t0()));
        store.append(entry(2, 500, Some(9000), true, t0() + Duration::seconds(1)));
        store.append(entry(1, 4000, None, false, t0() + Duration::seconds(2)));

        let reopened = PendingProgressStore::new(&path);
        let flush = reopened.snapshot_for_flush();
        assert_eq!(
            flush.iter().map(|e| e.track.clone()).collect::<Vec<_>>(),
            [TrackId::Episode(2), TrackId::Episode(1)]
        );
        assert_eq!(flush[1].position_ms, 4000);
    }

    #[test]
    fn an_accepted_write_removes_only_what_was_queued_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = PendingProgressStore::new(dir.path().join("pending-progress.json"));
        store.append(entry(1, 1000, None, false, t0() + Duration::seconds(5)));

        store.remove(&TrackId::Episode(1), t0());
        assert_eq!(store.len(), 1);

        store.remove(&TrackId::Episode(1), t0() + Duration::seconds(5));
        assert!(store.is_empty());
    }
}
