// Disallowed direct calls outside `crates/clud-bin/src/secret_prompt/` (#3103).
use std::process::Command;

use crate::{keyring, lokr, rpassword, which};

pub fn disallowed_calls() {
    let _ = Command::new("sudo");
    let _ = which::which("/usr/bin/sudo");
    let _ = keyring::Entry::new("svc", "usr");
    let _ = rpassword::prompt_password("pw");
    lokr::scan();
}

pub fn permitted_non_elevation_call() {
    let _ = Command::new("git");
}
