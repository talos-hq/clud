use super::*;
use std::sync::mpsc;

#[test]
fn condvar_wait_times_out() {
    let lock = Mutex::new(());
    let cv = Condvar::new();
    let budget = Duration::from_secs(1);
    let guard = lock.lock_for(Deadline::after(budget), budget).unwrap();
    assert!(matches!(
        wait_until(&cv, guard, Deadline::after(Duration::ZERO)),
        Err(WaitError::TimedOut)
    ));
}

#[test]
fn recv_reports_timeout_and_disconnect() {
    let (sender, receiver) = mpsc::channel::<()>();
    assert_eq!(
        recv(&receiver, Deadline::after(Duration::ZERO)),
        Err(RecvTimeoutError::Timeout)
    );
    drop(sender);
    assert_eq!(
        recv(&receiver, Deadline::after(Duration::ZERO)),
        Err(RecvTimeoutError::Disconnected)
    );
}

#[test]
fn join_retains_the_worker_on_timeout() {
    let (release, hold) = mpsc::channel();
    let worker = thread::spawn(move || hold.recv().unwrap());
    let Err(JoinError::TimedOut(worker)) = join(worker, Deadline::after(Duration::ZERO)) else {
        panic!("worker had not been released");
    };
    release.send(42).unwrap();
    assert_eq!(
        join(worker, Deadline::after(Duration::from_secs(1))).unwrap(),
        42
    );
}

#[test]
fn rwlock_uses_the_caller_deadline() {
    let lock = RwLock::new(3);
    let budget = Duration::from_secs(1);
    let read = lock.read_for(Deadline::after(budget), budget).unwrap();
    assert!(matches!(
        lock.write_for(Deadline::after(Duration::ZERO), budget),
        Err(WaitError::TimedOut)
    ));
    drop(read);
    *lock.write_for(Deadline::after(budget), budget).unwrap() += 1;
    assert_eq!(*lock.read_for(Deadline::after(budget), budget).unwrap(), 4);
}

/// The Codex bridge reads its loopback capture after half-closing its own
/// write side; once the server end closes too, Darwin rejects the per-read
/// `SO_RCVTIMEO` with `EINVAL`. The buffered bytes and the EOF must still
/// come through (#3213 follow-up).
#[test]
fn deadline_stream_reads_to_eof_after_both_sides_close() {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Shutdown, TcpListener};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let budget = Duration::from_secs(10);
    let mut reader =
        DeadlineTcpStream::connect(&listener.local_addr().unwrap(), Deadline::after(budget))
            .unwrap();
    let (mut writer, _) = listener.accept().unwrap();
    reader.shutdown(Shutdown::Write).unwrap();
    writer.write_all(b"answer").unwrap();
    drop(writer);

    let mut received = Vec::new();
    reader.read_to_end(&mut received).unwrap();
    assert_eq!(received, b"answer");
}
