#![allow(dead_code, unused_imports)]

mod terminal {
    pub fn enable_raw_mode() {}
}

#[path = "crates/clud-bin/src/loop_console.rs"]
mod loop_console;

#[path = "crates/clud-bin/src/session.rs"]
mod session;

#[path = "crates/clud-bin/src/outside.rs"]
mod outside;

#[path = "crates/clud-bin/src/sync/watchdog.rs"]
mod watchdog;

fn main() {}
