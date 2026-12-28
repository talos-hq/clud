#![deny(unknown_lints, ban_raw_command_new)]
#![allow(dead_code)]

use std::process::Command;

fn raw_command_new_is_denied() {
    let _ = Command::new("git");
}

fn main() {}
