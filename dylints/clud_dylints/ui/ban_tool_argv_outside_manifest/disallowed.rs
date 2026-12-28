#![deny(unknown_lints, ban_tool_argv_outside_manifest)]
#![allow(dead_code)]

use std::process::Command;

struct NativeProcess;
impl NativeProcess {
    fn new() -> Self {
        Self
    }
}

enum CommandSpec {
    Argv(Vec<String>),
}

fn client_builds_raw_argv() {
    let mut cmd = Command::new("git");
    cmd.arg("status");
    cmd.args(["--porcelain"]);
    let _ = NativeProcess::new();
    let _ = CommandSpec::Argv(vec!["git".into()]);
}

fn main() {}
