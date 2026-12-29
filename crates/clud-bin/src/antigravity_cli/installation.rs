//! Discovery and explicitly requested bootstrap for Google's native CLI.

use std::io::Read;
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;
use kernal_api::platform::fs::TemporaryDirectory;
use running_process::{CommandSpec, NativeProcess, ProcessConfig, StderrMode, StdinMode};

use crate::backend_bootstrap::InstallPlatform;

pub(super) const INSTALL_DOCS: &str = "https://antigravity.google/docs/getting-started?tab=cli";

// Google verifies the downloaded executable against its manifest's SHA-512.
// Pin the bootstrap bytes too, so an upstream script change requires review.
const UNIX_INSTALLER: (&str, &str) = (
    "https://antigravity.google/cli/install.sh",
    "62966c07365423bd4dc209355060744058fb30d60f5323e2d360e39de64e5042",
);
const WINDOWS_INSTALLER: (&str, &str) = (
    "https://antigravity.google/cli/install.ps1",
    "51c2cb4fada22ce0228da71b9506370383d6544bfebcec85fe7616a52b805344",
);

pub(crate) fn locate() -> Option<PathBuf> {
    which::which("agy").ok().or_else(|| {
        let path = match InstallPlatform::current() {
            InstallPlatform::Windows => {
                PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("agy/bin/agy.exe")
            }
            _ => crate::home::user_home()?.join(".local/bin/agy"),
        };
        which::which(path).ok()
    })
}

/// Google's installer script is small; refuse anything absurd.
const MAX_INSTALLER_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) fn install() -> Result<PathBuf, String> {
    let platform = InstallPlatform::current();
    let (url, expected_digest) = match platform {
        InstallPlatform::Windows => WINDOWS_INSTALLER,
        _ => UNIX_INSTALLER,
    };
    // An install download: no total deadline, only a stall (DD-246).
    let response = crate::install_stall::agent(0)
        .get(url)
        .call()
        .map_err(|error| format!("could not fetch Google's installer: {error}"))?;
    let mut source = String::new();
    crate::install_stall::StallReader::new(response.into_reader(), url)
        .take(MAX_INSTALLER_BYTES + 1)
        .read_to_string(&mut source)
        .map_err(|error| format!("could not read Google's installer: {error}"))?;
    if source.len() as u64 > MAX_INSTALLER_BYTES {
        return Err("Google's installer exceeds the size limit".into());
    }
    require_digest(source.as_bytes(), expected_digest)?;
    let home = crate::home::user_home().ok_or("cannot find the user home directory")?;
    let temp = TemporaryDirectory::new().map_err(|error| error.to_string())?;
    let name = if platform == InstallPlatform::Windows {
        "install.ps1"
    } else {
        "install.sh"
    };
    let script = temp.path().join(name);
    std::fs::write(&script, source).map_err(|error| error.to_string())?;
    let process = NativeProcess::new(installer_config(platform, home, &script)?);
    process.start().map_err(|error| error.to_string())?;
    let exit = crate::subprocess::wait_or_terminate(&process, std::time::Duration::from_secs(900))
        .map_err(|error| error.to_string())?;
    if exit != 0 {
        return Err(format!("Google's Antigravity installer exited with {exit}"));
    }
    locate().ok_or_else(|| format!("agy was not found after installation. See {INSTALL_DOCS}"))
}

fn require_digest(script: &[u8], expected: &str) -> Result<(), String> {
    let actual = format!("{:x}", Sha256Hasher::digest(script));
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "Google's Antigravity installer has changed (sha256 {actual}). See {INSTALL_DOCS}"
        ))
    }
}

fn installer_config(
    platform: InstallPlatform,
    home: PathBuf,
    script: &Path,
) -> Result<ProcessConfig, String> {
    let script = script.to_string_lossy().into_owned();
    let (argv, env) = if platform == InstallPlatform::Windows {
        let root = crate::env::lookup_process_var_case_tolerant("SystemRoot")
            .ok_or_else(|| "SystemRoot is not set".to_string())?;
        let system = Path::new(&root).join("System32");
        let shell = system
            .join("WindowsPowerShell/v1.0/powershell.exe")
            .to_string_lossy()
            .into_owned();
        let env = crate::env::ChildEnv::windows_baseline(&home, system.to_string_lossy())
            .map_err(|error| error.to_string())?
            .into_pairs();
        (
            vec![
                shell,
                "-NoProfile".into(),
                "-ExecutionPolicy".into(),
                "RemoteSigned".into(),
                "-File".into(),
                script,
            ],
            env,
        )
    } else {
        let shell = std::env::var("SHELL").ok();
        let mut env =
            crate::backend_bootstrap::trusted_codex_update_env(&home, None, shell.as_deref());
        env.retain(|(key, _)| key != "CODEX_NON_INTERACTIVE");
        let bash = if Path::new("/run/current-system/sw/bin/bash").is_file() {
            "/run/current-system/sw/bin/bash"
        } else {
            "/bin/bash"
        };
        (vec![bash.into(), script], env)
    };
    Ok(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: Some(home),
        env: Some(env),
        capture: false,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Inherit,
        nice: None,
        address_space_limit_bytes: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_changed_bootstrap_bytes() {
        let approved = b"approved script";
        let digest = format!("{:x}", Sha256Hasher::digest(approved));
        assert!(require_digest(approved, &digest).is_ok());
        assert!(require_digest(b"changed script", &digest).is_err());
    }

    #[test]
    fn windows_installer_env_preserves_processor_arch_pathext_and_comspec() {
        let _guard = crate::test_env::home_lock();
        let saved: Vec<(crate::env::EnvKey, Option<std::ffi::OsString>)> = [
            crate::env::EnvKey::Systemroot,
            crate::env::EnvKey::Systemdrive,
            crate::env::EnvKey::ProcessorArchitecture,
            crate::env::EnvKey::Pathext,
            crate::env::EnvKey::Comspec,
            crate::env::EnvKey::Appdata,
        ]
        .into_iter()
        .map(|k| (k, k.get_os()))
        .collect();
        crate::env::EnvKey::Systemroot.set_var(r"C:\Windows");
        crate::env::EnvKey::Systemdrive.set_var("C:");
        crate::env::EnvKey::ProcessorArchitecture.set_var("AMD64");
        crate::env::EnvKey::Pathext.set_var(".COM;.EXE;.BAT;.CMD");
        crate::env::EnvKey::Comspec.set_var(r"C:\Windows\System32\cmd.exe");
        crate::env::EnvKey::Appdata.set_var(r"C:\Users\alice\AppData\Roaming");

        let cfg = installer_config(
            InstallPlatform::Windows,
            PathBuf::from(r"C:\Users\alice"),
            Path::new(r"C:\Temp\install.ps1"),
        );

        for (k, prev) in saved {
            match prev {
                Some(v) => k.set_var(v),
                None => k.remove_var(),
            }
        }

        let cfg = cfg.expect("windows installer config");
        let env = cfg.env.expect("explicit child env");
        let has = |name: &str| env.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
        for required in [
            "SystemRoot",
            "SystemDrive",
            "PROCESSOR_ARCHITECTURE",
            "PATHEXT",
            "ComSpec",
            "USERPROFILE",
            "APPDATA",
        ] {
            assert!(has(required), "missing Windows baseline var {required}");
        }
    }
}
