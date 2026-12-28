#![deny(unknown_lints, ban_raw_command_new)]
#![allow(dead_code)]

struct LocalCommand;

impl LocalCommand {
    fn new(_program: &str) -> Self {
        Self
    }
}

fn local_type_is_allowed() {
    let _ = LocalCommand::new("git");
}

fn main() {}
