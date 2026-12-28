#![deny(unknown_lints, ban_untimed_blocking, ban_discarded_wait_result)]
#![allow(dead_code, unused_must_use)]

mod sync {
    pub fn join() -> Result<(), ()> {
        Ok(())
    }
}

struct NativeProcess;
impl NativeProcess {
    fn wait(&self) -> Result<i32, ()> {
        Ok(0)
    }
}

struct ManagedSubprocess;
impl ManagedSubprocess {
    fn wait(&self) -> Result<i32, ()> {
        Ok(0)
    }
}

fn handled_wait() {
    match sync::join() {
        Ok(()) | Err(()) => {}
    }
    let _code = NativeProcess.wait();
    let _managed = ManagedSubprocess.wait();
}

use std::io::{Cursor, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc::Receiver, Condvar, MutexGuard};
use std::time::Duration;

struct Local;

impl Local {
    fn wait(&self) {}
    fn recv(&self) {}
    fn lock(&self) {}
    fn join(&self) {}
}

fn timed<'a>(cv: &Condvar, guard: MutexGuard<'a, ()>, rx: &Receiver<()>, addr: &SocketAddr) {
    let budget = Duration::from_millis(100);
    cv.wait_timeout_while(guard, budget, |_| false);
    rx.recv_timeout(budget);
    TcpStream::connect_timeout(addr, budget);
}

fn unrelated() {
    Local.wait();
    Local.recv();
    Local.join();
    Local::lock(&Local);
    let _item = Local::wait;
    let mut buffer = Cursor::new(vec![1]);
    buffer.write_all(&[1]);
    buffer.read(&mut [0; 1]);
}

fn main() {}
