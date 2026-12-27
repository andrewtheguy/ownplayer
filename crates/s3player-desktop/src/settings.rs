//! The small values the app keeps between runs, by key.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub trait SettingsStore {
    fn get(&self, key: &str) -> Option<String>;

    /// Store `value`, or remove the key when it is `None`.
    fn set(&self, key: &str, value: Option<&str>);
}

/// Hides a value kept on disk from other users of the machine.
pub trait SecretProtector {
    /// The value as it is stored, or `None` when it cannot be hidden now (the
    /// system's keychain refuses).
    fn protect(&self, value: &str) -> Option<String>;

    /// The value back, or `None` when it cannot be read (another user's,
    /// damaged, or the keychain refuses).
    fn unprotect(&self, stored: &str) -> Option<String>;
}

/// Settings in one JSON file. Values under the secret keys are passed through
/// the protector on their way to and from the file.
pub struct JsonFileSettings {
    path: PathBuf,
    protector: Option<Box<dyn SecretProtector>>,
    secret_keys: HashSet<String>,
    values: RefCell<BTreeMap<String, String>>,
    /// Secrets of the file that could not be read, as they are stored: they
    /// go back into the file as they are until their key is set anew, so
    /// that a keychain that refuses for one run costs no sign-in.
    unreadable: RefCell<BTreeMap<String, String>>,
}

impl JsonFileSettings {
    /// A file that is missing or damaged is an empty store.
    pub fn new(
        path: impl Into<PathBuf>,
        protector: Option<Box<dyn SecretProtector>>,
        secret_keys: &[&str],
    ) -> Self {
        let path = path.into();
        let stored: BTreeMap<String, String> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let secret_keys: HashSet<String> =
            secret_keys.iter().map(|key| (*key).to_owned()).collect();
        let mut values = BTreeMap::new();
        let mut unreadable = BTreeMap::new();
        for (key, stored) in stored {
            match protector.as_deref().filter(|_| secret_keys.contains(&key)) {
                None => values.insert(key, stored),
                Some(protector) => match protector.unprotect(&stored) {
                    Some(value) => values.insert(key, value),
                    None => unreadable.insert(key, stored),
                },
            };
        }
        Self {
            path,
            protector,
            secret_keys,
            values: RefCell::new(values),
            unreadable: RefCell::new(unreadable),
        }
    }

    /// The values as the file holds them. A secret that cannot be hidden is
    /// left out: it is kept for this run only.
    fn stored(&self) -> BTreeMap<String, String> {
        let mut stored = self.unreadable.borrow().clone();
        for (key, value) in &*self.values.borrow() {
            match self
                .protector
                .as_deref()
                .filter(|_| self.secret_keys.contains(key))
            {
                None => stored.insert(key.clone(), value.clone()),
                Some(protector) => match protector.protect(value) {
                    Some(hidden) => stored.insert(key.clone(), hidden),
                    None => None,
                },
            };
        }
        stored
    }
}

impl SettingsStore for JsonFileSettings {
    fn get(&self, key: &str) -> Option<String> {
        self.values.borrow().get(key).cloned()
    }

    fn set(&self, key: &str, value: Option<&str>) {
        let forgotten = self.unreadable.borrow_mut().remove(key).is_some();
        match value {
            None => {
                if self.values.borrow_mut().remove(key).is_none() && !forgotten {
                    return;
                }
            }
            Some(value) => {
                self.values
                    .borrow_mut()
                    .insert(key.to_owned(), value.to_owned());
            }
        }
        // A write that fails is not reported: the values are kept in memory
        // and the next change writes them all again. A caller has no use for
        // the failure: the value is set for this run, and what it was doing
        // (a progress save, a sign-in, a sign-out) goes on.
        if let Ok(json) = serde_json::to_vec(&self.stored()) {
            let _ = atomic_write(&self.path, &json);
        }
    }
}

/// Settings given for one run, as launch arguments: `-auth.mode p2p
/// -auth.token …`. They are read before what is stored and are never stored
/// themselves; setting or removing a key in the app ends its override, so
/// that signing out, or in again, works as usual.
///
/// For testing only, and no isolation: the rest of the data directory (the
/// last episode and its file, the queued progress, the player session) stays
/// in use, whichever server the arguments name. A run against another server
/// needs a data directory of its own, [`crate::paths::DATA_DIR_ENV`].
pub struct LaunchSettings {
    stored: Rc<dyn SettingsStore>,
    overrides: RefCell<HashMap<String, String>>,
}

impl LaunchSettings {
    pub fn new(stored: Rc<dyn SettingsStore>, arguments: &[String]) -> Self {
        Self {
            stored,
            overrides: RefCell::new(parse_launch_arguments(arguments)),
        }
    }
}

impl SettingsStore for LaunchSettings {
    fn get(&self, key: &str) -> Option<String> {
        if let Some(value) = self.overrides.borrow().get(key) {
            return Some(value.clone());
        }
        self.stored.get(key)
    }

