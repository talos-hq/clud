// aux-build:interprocess.rs

extern crate interprocess;

use interprocess::local_socket::{GenericFilePath, GenericNamespaced, ToFsName, ToNsName};

fn main() {
    let _windows = "resolved-pipe".to_ns_name::<GenericNamespaced>();
    let _unix = "resolved.sock".to_fs_name::<GenericFilePath>();
    let name = "clud-sudo-1234";
    let _raw_pipe = format!(r"\\.\pipe\{name}");
}
