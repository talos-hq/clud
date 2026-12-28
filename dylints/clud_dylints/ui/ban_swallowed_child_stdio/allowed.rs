#![deny(unknown_lints, ban_swallowed_child_stdio)]
#![allow(dead_code, unused_must_use)]

use std::process::{Command, Stdio};

enum StdioSource {
    Inherit,
    Pipe,
    Null,
}

struct SpawnStdio {
    stdin: StdioSource,
    stdout: StdioSource,
    stderr: StdioSource,
}

fn stdin_null_is_allowed() {
    let mut cmd = Command::new("echo");
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let _stdio = SpawnStdio {
        stdin: StdioSource::Null,
        stdout: StdioSource::Pipe,
        stderr: StdioSource::Inherit,
    };
}

fn explicit_allow_with_reason() {
    let mut cmd = Command::new("echo");
    // reason: fire-and-forget probe with documented suppression
    #[allow(ban_swallowed_child_stdio)]
    cmd.stderr(Stdio::null());
}

fn main() {}
