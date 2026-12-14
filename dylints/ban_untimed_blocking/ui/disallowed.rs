use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream as Socket};
use std::process::Child;
use std::sync::{mpsc, Barrier, Condvar as Condition, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;

fn unbounded(
    cv: &Condition,
    guard: MutexGuard<'_, ()>,
    rx: mpsc::Receiver<()>,
    thread: JoinHandle<()>,
) {
    drop(cv.wait(guard));
    let _ = mpsc::Receiver::recv(&rx);
    let _ = thread.join();
    let _ = Socket::connect("127.0.0.1:1");
    let _ = Condition::wait_while::<(), fn(&mut ()) -> bool>;
    Barrier::new(2).wait();
    drop(Mutex::new(()).lock());
    drop(RwLock::new(()).write());
}

fn process_waits(mut child: Child, output_child: Child) {
    let _ = child.wait();
    let _ = output_child.wait_with_output();
}

fn unconfigured_io(addr: SocketAddr) {
    let _ = Socket::connect_timeout(&addr, std::time::Duration::from_secs(1))
        .expect("connect")
        .read(&mut [0]);
}

fn unconfigured_local(addr: SocketAddr) -> io::Result<usize> {
    let mut socket = Socket::connect_timeout(&addr, std::time::Duration::from_secs(1))?;
    socket.read(&mut [0])
}

fn main() {}
