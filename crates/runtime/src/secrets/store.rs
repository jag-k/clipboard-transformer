//! Application-local secret storage behind `secret://os/<name>`.
//!
//! New secrets go to the operating system credential store: the login
//! Keychain on macOS, Credential Manager on Windows, and the Secret Service on
//! Linux. When no store is reachable (a Linux session without a Secret Service
//! daemon, or a Flatpak sandbox without access to one), secrets go to a
//! versioned JSON file readable only by the user, and every write reports that
//! fallback so it is never silent.
//!
//! A separate index records which names exist, in which backend, and when they
//! changed. It holds no values; it exists because credential stores cannot
//! list an application's entries portably, and `secrets list` must never read
//! a value to answer.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use keyring_core::{CredentialStore, Entry};
use serde::{Deserialize, Serialize};

use super::{validate_secret_name, SecretError, SecretErrorKind, SecretValue};

/// Credential-store service name shared by every application-local secret.
const SERVICE: &str = crate::APP_USER_MODEL_ID;
/// Account prefix that keeps application-local secrets apart from future
/// host-managed plugin credentials in the same store.
const ACCOUNT_PREFIX: &str = "os/";
const FILE_VERSION: u32 = 1;
const INDEX_FILE: &str = "index.json";
const FALLBACK_FILE: &str = "fallback.json";

/// Where a secret is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SecretBackend {
    MacosKeychain,
    WindowsCredentialManager,
    SecretService,
    /// The permission-restricted JSON fallback in the state directory.
    File,
}

impl SecretBackend {
    pub fn is_native(self) -> bool {
        self != Self::File
    }
}

impl fmt::Display for SecretBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MacosKeychain => "macOS Keychain",
            Self::WindowsCredentialManager => "Windows Credential Manager",
            Self::SecretService => "Secret Service",
            Self::File => "unencrypted file",
        })
    }
}

