//! Unix half of `crate::provider_auth`: API keys are stored exclusively
//! through the linked `lokr` vault adapter (macOS Keychain, Linux Secret Service).

use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use crate::provider_auth::SecretStoreError;
use crate::sync::{self, Deadline};

const VAULT_TIMEOUT: Duration = Duration::from_secs(5);

fn run_with_deadline<T: Send + 'static>(
    timeout: Duration,
    op: impl FnOnce() -> Result<T, SecretStoreError> + Send + 'static,
) -> Result<T, SecretStoreError> {
    let (sender, receiver) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .name("clud-vault-op".to_string())
        .spawn(move || {
            let _ = sender.send(op());
        })
        .is_err()
    {
        return Err(SecretStoreError::Unavailable);
    }
    match sync::recv(&receiver, Deadline::after(timeout)) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(SecretStoreError::TimedOut),
        Err(RecvTimeoutError::Disconnected) => Err(SecretStoreError::Unavailable),
    }
}

pub fn get(
    service: &'static str,
    account: &'static str,
) -> Result<Option<String>, SecretStoreError> {
    run_with_deadline(VAULT_TIMEOUT, move || {
        crate::secret_prompt::vault_get(service, account)
            .map(|opt| opt.map(|secret| (*secret).clone()))
            .map_err(|_| SecretStoreError::Unavailable)
    })
}

pub fn set(
    service: &'static str,
    account: &'static str,
    secret: &str,
) -> Result<(), SecretStoreError> {
    let secret = zeroize::Zeroizing::new(secret.to_owned());
    run_with_deadline(VAULT_TIMEOUT, move || {
        crate::secret_prompt::vault_set(service, account, &secret)
            .map_err(|_| SecretStoreError::Unavailable)
    })
}

pub fn delete(service: &'static str, account: &'static str) -> Result<(), SecretStoreError> {
    run_with_deadline(VAULT_TIMEOUT, move || {
        crate::secret_prompt::vault_delete(service, account)
            .map_err(|_| SecretStoreError::Unavailable)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_vault_operation_times_out_promptly() {
        let start = std::time::Instant::now();
        let result = run_with_deadline(Duration::from_millis(20), || {
            std::thread::sleep(Duration::from_millis(200));
            Ok(Some("late".to_string()))
        });
        assert_eq!(result, Err(SecretStoreError::TimedOut));
        assert!(
            start.elapsed() < Duration::from_millis(150),
            "timed out too slowly: {:?}",
            start.elapsed()
        );
    }
}
