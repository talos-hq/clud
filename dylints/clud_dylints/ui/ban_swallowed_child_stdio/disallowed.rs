#![deny(unknown_lints, ban_swallowed_child_stdio)]
#![allow(dead_code, unused_must_use)]

use std::process::{Command, Stdio};

enum StdioSource {
    Pipe,
    Null,
}

struct SpawnStdio {
    stdin: StdioSource,
    stdout: StdioSource,
    stderr: StdioSource,
}

enum DaemonStdioSource {
    Pipe,
    Null,
}

struct DaemonStdio {
    stdout: DaemonStdioSource,
    stderr: DaemonStdioSource,
}

fn swallowed_command_stdio() {
    let mut cmd = Command::new("echo");
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
}

fn swallowed_spawn_stdio() {
    let _stdio = SpawnStdio {
        stdin: StdioSource::Null,
        stdout: StdioSource::Null,
        stderr: StdioSource::Null,
    };
    let _daemon = DaemonStdio {
        stdout: DaemonStdioSource::Null,
        stderr: DaemonStdioSource::Null,
    };
}

fn main() {}