/// Metadata about one stored secret. It never contains the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSecret {
    pub name: String,
    pub backend: SecretBackend,
    pub updated_at_unix: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct IndexFile {
    version: u32,
    #[serde(default)]
    secrets: BTreeMap<String, IndexEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IndexEntry {
    backend: SecretBackend,
    updated_at: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct FallbackFile {
    version: u32,
    #[serde(default)]
    secrets: BTreeMap<String, String>,
}

impl Drop for FallbackFile {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        for value in self.secrets.values_mut() {
            value.zeroize();
        }
    }
}

struct NativeStore {
    backend: SecretBackend,
    store: Arc<CredentialStore>,
}

/// The `secret://os/` provider's storage.
pub struct LocalSecretStore {
    native: Option<NativeStore>,
    dir: PathBuf,
}

impl LocalSecretStore {
    /// Opens the store for a state directory, connecting to the platform
    /// credential store when one is reachable.
    pub fn open(state_dir: &Path) -> Self {
        Self {
            native: open_native_store(),
            dir: secrets_dir(state_dir),
        }
    }

    /// Opens a store that only uses the file fallback, for tests and for
    /// hosts that must not touch the user's credential store.
    pub fn file_only(state_dir: &Path) -> Self {
        Self {
            native: None,
            dir: secrets_dir(state_dir),
        }
    }

    /// Where `set` stores new secrets.
    pub fn backend(&self) -> SecretBackend {
        self.native
            .as_ref()
            .map_or(SecretBackend::File, |native| native.backend)
    }

    pub fn get(&self, name: &str) -> Result<Option<SecretValue>, SecretError> {
        validate_secret_name(name)?;
        if let Some(native) = &self.native {
            match entry(native, name)?.get_password() {
                Ok(value) => return Ok(Some(SecretValue::new(value))),
                Err(keyring_core::Error::NoEntry) => {}
                Err(error) => return Err(store_error(native.backend, &error)),
            }
        }
        // A secret written while the native store was unreachable stays in
        // the fallback file until it is set again.
        let mut fallback = self.read_fallback()?;
        Ok(fallback.secrets.remove(name).map(SecretValue::new))
    }

    /// Stores a secret and returns the backend that now holds it.
    pub fn set(&self, name: &str, value: &SecretValue) -> Result<SecretBackend, SecretError> {
        validate_secret_name(name)?;
        let backend = match &self.native {
            Some(native) => {
                entry(native, name)?
                    .set_password(value.expose())
                    .map_err(|error| store_error(native.backend, &error))?;
                self.remove_from_fallback(name)?;
                native.backend
            }
            None => {
                let mut fallback = self.read_fallback()?;
                fallback
                    .secrets
                    .insert(name.to_owned(), value.expose().to_owned());
                self.write_fallback(&fallback)?;
                SecretBackend::File
            }
        };
        let mut index = self.read_index()?;
        index.secrets.insert(
            name.to_owned(),
            IndexEntry {
                backend,
                updated_at: unix_now(),
            },
        );
        self.write_index(&index)?;
        Ok(backend)
    }

    /// Deletes a secret from every backend. Returns whether one existed.
    pub fn delete(&self, name: &str) -> Result<bool, SecretError> {
        validate_secret_name(name)?;
        let mut existed = false;
        if let Some(native) = &self.native {
            match entry(native, name)?.delete_credential() {
                Ok(()) => existed = true,
                Err(keyring_core::Error::NoEntry) => {}
                Err(error) => return Err(store_error(native.backend, &error)),
            }
        }
        existed |= self.remove_from_fallback(name)?;
        let mut index = self.read_index()?;
        existed |= index.secrets.remove(name).is_some();
        self.write_index(&index)?;
        Ok(existed)
    }

    /// Lists stored secret names without reading any value.
    pub fn list(&self) -> Result<Vec<StoredSecret>, SecretError> {
        Ok(self
            .read_index()?
            .secrets
            .into_iter()
            .map(|(name, entry)| StoredSecret {
                name,
                backend: entry.backend,
                updated_at_unix: entry.updated_at,
            })
            .collect())
    }

    fn remove_from_fallback(&self, name: &str) -> Result<bool, SecretError> {
        let mut fallback = self.read_fallback()?;
        if fallback.secrets.remove(name).is_none() {
            return Ok(false);
        }
        self.write_fallback(&fallback)?;
        Ok(true)
    }

    fn read_index(&self) -> Result<IndexFile, SecretError> {
        read_versioned(&self.dir.join(INDEX_FILE)).map(|index: Option<IndexFile>| {
            index.unwrap_or(IndexFile {
                version: FILE_VERSION,
                secrets: BTreeMap::new(),
            })
        })
    }

    fn write_index(&self, index: &IndexFile) -> Result<(), SecretError> {
        write_private_json(&self.dir, INDEX_FILE, index)
    }

    fn read_fallback(&self) -> Result<FallbackFile, SecretError> {
        read_versioned(&self.dir.join(FALLBACK_FILE)).map(|file: Option<FallbackFile>| {
            file.unwrap_or(FallbackFile {
                version: FILE_VERSION,
                secrets: BTreeMap::new(),
            })
        })
    }

    fn write_fallback(&self, file: &FallbackFile) -> Result<(), SecretError> {
        if file.secrets.is_empty() {
            return match fs::remove_file(self.dir.join(FALLBACK_FILE)) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(file_error()),
            };
        }
        write_private_json(&self.dir, FALLBACK_FILE, file)
    }
}

fn secrets_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("secrets")
}

fn entry(native: &NativeStore, name: &str) -> Result<Entry, SecretError> {
    Entry::new_in_store(&native.store, SERVICE, &format!("{ACCOUNT_PREFIX}{name}"))
        .map_err(|error| store_error(native.backend, &error))
}

fn store_error(backend: SecretBackend, error: &keyring_core::Error) -> SecretError {
    // Platform error text is not shown: it can echo store attributes. The
    // category and the store name are enough to act on.
    let kind = match error {
        keyring_core::Error::NoStorageAccess(_) => SecretErrorKind::StoreUnavailable,
        _ => SecretErrorKind::StoreFailure,
    };
    SecretError::with_context(kind, backend.to_string())
}

fn file_error() -> SecretError {
    SecretError::with_context(
        SecretErrorKind::StoreFailure,
        SecretBackend::File.to_string(),
    )
}

