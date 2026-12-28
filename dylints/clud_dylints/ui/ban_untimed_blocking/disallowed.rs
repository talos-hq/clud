#![deny(unknown_lints, ban_untimed_blocking, ban_discarded_wait_result)]
#![allow(dead_code, unused_must_use)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{mpsc::Receiver, Barrier, Condvar as Cv, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;

type Signal = Cv;

fn condvar<'a>(signal: &Signal, guard: MutexGuard<'a, ()>) {
    signal.wait(guard);
}

fn ufcs<'a>(signal: &Signal, guard: MutexGuard<'a, ()>) {
    Signal::wait_while(signal, guard, |_| true);
}

fn function_items() {
    let _wait = Signal::wait::<()>;
    let _join = JoinHandle::<()>::join;
    let _recv = Receiver::<u8>::recv;
    let _child = std::process::Child::wait_with_output;
    let _read = <TcpStream as Read>::read;
}

fn raw(receiver: Receiver<()>, handle: JoinHandle<()>, barrier: Barrier, child: &mut std::process::Child) {
    receiver.recv();
    handle.join();
    barrier.wait();
    child.wait();
    TcpStream::connect("127.0.0.1:1");
    Mutex::new(());
    RwLock::new(());
}

fn locks(mutex: &Mutex<()>, rw: &RwLock<()>) {
    drop(Mutex::lock(mutex));
    drop(rw.read());
    drop(rw.write());
}

fn socket(stream: &mut TcpStream, buf: &mut [u8]) {
    stream.read(buf);
    Write::write_all(stream, buf);
}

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

fn discarded_wait() {
    let _ = sync::join();
    let _ = NativeProcess.wait();
    let _ = ManagedSubprocess.wait();
}

fn main() {}
