//! Windows half of `crate::platform::remote_proxy`: read the current user's
//! WinINET proxy settings from `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`.

use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

const INTERNET_SETTINGS_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

/// Returns `(ProxyServer, ProxyOverride)` when the Windows system proxy is
/// enabled (`ProxyEnable == 1`) and `ProxyServer` is non-empty.
pub fn system_http_proxy() -> Option<(String, Option<String>)> {
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(INTERNET_SETTINGS_PATH)
        .ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").ok()?;
    if enabled != 1 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return None;
    }
    let override_list: Option<String> = key
        .get_value::<String, _>("ProxyOverride")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    Some((trimmed.to_owned(), override_list))
}
