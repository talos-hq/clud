//! Credential fallback chain for API-key providers (#1891).
//!
//! The OS-native vault is preferred, but a headless Linux host (SSH, no
//! desktop session) usually has no Secret Service, or one whose login
//! collection stays locked because unlocking needs a GUI prompter. There the
//! vault reports `Unavailable` and clud used to be unusable. The chain is:
//!
//! 1. the native vault (read and write);
//! 2. an owner-only file under `~/.clud/credentials` (read and write), used
//!    only when the vault is unavailable or holds nothing;
//! 3. the provider's API-key environment variable (read only, never
//!    persisted).
//!
//! A working vault always wins, so desktop users see no change.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::provider_auth::{CredentialBackend, SecretStore, SecretStoreError};
use crate::sync::{Deadline, Mutex};

const BACKEND_STATE_BUDGET: Duration = Duration::from_millis(25);

/// `~/.clud/credentials`, or `None` when no home directory resolves.
pub fn default_credentials_dir() -> Option<PathBuf> {
    crate::home::user_home().map(|home| home.join(".clud").join("credentials"))
}

/// The vault-first credential chain. `V` is the native vault; tests inject a
/// fake that always reports `Unavailable`.
pub struct FallbackSecretStore<V> {
    vault: V,
    // Read only by tests, which assert each store's vault identity.
    #[cfg_attr(not(test), expect(dead_code, reason = "read by provider_auth tests"))]
    pub(crate) service: &'static str,
    #[cfg_attr(not(test), expect(dead_code, reason = "read by provider_auth tests"))]
    pub(crate) account: &'static str,
    file: Option<PathBuf>,
    env_var: Option<&'static str>,
    env_lookup: fn(&str) -> Option<String>,
    last: Mutex<CredentialBackend>,
}

impl<V: SecretStore> FallbackSecretStore<V> {
    pub fn from_parts(
        vault: V,
        service: &'static str,
        account: &'static str,
        file: Option<PathBuf>,
        env_var: Option<&'static str>,
    ) -> Self {
        Self {
            vault,
            service,
            account,
            file,
            env_var,
            env_lookup: |name| std::env::var(name).ok(),
            last: Mutex::new(CredentialBackend::NativeVault),
        }
    }

    #[cfg(test)]
    fn with_env_lookup(mut self, lookup: fn(&str) -> Option<String>) -> Self {
        self.env_lookup = lookup;
        self
    }

    fn record(&self, backend: CredentialBackend) {
        if let Ok(mut last) = self
            .last
            .lock_for(Deadline::after(BACKEND_STATE_BUDGET), BACKEND_STATE_BUDGET)
        {
            *last = backend;
        }
    }

    fn env_value(&self) -> Option<String> {
        let value = (self.env_lookup)(self.env_var?)?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    }
}

impl<V: SecretStore> SecretStore for FallbackSecretStore<V> {
    fn get(&self) -> Result<Option<String>, SecretStoreError> {
        let vault_unavailable = match self.vault.get() {
            Ok(Some(secret)) => {
                if let Some(path) = &self.file {
                    write_vault_marker(path);
                }
                self.record(CredentialBackend::NativeVault);
                return Ok(Some(secret));
            }
            Ok(None) => {
                if let Some(path) = &self.file {
                    remove_vault_marker(path);
                }
                false
            }
            Err(SecretStoreError::Unavailable) => true,
            Err(error) => return Err(error),
        };
        if let Some(path) = &self.file {
            match read_file(path) {
                Ok(Some(secret)) => {
                    self.record(CredentialBackend::File);
                    return Ok(Some(secret));
                }
                Ok(None) => {}
                Err(error) => {
                    if error == SecretStoreError::InsecureFile {
                        self.record(CredentialBackend::File);
                    }
                    return Err(error);
                }
            }
        }
        if let Some(secret) = self.env_value() {
            self.record(CredentialBackend::Env);
            return Ok(Some(secret));
        }
        // When a key was previously recorded in the native vault (`.vault-present`
        // marker) or there is no file fallback, an unavailable vault must surface
        // as `Unavailable` rather than masquerading as unconfigured (#3527).
        // On a fresh headless host with no marker, "nothing stored" is the truth
        // and `clud auth login` will use the fallback file (#1891).
        if vault_unavailable {
            self.record(CredentialBackend::NativeVault);
            let vault_recorded = self.file.as_deref().is_some_and(vault_marker_exists);
            if self.file.is_none() || vault_recorded {
                return Err(SecretStoreError::Unavailable);
            }
        }
        // Nothing stored anywhere: report the preferred store.
        self.record(CredentialBackend::NativeVault);
        Ok(None)
    }

    fn set(&self, secret: &str) -> Result<(), SecretStoreError> {
        match self.vault.set(secret) {
            Ok(()) => {
                // A key stored while the vault was locked must not shadow it.
                if let Some(path) = &self.file {
                    remove_file(path).map_err(|_| SecretStoreError::CleanupFailed)?;
                    write_vault_marker(path);
                }
                self.record(CredentialBackend::NativeVault);
                Ok(())
            }
            Err(SecretStoreError::Unavailable) => {
                let path = self.file.as_deref().ok_or(SecretStoreError::Unavailable)?;
                write_file(path, secret)?;
                self.record(CredentialBackend::File);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    fn delete(&self) -> Result<(), SecretStoreError> {
        let vault = self.vault.delete();
        let Some(path) = &self.file else {
            return vault;
        };
        remove_file(path).map_err(|_| SecretStoreError::CleanupFailed)?;
        if vault.is_ok() {
            remove_vault_marker(path);
        }
        vault
    }

    fn backend(&self) -> CredentialBackend {
        self.last
            .lock_for(Deadline::after(BACKEND_STATE_BUDGET), BACKEND_STATE_BUDGET)
            .map_or(CredentialBackend::NativeVault, |last| *last)
    }
}

fn vault_marker_path(path: &Path) -> PathBuf {
    path.with_extension("vault-present")
}

fn vault_marker_exists(path: &Path) -> bool {
    vault_marker_path(path).is_file()
}

/// Best-effort non-secret marker recording that a credential lives in the
/// native OS vault (#3527). Never stores any secret bytes.
fn write_vault_marker(path: &Path) {
    let marker = vault_marker_path(path);
    if marker.is_file() {
        return;
    }
    if let Some(dir) = marker.parent() {
        if crate::platform::credential_file::create_dir(dir).is_err() {
            return;
        }
    }
    let _ = crate::fs_private::write_private_atomic(&marker, b"1\n");
}

fn remove_vault_marker(path: &Path) {
    let _ = remove_file(&vault_marker_path(path));
}

fn read_file(path: &Path) -> Result<Option<String>, SecretStoreError> {
    match crate::platform::credential_file::read(path) {
        Ok(secret) => {
            let secret = secret.trim().to_string();
            Ok((!secret.is_empty()).then_some(secret))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(SecretStoreError::InsecureFile)
        }
        Err(_) => Err(SecretStoreError::Unavailable),
    }
}

fn write_file(path: &Path, secret: &str) -> Result<(), SecretStoreError> {
    if let Some(dir) = path.parent() {
        crate::platform::credential_file::create_dir(dir)
            .map_err(|_| SecretStoreError::Unavailable)?;
    }
    crate::fs_private::write_private_atomic(path, secret.as_bytes())
        .map_err(|_| SecretStoreError::Unavailable)
}

fn remove_file(path: &Path) -> Result<(), SecretStoreError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(SecretStoreError::Unavailable),
    }
}

#[cfg(test)]
#[path = "credential_chain_tests.rs"]
mod tests;
