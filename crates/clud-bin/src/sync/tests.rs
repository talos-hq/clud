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
