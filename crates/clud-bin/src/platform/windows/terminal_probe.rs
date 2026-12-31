//! Windows half of `crate::platform::terminal_probe`: ConPTY hosts are
//! identified by their environment, so nothing is asked.

use std::time::Duration;

pub fn ask(_queries: &[u8], _timeout: Duration, _done: impl Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
    None
}
