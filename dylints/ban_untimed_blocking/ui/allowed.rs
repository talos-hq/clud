use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream};
use std::sync::{mpsc, Condvar, MutexGuard};
use std::time::Duration;

fn bounded(cv: &Condvar, guard: MutexGuard<'_, ()>, rx: mpsc::Receiver<()>, addr: SocketAddr) {
    let budget = Duration::from_secs(1);
    drop(cv.wait_timeout(guard, budget));
    let _ = rx.recv_timeout(budget);
    let _ = TcpStream::connect_timeout(&addr, budget);
}

fn configured_read(addr: SocketAddr) -> io::Result<usize> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(1))?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.read(&mut [0])
}

struct Local;
impl Local {
    fn wait(&self) {}
}

fn main() {
    Local.wait();
}
