//! How the window learns that something it shows has changed.

use std::cell::{Cell, RefCell};

use tokio::sync::watch;

/// Counts changes. Whoever shows the state waits on [`Changes::subscribe`]
/// and reads the state again; several changes made in a row are one wake-up.
#[derive(Clone)]
pub struct Changes(watch::Sender<u64>);

impl Changes {
    pub fn new() -> Self {
        Self(watch::Sender::new(0))
    }

    pub fn touch(&self) {
        self.0.send_modify(|count| *count += 1);
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.subscribe()
    }

    /// Give `cell` a new value, and count a change when it differs. Returns
    /// whether it did.
    pub fn set<T: Copy + PartialEq>(&self, cell: &Cell<T>, value: T) -> bool {
        if cell.get() == value {
            return false;
        }
        cell.set(value);
        self.touch();
        true
    }

    /// As [`Self::set`], for a value that is not `Copy`.
    pub fn replace<T: PartialEq>(&self, cell: &RefCell<T>, value: T) -> bool {
        if *cell.borrow() == value {
            return false;
        }
        *cell.borrow_mut() = value;
        self.touch();
        true
    }
}

impl Default for Changes {
    fn default() -> Self {
        Self::new()
    }
}
