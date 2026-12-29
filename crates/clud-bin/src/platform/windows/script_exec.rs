//! Executing a downloaded bootstrap script (#2609).
//!
//! Windows has no shebang line to honour, so `.ps1` scripts run under
//! PowerShell (`-NoProfile -ExecutionPolicy Bypass -File`) and `.sh` scripts
//! run under bash.

use std::io;
use std::path::Path;

/// Return the argv that runs `script` under PowerShell (`.ps1`) or bash.
pub fn script_argv(script: &Path) -> io::Result<Vec<String>> {
    let script_str = script.to_string_lossy().into_owned();
    if script
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1"))
    {
        return Ok(vec![
            "powershell.exe".to_string(),
            "-NoProfile".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            script_str,
        ]);
    }
    Ok(vec!["bash".to_string(), script_str])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps1_scripts_run_under_powershell_bypass() {
        let argv = script_argv(Path::new(r"C:\cache\bootstrap.ps1")).unwrap();
        assert_eq!(
            argv,
            vec![
                "powershell.exe",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                r"C:\cache\bootstrap.ps1",
            ]
        );
        let upper = script_argv(Path::new(r"C:\cache\INSTALL.PS1")).unwrap();
        assert_eq!(upper[0], "powershell.exe");
    }

    #[test]
    fn shell_scripts_continue_running_under_bash() {
        let argv = script_argv(Path::new(r"C:\cache\bootstrap.sh")).unwrap();
        assert_eq!(argv, vec!["bash", r"C:\cache\bootstrap.sh"]);
    }
}
