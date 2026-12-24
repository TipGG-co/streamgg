//! Secrets (TipGG tokens, stream keys) in the OS keychain: Windows Credential Manager or macOS Keychain.
//!
//! Every secret is stored under the app's service name with `name` as the account. Errors never carry
//! secret material: keychain errors that could contain stored bytes are mapped to payload-free variants.

use std::sync::Arc;

use keyring_core::{CredentialStore, Entry, Error};

/// The app's bundle id, used as the keychain service so every StreamGG secret is grouped together.
const SERVICE: &str = "co.streamgg.desktop";

#[derive(Debug, thiserror::Error)]
pub enum KeychainError {
    /// This platform has no supported keychain.
    #[error("the OS keychain is not available")]
    Unavailable,
    /// The keychain is locked or the user denied access.
    #[error("the OS keychain denied access")]
    Denied,
    /// The name is empty or too long for the platform.
    #[error("invalid keychain entry name")]
    InvalidName,
    /// Any other keychain failure.
    #[error("the OS keychain failed")]
    Failed,
}

pub fn set_secret(name: &str, value: &str) -> Result<(), KeychainError> {
    entry(name)?.set_password(value).map_err(map_error)
}

/// The secret stored under `name`, or `None` if there is none.
pub fn get_secret(name: &str) -> Result<Option<String>, KeychainError> {
    match entry(name)?.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(Error::NoEntry) => Ok(None),
        Err(error) => Err(map_error(error)),
    }
}

/// Deletes the secret stored under `name`. Deleting a missing secret succeeds.
pub fn delete_secret(name: &str) -> Result<(), KeychainError> {
    match entry(name)?.delete_credential() {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(error) => Err(map_error(error)),
    }
}

fn entry(name: &str) -> Result<Entry, KeychainError> {
    if name.is_empty() {
        return Err(KeychainError::InvalidName);
    }
    Entry::new_in_store(&store()?, SERVICE, name).map_err(map_error)
}

/// The platform store, opened once.
#[cfg(not(test))]
fn store() -> Result<Arc<CredentialStore>, KeychainError> {
    static STORE: std::sync::OnceLock<Option<Arc<CredentialStore>>> = std::sync::OnceLock::new();
    STORE
        .get_or_init(open_store)
        .clone()
        .ok_or(KeychainError::Unavailable)
}

/// Tests get an in-memory store, one per thread: each test runs on a thread of its own, so tests that
/// run at once never see each other's secrets (every in-memory settings store names its first
/// destination's key `stream-key.1`), and none touches the real keychain.
#[cfg(test)]
fn store() -> Result<Arc<CredentialStore>, KeychainError> {
    thread_local! {
        static STORE: Option<Arc<CredentialStore>> = keyring_core::mock::Store::new().ok().map(|store| -> Arc<CredentialStore> { store });
    }
    STORE.with(Clone::clone).ok_or(KeychainError::Unavailable)
}

#[cfg(all(not(test), target_os = "macos"))]
fn open_store() -> Option<Arc<CredentialStore>> {
    let store: Arc<CredentialStore> = apple_native_keyring_store::keychain::Store::new().ok()?;
    Some(store)
}

#[cfg(all(not(test), target_os = "windows"))]
fn open_store() -> Option<Arc<CredentialStore>> {
    let store: Arc<CredentialStore> = windows_native_keyring_store::Store::new().ok()?;
    Some(store)
}

#[cfg(all(not(test), not(any(target_os = "macos", target_os = "windows"))))]
fn open_store() -> Option<Arc<CredentialStore>> {
    None
}

/// Drops whatever payload the keychain error carries; `BadEncoding` and `BadDataFormat` hold the stored bytes.
fn map_error(error: Error) -> KeychainError {
    match error {
        Error::NoStorageAccess(_) => KeychainError::Denied,
        Error::TooLong(..) | Error::Invalid(..) => KeychainError::InvalidName,
        Error::NoDefaultStore => KeychainError::Unavailable,
        _ => KeychainError::Failed,
    }
}

/// Makes the next keychain call on `name` fail as a keychain that refuses access does.
#[cfg(test)]
pub fn fail_next(name: &str) {
    entry(name)
        .expect("test keychain entry")
        .as_any()
        .downcast_ref::<keyring_core::mock::Cred>()
        .expect("the test store is the mock")
        .set_error(Error::NoStorageAccess("refused".into()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_delete_round_trip() {
        let name = "test.keychain.round-trip";
        assert_eq!(get_secret(name).unwrap(), None);

        set_secret(name, "s3cret").unwrap();
        assert_eq!(get_secret(name).unwrap().as_deref(), Some("s3cret"));

        set_secret(name, "rotated").unwrap();
        assert_eq!(get_secret(name).unwrap().as_deref(), Some("rotated"));

        delete_secret(name).unwrap();
        assert_eq!(get_secret(name).unwrap(), None);
        delete_secret(name).expect("deleting a missing secret succeeds");
    }

    #[test]
    fn empty_name_is_rejected() {
        assert!(matches!(
            set_secret("", "x"),
            Err(KeychainError::InvalidName)
        ));
    }

    #[test]
    fn errors_never_carry_secret_bytes() {
        let error = map_error(Error::BadEncoding(b"leaked".to_vec()));
        assert!(!format!("{error:?} {error}").contains("leaked"));
    }
}
