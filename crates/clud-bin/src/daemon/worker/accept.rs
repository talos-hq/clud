//! The session worker's attach listener loop.

use std::io;
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

/// Hand attach connections to `serve` until `should_stop` says so.
pub(super) fn accept_until(
    listener: &TcpListener,
    mut should_stop: impl FnMut() -> bool,
    mut serve: impl FnMut(TcpStream),
) {
    loop {
        if should_stop() {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => serve(stream),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accept_retry::low_fd::{in_low_fd_child, Exhausted};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};

    #[test]
    fn attaching_still_works_after_running_out_of_descriptors() {
        if !in_low_fd_child(
            module_path!(),
            "attaching_still_works_after_running_out_of_descriptors",
        ) {
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (served_tx, served_rx) = mpsc::channel();
        let exhausted = Exhausted::all_but_one();
        let loop_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            accept_until(
                &listener,
                || loop_stop.load(Ordering::Acquire),
                |_| {
                    let _ = served_tx.send(());
                },
            );
        });
        let _client = TcpStream::connect(address).unwrap();
        thread::sleep(Duration::from_millis(300));
        drop(exhausted);
        let served = served_rx.recv_timeout(Duration::from_secs(5));
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        assert!(served.is_ok(), "the attach listener stopped accepting");
    }
}
