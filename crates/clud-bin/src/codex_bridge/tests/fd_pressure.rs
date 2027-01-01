use super::*;
use crate::accept_retry::low_fd::{in_low_fd_child, Exhausted};

#[test]
fn the_bridge_still_answers_after_running_out_of_descriptors() {
    if !in_low_fd_child(
        module_path!(),
        "the_bridge_still_answers_after_running_out_of_descriptors",
    ) {
        return;
    }
    let config =
        BridgeConfig::default().with_test_upstream_url(Some("http://127.0.0.1:9".to_string()));
    let bridge = BridgeHandle::start(config).unwrap();
    let address = bridge.socket_addr();

    let exhausted = Exhausted::all_but_one();
    // The client takes the last descriptor, so the bridge's accept() gets none.
    let mut client = TcpStream::connect(address).expect("the listener is gone");
    thread::sleep(Duration::from_millis(300));
    drop(exhausted);
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .write_all(b"GET /health HTTP/1.1\r\nHost: clud\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = [0_u8; 12];
    client.read_exact(&mut response).expect("no answer");
    assert!(response.starts_with(b"HTTP/1.1 "), "{response:?}");
}
