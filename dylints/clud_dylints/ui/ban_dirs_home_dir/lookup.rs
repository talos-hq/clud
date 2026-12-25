#![allow(deprecated)]

use std::env::home_dir as renamed;

fn main() {
    let _ = std::env::home_dir();
    let _ = Some(()).and_then(|()| renamed());
}
