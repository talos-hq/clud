//! Unix half of `crate::session`'s PTY plumbing: the library's resize, and a
//! `SIGWINCH` resize watcher.

use std::io;

use running_process::pty::NativePtyProcess;

/// The library's implementation does the right thing on POSIX; delegate.
pub fn resize_pty(process: &NativePtyProcess, rows: u16, cols: u16) -> io::Result<()> {
    process
        .resize_impl(rows, cols)
        .map_err(|e| io::Error::other(e.to_string()))
}

/// A `SIGWINCH` handler via kernal-api `process-signal`; zero-latency.
/// The handler unregisters itself once the pump has exited.
pub fn spawn_os_resize_watcher(resize_tx: std::sync::mpsc::Sender<(u16, u16)>) {
    use kernal_api::process_signal::{self, ProcessSignal, SignalHandlerGuard};
    use std::sync::Arc;
    use std::time::Duration;

    use crate::sync::{Deadline, Mutex};

    const RESIZE_SLOT_BUDGET: Duration = Duration::from_millis(50);

    let slot: Arc<Mutex<Option<SignalHandlerGuard>>> = Arc::new(Mutex::new(None));
    let own = Arc::clone(&slot);
    let Ok(guard) = process_signal::on_signal(&[ProcessSignal::WindowChange], move |_| {
        if let Ok((cols, rows)) = crossterm::terminal::size() {
            if resize_tx.send((rows, cols)).is_err() {
                // Pump exited; a handler may drop its own guard.
                let guard = own
                    .lock_for(Deadline::after(RESIZE_SLOT_BUDGET), RESIZE_SLOT_BUDGET)
                    .ok()
                    .and_then(|mut g| g.take());
                drop(guard);
            }
        }
    }) else {
        return;
    };
    if let Ok(mut held) = slot.lock_for(Deadline::after(RESIZE_SLOT_BUDGET), RESIZE_SLOT_BUDGET) {
        *held = Some(guard);
    };
}
