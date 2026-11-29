//! Process-lifetime Ctrl+C handler on kernal-api `process-signal`, a drop-in
//! for the `ctrlc` crate's `set_handler` that clud used before.
//!
//! It claims the same events `ctrlc` (without its `termination` feature)
//! did: `SIGINT` on Unix; on Windows every console-control event
//! (`CTRL_C`, `CTRL_BREAK`, `CTRL_CLOSE`, `CTRL_LOGOFF`, `CTRL_SHUTDOWN`),
//! each marked handled so the system default never runs. Like `ctrlc`, the
//! handler stays installed for the rest of the process and a second call
//! fails.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use kernal_api::process_signal::{self, ProcessSignal, SignalInfo};

/// The kinds `ctrlc::set_handler` registered. Unsupported kinds (the Windows
/// ones on Unix) are filtered out.
const CTRLC_KINDS: [ProcessSignal; 5] = [
    ProcessSignal::Interrupt,
    ProcessSignal::CtrlBreak,
    ProcessSignal::Close,
    ProcessSignal::Logoff,
    ProcessSignal::Shutdown,
];

static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Install `handler` for the rest of the process. Fails if a handler was
/// already installed, as `ctrlc` did.
pub fn set_handler<F>(handler: F) -> io::Result<()>
where
    F: FnMut(&SignalInfo) + Send + 'static,
{
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "a Ctrl+C handler is already installed",
        ));
    }
    let kinds: Vec<ProcessSignal> = CTRLC_KINDS
        .into_iter()
        .filter(|kind| kind.is_supported())
        .collect();
    match process_signal::on_signal(&kinds, handler) {
        Ok(guard) => {
            // Process lifetime: dropping the guard would hand Windows
            // console events back to the system default (process exit).
            std::mem::forget(guard);
            Ok(())
        }
        Err(error) => {
            INSTALLED.store(false, Ordering::SeqCst);
            Err(error)
        }
    }
}