    fn set(&self, key: &str, value: Option<&str>) {
        self.overrides.borrow_mut().remove(key);
        self.stored.set(key, value);
    }
}

/// Pairs of `-key value`; anything else is skipped.
fn parse_launch_arguments(arguments: &[String]) -> HashMap<String, String> {
    let mut result = HashMap::new();
    let mut i = 0;
    while i + 1 < arguments.len() {
        let name = &arguments[i];
        match name.strip_prefix('-') {
            Some(key) if !key.is_empty() && !key.starts_with('-') => {
                result.insert(key.to_owned(), arguments[i + 1].clone());
                i += 2;
            }
            _ => i += 1,
        }
    }
    result
}

/// Write a file so that a crash leaves the old one or the new one, never half.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(directory) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(directory)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::keys;
    use crate::testing::MemorySettings;

    struct Reverser;

    impl SecretProtector for Reverser {
        fn protect(&self, value: &str) -> Option<String> {
            Some(value.chars().rev().collect())
        }

        fn unprotect(&self, stored: &str) -> Option<String> {
            Some(stored.chars().rev().collect())
        }
    }

    fn protected(path: &Path) -> JsonFileSettings {
        JsonFileSettings::new(path, Some(Box::new(Reverser)), keys::SECRETS)
    }

    #[test]
    fn values_survive_a_reopen_and_secrets_are_not_stored_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let store = protected(&path);

        store.set(keys::HOST, Some("http://localhost:8010/"));
        store.set(keys::TOKEN, Some("secret-token"));

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("http://localhost:8010/"));
        assert!(!text.contains("secret-token"));

        let reopened = protected(&path);
        assert_eq!(reopened.get(keys::TOKEN).as_deref(), Some("secret-token"));

        reopened.set(keys::TOKEN, None);
        assert_eq!(protected(&path).get(keys::TOKEN), None);
    }

    /// A keychain that refuses.
    struct Locked;

    impl SecretProtector for Locked {
        fn protect(&self, _value: &str) -> Option<String> {
            None
        }

        fn unprotect(&self, _stored: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn a_secret_that_cannot_be_read_stays_in_the_file_until_it_is_set_anew() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        protected(&path).set(keys::TOKEN, Some("secret-token"));
        let locked = || JsonFileSettings::new(&path, Some(Box::new(Locked)), keys::SECRETS);

        // Unreadable for this run, and a secret set meanwhile is not stored.
        let store = locked();
        assert_eq!(store.get(keys::TOKEN), None);
        store.set(keys::HOST, Some("http://localhost:8010/"));
        store.set(keys::P2P_SECRET_KEY, Some("p2p-secret"));
        assert_eq!(
            store.get(keys::P2P_SECRET_KEY).as_deref(),
            Some("p2p-secret")
        );
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("p2p-secret")
        );

        // The next run, with the keychain back, reads the first one.
        let reopened = protected(&path);
        assert_eq!(reopened.get(keys::TOKEN).as_deref(), Some("secret-token"));
        assert_eq!(reopened.get(keys::P2P_SECRET_KEY), None);

        // Signing out forgets it even while it cannot be read.
        locked().set(keys::TOKEN, None);
        assert_eq!(protected(&path).get(keys::TOKEN), None);
    }

    #[test]
    fn a_damaged_file_is_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{not json").unwrap();

        assert_eq!(
            JsonFileSettings::new(&path, None, &[]).get("anything"),
            None
        );
    }

    #[test]
    fn a_write_that_fails_keeps_the_value_for_this_run_and_the_next_write_stores_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        // A folder where the file belongs: no write gets through.
        std::fs::create_dir(&path).unwrap();
        let store = JsonFileSettings::new(&path, None, &[]);

        store.set("first", Some("1"));
        assert_eq!(store.get("first").as_deref(), Some("1"));

        std::fs::remove_dir(&path).unwrap();
        store.set("second", Some("2"));
        let reopened = JsonFileSettings::new(&path, None, &[]);
        assert_eq!(reopened.get("first").as_deref(), Some("1"));
        assert_eq!(reopened.get("second").as_deref(), Some("2"));
    }

    #[test]
    fn launch_arguments_are_read_first_and_never_stored() {
        let stored = Rc::new(MemorySettings::default());
        stored.set("auth.mode", Some("url"));
        let arguments = [
            "-auth.mode",
            "p2p",
            "-auth.token",
            "from-args",
            "--flag",
            "stray",
        ]
        .map(str::to_owned);
        let settings = LaunchSettings::new(stored.clone(), &arguments);

        assert_eq!(settings.get("auth.mode").as_deref(), Some("p2p"));
        assert_eq!(settings.get("auth.token").as_deref(), Some("from-args"));
        assert_eq!(stored.get("auth.mode").as_deref(), Some("url"));
        assert_eq!(stored.get("auth.token"), None);
        assert_eq!(settings.get("flag"), None);

        // Signing out in the app ends the override.
        settings.set("auth.token", None);
        assert_eq!(settings.get("auth.token"), None);
    }
}