fn read_versioned<T>(path: &Path) -> Result<Option<T>, SecretError>
where
    T: for<'de> Deserialize<'de> + Versioned,
{
    let bytes = match fs::read(path) {
        Ok(bytes) => zeroize::Zeroizing::new(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(file_error()),
    };
    let value: T = serde_json::from_slice(&bytes).map_err(|_| file_error())?;
    if value.version() != FILE_VERSION {
        return Err(SecretError::with_context(
            SecretErrorKind::StoreFailure,
            format!("unsupported secret file version {}", value.version()),
        ));
    }
    Ok(Some(value))
}

trait Versioned {
    fn version(&self) -> u32;
}

impl Versioned for IndexFile {
    fn version(&self) -> u32 {
        self.version
    }
}

impl Versioned for FallbackFile {
    fn version(&self) -> u32 {
        self.version
    }
}

/// Writes JSON through a temporary file that is private from creation, then
/// atomically replaces the destination.
fn write_private_json(dir: &Path, name: &str, value: &impl Serialize) -> Result<(), SecretError> {
    fs::create_dir_all(dir).map_err(|_| file_error())?;
    let bytes =
        zeroize::Zeroizing::new(serde_json::to_vec_pretty(value).map_err(|_| file_error())?);
    // tempfile creates the file with mode 0600 on Unix and in the user's own
    // directory on Windows, so the value is never briefly world-readable.
    let mut temporary = tempfile::NamedTempFile::new_in(dir).map_err(|_| file_error())?;
    temporary.write_all(&bytes).map_err(|_| file_error())?;
    temporary.as_file().sync_all().map_err(|_| file_error())?;
    temporary
        .persist(dir.join(name))
        .map_err(|_| file_error())?;
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(target_os = "macos")]
fn open_native_store() -> Option<NativeStore> {
    let store = apple_native_keyring_store::keychain::Store::new().ok()?;
    Some(NativeStore {
        backend: SecretBackend::MacosKeychain,
        store,
    })
}

#[cfg(target_os = "windows")]
fn open_native_store() -> Option<NativeStore> {
    let store = windows_native_keyring_store::Store::new().ok()?;
    Some(NativeStore {
        backend: SecretBackend::WindowsCredentialManager,
        store,
    })
}

#[cfg(target_os = "linux")]
fn open_native_store() -> Option<NativeStore> {
    // Connecting fails fast when no Secret Service is reachable, including
    // inside a Flatpak sandbox that was not granted access to one.
    let store = zbus_secret_service_keyring_store::Store::new().ok()?;
    Some(NativeStore {
        backend: SecretBackend::SecretService,
        store,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn open_native_store() -> Option<NativeStore> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> SecretValue {
        SecretValue::new(text.to_owned())
    }

    #[test]
    fn file_store_round_trips_and_lists_names_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalSecretStore::file_only(dir.path());
        assert_eq!(store.backend(), SecretBackend::File);
        assert_eq!(store.get("token").unwrap(), None);

        assert_eq!(
            store.set("token", &value("s3cret")).unwrap(),
            SecretBackend::File
        );
        assert_eq!(store.get("token").unwrap(), Some(value("s3cret")));
        store.set("token", &value("rotated")).unwrap();
        assert_eq!(store.get("token").unwrap(), Some(value("rotated")));

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "token");
        assert_eq!(listed[0].backend, SecretBackend::File);
        let index = fs::read_to_string(dir.path().join("secrets").join(INDEX_FILE)).unwrap();
        assert!(!index.contains("rotated"));

        assert!(store.delete("token").unwrap());
        assert!(!store.delete("token").unwrap());
        assert_eq!(store.get("token").unwrap(), None);
        assert!(store.list().unwrap().is_empty());
        assert!(!dir.path().join("secrets").join(FALLBACK_FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn fallback_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = LocalSecretStore::file_only(dir.path());
        store.set("token", &value("s3cret")).unwrap();
        let mode = fs::metadata(dir.path().join("secrets").join(FALLBACK_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "mode {mode:o}");
    }

    #[test]
    fn invalid_names_are_rejected_before_touching_storage() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalSecretStore::file_only(dir.path());
        let error = store.set("../escape", &value("x")).unwrap_err();
        assert_eq!(error.kind, SecretErrorKind::InvalidName);
        assert!(!dir.path().join("secrets").exists());
    }

    #[test]
    fn unsupported_file_versions_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = dir.path().join("secrets");
        fs::create_dir_all(&secrets).unwrap();
        fs::write(secrets.join(FALLBACK_FILE), r#"{"version":2,"secrets":{}}"#).unwrap();
        let store = LocalSecretStore::file_only(dir.path());
        assert_eq!(
            store.get("token").unwrap_err().kind,
            SecretErrorKind::StoreFailure
        );
    }
}
