use std::sync::Mutex;

use super::*;

/// A native vault that is never usable: a headless host with no unlocked
/// Secret Service (#1891).
struct LockedVault;

impl SecretStore for LockedVault {
    fn get(&self) -> Result<Option<String>, SecretStoreError> {
        Err(SecretStoreError::Unavailable)
    }
    fn set(&self, _secret: &str) -> Result<(), SecretStoreError> {
        Err(SecretStoreError::Unavailable)
    }
    fn delete(&self) -> Result<(), SecretStoreError> {
        Err(SecretStoreError::Unavailable)
    }
}

#[derive(Default)]
struct WorkingVault(Mutex<Option<String>>);

impl SecretStore for WorkingVault {
    fn get(&self) -> Result<Option<String>, SecretStoreError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn set(&self, secret: &str) -> Result<(), SecretStoreError> {
        *self.0.lock().unwrap() = Some(secret.to_string());
        Ok(())
    }
    fn delete(&self) -> Result<(), SecretStoreError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

const KEY: &str = "sk-or-v1-0123456789abcdef";

fn no_env(_: &str) -> Option<String> {
    None
}

fn env_has_key(name: &str) -> Option<String> {
    (name == "OPENROUTER_API_KEY").then(|| KEY.to_string())
}

fn chain<V: SecretStore>(
    vault: V,
    dir: &kernal_api::platform::fs::TemporaryDirectory,
    lookup: fn(&str) -> Option<String>,
) -> FallbackSecretStore<V> {
    FallbackSecretStore::from_parts(
        vault,
        "clud.openrouter",
        "api-key-v1",
        Some(dir.path().join("credentials").join("openrouter.secret")),
        Some("OPENROUTER_API_KEY"),
    )
    .with_env_lookup(lookup)
}

#[test]
fn locked_vault_without_a_fallback_still_fails_as_before() {
    let store = FallbackSecretStore::from_parts(LockedVault, "s", "a", None, None);
    assert_eq!(store.get(), Err(SecretStoreError::Unavailable));
    assert_eq!(store.set(KEY), Err(SecretStoreError::Unavailable));
}

#[test]
fn locked_vault_login_status_and_launch_use_the_file() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let store = chain(LockedVault, &dir, no_env);
    assert_eq!(store.get(), Ok(None), "nothing stored is not an error");
    store.set(KEY).unwrap();
    assert_eq!(store.backend(), CredentialBackend::File);
    let fresh = chain(LockedVault, &dir, no_env);
    assert_eq!(fresh.get().unwrap().as_deref(), Some(KEY));
    assert_eq!(fresh.backend(), CredentialBackend::File);
    assert_eq!(fresh.delete(), Err(SecretStoreError::Unavailable));
    assert_eq!(fresh.get(), Ok(None));
}

#[test]
fn env_var_is_a_read_only_last_resort() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let store = chain(LockedVault, &dir, env_has_key);
    assert_eq!(store.get().unwrap().as_deref(), Some(KEY));
    assert_eq!(store.backend(), CredentialBackend::Env);
    assert!(
        !dir.path().join("credentials").exists(),
        "an env key is never written to disk"
    );
}

#[test]
fn a_working_vault_wins_and_clears_a_stale_file() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    chain(LockedVault, &dir, no_env)
        .set("sk-or-v1-stalestalestale")
        .unwrap();
    let store = chain(WorkingVault::default(), &dir, env_has_key);
    // The vault is empty, so the file copy still serves the read...
    assert_eq!(
        store.get().unwrap().as_deref(),
        Some("sk-or-v1-stalestalestale")
    );
    // ...until a login lands in the vault, which removes the file copy.
    store.set(KEY).unwrap();
    assert_eq!(store.backend(), CredentialBackend::NativeVault);
    assert!(!dir
        .path()
        .join("credentials")
        .join("openrouter.secret")
        .exists());
    assert_eq!(store.get().unwrap().as_deref(), Some(KEY));
    assert_eq!(store.backend(), CredentialBackend::NativeVault);
}

#[test]
fn logout_reports_a_vault_key_that_could_not_be_deleted() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let store = chain(LockedVault, &dir, no_env);
    store.set(KEY).unwrap();
    assert!(
        store.delete().is_err(),
        "a locked vault cannot confirm logout"
    );
    assert_eq!(
        store.get(),
        Ok(None),
        "the fallback copy must still be removed"
    );
}

#[test]
fn a_vault_write_reports_failure_to_remove_the_fallback_copy() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let store = chain(WorkingVault::default(), &dir, no_env);
    // A directory at the fallback pathname makes remove_file fail on every host.
    std::fs::create_dir_all(dir.path().join("credentials").join("openrouter.secret")).unwrap();
    assert!(
        store.set(KEY).is_err(),
        "stale credential cleanup cannot be ignored"
    );
}

#[test]
fn vault_set_records_non_secret_marker_so_locked_read_reports_unavailable() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    // Pre-populate a fallback file to verify set() removes it and records the marker.
    chain(LockedVault, &dir, no_env).set(KEY).unwrap();
    let fallback = dir.path().join("credentials").join("openrouter.secret");
    assert!(fallback.exists());

    chain(WorkingVault::default(), &dir, no_env)
        .set(KEY)
        .unwrap();
    assert!(!fallback.exists());
    let marker = dir
        .path()
        .join("credentials")
        .join("openrouter.vault-present");
    assert!(marker.is_file(), "vault presence marker must be written");
    let marker_contents = std::fs::read_to_string(&marker).unwrap();
    assert!(
        !marker_contents.contains(KEY) && !marker_contents.contains("sk-"),
        "marker must never contain secret bytes"
    );

    assert_eq!(
        chain(LockedVault, &dir, no_env).get(),
        Err(SecretStoreError::Unavailable),
        "locked vault with recorded presence must not masquerade as Ok(None)"
    );
}

#[test]
fn lazy_read_of_working_vault_records_marker_for_subsequent_locked_read() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let populated = WorkingVault(Mutex::new(Some(KEY.to_string())));
    assert_eq!(
        chain(populated, &dir, no_env).get().unwrap().as_deref(),
        Some(KEY)
    );
    assert_eq!(
        chain(LockedVault, &dir, no_env).get(),
        Err(SecretStoreError::Unavailable),
        "lazy read from a populated vault must protect subsequent locked reads"
    );
}

#[test]
fn genuine_empty_vault_or_delete_clears_marker_so_locked_read_returns_none() {
    let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
    let vault = WorkingVault::default();
    chain(WorkingVault::default(), &dir, no_env)
        .set(KEY)
        .unwrap();
    assert_eq!(
        chain(LockedVault, &dir, no_env).get(),
        Err(SecretStoreError::Unavailable)
    );

    // A genuine Ok(None) from a working vault clears the marker.
    assert_eq!(chain(vault, &dir, no_env).get(), Ok(None));
    assert_eq!(chain(LockedVault, &dir, no_env).get(), Ok(None));

    // Re-record via set(), then clear via delete().
    let working = WorkingVault::default();
    let store = chain(working, &dir, no_env);
    store.set(KEY).unwrap();
    assert_eq!(
        chain(LockedVault, &dir, no_env).get(),
        Err(SecretStoreError::Unavailable)
    );
    store.delete().unwrap();
    assert_eq!(chain(LockedVault, &dir, no_env).get(), Ok(None));
}
