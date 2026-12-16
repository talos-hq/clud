// Permitted calls inside `crates/clud-bin/src/secret_prompt/` produce zero diagnostics.
use std::process::Command;

use crate::{keyring, lokr, rpassword, which};

pub fn allowed_boundary_calls() {
    let _ = Command::new("sudo");
    let _ = which::which("sudo");
    let _ = keyring::Entry::new("svc", "usr");
    let _ = rpassword::prompt_password("pw");
    lokr::scan();
}
