//! Unix half of `crate::provider_auth`: API keys are stored exclusively
//! through the linked `lokr` vault adapter (macOS Keychain, Linux Secret Service).

use crate::provider_auth::SecretStoreError;

pub fn get(
    service: &'static str,
    account: &'static str,
) -> Result<Option<String>, SecretStoreError> {
    crate::secret_prompt::vault_get(service, account)
        .map(|opt| opt.map(|secret| (*secret).clone()))
        .map_err(|_| SecretStoreError::Unavailable)
}

pub fn set(
    service: &'static str,
    account: &'static str,
    secret: &str,
) -> Result<(), SecretStoreError> {
    crate::secret_prompt::vault_set(service, account, secret)
        .map_err(|_| SecretStoreError::Unavailable)
}

pub fn delete(service: &'static str, account: &'static str) -> Result<(), SecretStoreError> {
    crate::secret_prompt::vault_delete(service, account).map_err(|_| SecretStoreError::Unavailable)
}
