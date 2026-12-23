//! Unix half of `crate::platform::remote_proxy`: Unix honors standard
//! `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY` environment variables directly.

/// No registry-backed system proxy on Unix.
pub fn system_http_proxy() -> Option<(String, Option<String>)> {
    None
}
