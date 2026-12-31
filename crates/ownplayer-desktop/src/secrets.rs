//! How the secrets in the settings file (the sign-in token, the P2P key) are
//! kept from other users of the machine, the way Chrome and Slack keep
//! theirs: one entry in the system's keychain ("OwnPlayer Safe Storage": the
//! macOS Keychain, the Windows Credential Manager, the Secret Service on
//! Linux) holds a random 256-bit master key, and each secret is sealed with
//! it (AES-256-GCM) before it goes into the file.
//!
//! The keychain is asked for the master key at most once per run, and not at
//! all until there is a secret to seal or to open.
//!
//! `OWNPLAYER_KEYCHAIN=mock` asks no keychain: the master key is a fixed,
//! well-known one. For a test run on a machine whose keychain would answer
//! with a prompt (an unsigned build meets one after every rebuild) or that
//! has none. What such a run seals, the next such run can open, and so can
//! anyone. Testing only.

use std::cell::OnceCell;

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit};
use anyhow::{Context, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ownplayer_desktop_client::settings::SecretProtector;

const SAFE_STORAGE_SERVICE: &str = "OwnPlayer Safe Storage";
const SAFE_STORAGE_USER: &str = "OwnPlayer";

/// The variable that, set to `mock`, replaces the keychain by a fixed key.
pub const KEYCHAIN_ENV: &str = "OWNPLAYER_KEYCHAIN";

/// The master key of a mock run.
const MOCK_KEY: [u8; 32] = *b"ownplayer mock keychain: no key!";

/// Marks a sealed value, and the format it is sealed in.
const SEALED_PREFIX: &str = "v1:";

/// Choose where the master key lives. Run once, before any secret is read.
pub fn init_keychain() -> anyhow::Result<()> {
    match std::env::var(KEYCHAIN_ENV).ok().as_deref() {
        None | Some("") => {}
        Some("mock") => {
            log::warn!(
                "{KEYCHAIN_ENV}=mock: secrets are sealed with a well-known key (testing only)"
            );
            keyring_core::set_default_store(
                keyring_core::mock::Store::new().context("cannot open the mock keychain")?,
            );
            keyring_core::Entry::new(SAFE_STORAGE_SERVICE, SAFE_STORAGE_USER)
                .and_then(|entry| entry.set_password(&BASE64.encode(MOCK_KEY)))
                .context("cannot fill the mock keychain")?;
            return Ok(());
        }
        Some(other) => anyhow::bail!("{KEYCHAIN_ENV} can only be `mock`, not `{other}`"),
    }
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new();
    #[cfg(windows)]
    let store = windows_native_keyring_store::Store::new();
    #[cfg(all(unix, not(target_os = "macos")))]
    let store = zbus_secret_service_keyring_store::Store::new();
    keyring_core::set_default_store(store.context("cannot open the system keychain")?);
    Ok(())
}

/// The master key: read from its keychain entry, or made and stored there on
/// first use.
fn safe_storage_key() -> anyhow::Result<[u8; 32]> {
    let entry = keyring_core::Entry::new(SAFE_STORAGE_SERVICE, SAFE_STORAGE_USER)
        .context("cannot open the Safe Storage keychain entry")?;
    match entry.get_password() {
        Ok(stored) => BASE64
            .decode(&stored)
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .ok_or_else(|| anyhow!("the {SAFE_STORAGE_SERVICE} entry is not a base64 32-byte key")),
        Err(keyring_core::Error::NoEntry) => {
            let key: [u8; 32] = rand::random();
            entry
                .set_password(&BASE64.encode(key))
                .context("cannot store the Safe Storage key in the keychain")?;
            Ok(key)
        }
        Err(error) => Err(error).context("cannot read the Safe Storage key from the keychain"),
    }
}

fn seal(master: &[u8; 32], value: &str) -> anyhow::Result<String> {
    let cipher = Aes256Gcm::new(master.into());
    let nonce: [u8; 12] = rand::random();
    let sealed = cipher
        .encrypt((&nonce).into(), value.as_bytes())
        .map_err(|_| anyhow!("cannot encrypt the secret"))?;
    Ok(format!(
        "{SEALED_PREFIX}{}",
        BASE64.encode([&nonce[..], &sealed].concat())
    ))
}

/// The value back, unless it is malformed or was sealed under another master
/// key (the keychain entry was lost and made anew).
fn open(master: &[u8; 32], stored: &str) -> Option<String> {
    let blob = BASE64.decode(stored.strip_prefix(SEALED_PREFIX)?).ok()?;
    let (nonce, sealed) = blob.split_first_chunk::<12>()?;
    let plain = Aes256Gcm::new(master.into())
        .decrypt(nonce.into(), sealed)
        .ok()?;
    String::from_utf8(plain).ok()
}

/// Seals secrets under the keychain's master key.
pub struct KeychainProtector {
    /// Set once the keychain has answered; `None` when it refused.
    master: OnceCell<Option<[u8; 32]>>,
    source: fn() -> anyhow::Result<[u8; 32]>,
}

impl KeychainProtector {
    /// [`init_keychain`] must have run.
    pub fn new() -> Self {
        Self {
            master: OnceCell::new(),
            source: safe_storage_key,
        }
    }

    /// The master key, asked for once. A refusal stands until the app is
    /// started again: the settings are written every few seconds while
    /// playing, and each write would bring the system's prompt back.
    fn master(&self) -> Option<[u8; 32]> {
        *self.master.get_or_init(|| {
            (self.source)()
                .inspect_err(|error| {
                    log::error!("The secrets cannot be stored or read: {error:#}");
                })
                .ok()
        })
    }
}

impl Default for KeychainProtector {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretProtector for KeychainProtector {
    fn protect(&self, value: &str) -> Option<String> {
        seal(&self.master()?, value).ok()
    }

    fn unprotect(&self, stored: &str) -> Option<String> {
        open(&self.master()?, stored)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn protector(source: fn() -> anyhow::Result<[u8; 32]>) -> KeychainProtector {
        KeychainProtector {
            master: OnceCell::new(),
            source,
        }
    }

    #[test]
    fn a_sealed_secret_opens_under_its_key_only() {
        let sealed = seal(&[7; 32], "secret-token").unwrap();

        assert!(!sealed.contains("secret-token"));
        assert_eq!(open(&[7; 32], &sealed).as_deref(), Some("secret-token"));
        assert_eq!(open(&[8; 32], &sealed), None);
        // Sealed twice, it is not the same text twice.
        assert_ne!(seal(&[7; 32], "secret-token").unwrap(), sealed);
    }

    #[test]
    fn what_is_not_a_sealed_secret_does_not_open() {
        for stored in ["", "secret-token", "v1:", "v1:not base64!", "v1:AAAA"] {
            assert_eq!(open(&[7; 32], stored), None, "{stored:?}");
        }
        let mut damaged = seal(&[7; 32], "secret-token").unwrap();
        damaged.insert(10, 'A');
        assert_eq!(open(&[7; 32], &damaged), None);
    }

    #[test]
    fn the_protector_seals_with_the_keychains_key() {
        let protector = protector(|| Ok([3; 32]));

        let stored = protector.protect("secret-token").unwrap();

        assert_eq!(open(&[3; 32], &stored).as_deref(), Some("secret-token"));
        assert_eq!(
            protector.unprotect(&stored).as_deref(),
            Some("secret-token")
        );
    }

    #[test]
    fn without_a_keychain_nothing_is_sealed_or_opened() {
        static ASKED: AtomicU32 = AtomicU32::new(0);
        let protector = protector(|| {
            ASKED.fetch_add(1, Ordering::Relaxed);
            Err(anyhow!("denied"))
        });

        assert_eq!(protector.protect("secret-token"), None);
        assert_eq!(protector.unprotect(&seal(&[3; 32], "x").unwrap()), None);
        // The user has said no: they are not asked again.
        assert_eq!(ASKED.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_mock_keychain_makes_a_key_and_gives_the_same_one_again() {
        keyring_core::set_default_store(keyring_core::mock::Store::new().unwrap());

        let key = safe_storage_key().unwrap();

        assert_eq!(safe_storage_key().unwrap(), key);
    }
}
