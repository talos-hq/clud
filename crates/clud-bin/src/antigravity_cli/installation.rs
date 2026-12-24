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

const WINDOWS_ALLOWLIST_ENV: &[&str] = &[
    "LOCALAPPDATA",
    "APPDATA",
    "TEMP",
    "TMP",
    "SystemDrive",
    "COMSPEC",
    "PATHEXT",
    "PSModulePath",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "HOMEDRIVE",
    "HOMEPATH",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
];

fn lookup_non_empty<'a>(parent_env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    parent_env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.trim().is_empty())
}

fn windows_arch_from_host(host_arch: &str) -> Option<&'static str> {
    match host_arch {
        "x86_64" => Some("AMD64"),
        "aarch64" => Some("ARM64"),
        _ => None,
    }
}

fn trusted_windows_path(root: &str) -> String {
    let trimmed = root.trim_end_matches(['\\', '/']);
    format!(r"{trimmed}\System32;{trimmed}\System32\WindowsPowerShell\v1.0;{trimmed}")
}

fn windows_powershell_exe(root: &str) -> String {
    let trimmed = root.trim_end_matches(['\\', '/']);
    format!(r"{trimmed}\System32\WindowsPowerShell\v1.0\powershell.exe")
}

fn windows_installer_env(
    home: &Path,
    parent_env: &[(String, String)],
    host_arch: &str,
) -> Result<(String, Vec<(String, String)>), String> {
    let root = lookup_non_empty(parent_env, "SystemRoot")
        .ok_or_else(|| "SystemRoot environment variable is missing".to_string())?;
    let windir = lookup_non_empty(parent_env, "WINDIR").unwrap_or(root);
    let mut env = vec![
        ("SystemRoot".into(), root.to_string()),
        ("WINDIR".into(), windir.to_string()),
        ("USERPROFILE".into(), home.to_string_lossy().into_owned()),
        ("PATH".into(), trusted_windows_path(root)),
    ];
    let arch = lookup_non_empty(parent_env, "PROCESSOR_ARCHITECTURE");
    let wow64_arch = lookup_non_empty(parent_env, "PROCESSOR_ARCHITEW6432");
    if let Some(value) = arch {
        env.push(("PROCESSOR_ARCHITECTURE".into(), value.to_string()));
    } else if wow64_arch.is_none() {
        if let Some(derived) = windows_arch_from_host(host_arch) {
            env.push(("PROCESSOR_ARCHITECTURE".into(), derived.to_string()));
        }
    }
    if let Some(value) = wow64_arch {
        env.push(("PROCESSOR_ARCHITEW6432".into(), value.to_string()));
    }
    for &key in WINDOWS_ALLOWLIST_ENV {
        if let Some(value) = lookup_non_empty(parent_env, key) {
            env.push((key.to_string(), value.to_string()));
        }
    }
    Ok((windows_powershell_exe(root), env))
}

fn installer_config(
    platform: InstallPlatform,
    home: PathBuf,
    script: &Path,
) -> Result<ProcessConfig, String> {
    let parent_env: Vec<(String, String)> = std::env::vars().collect();
    installer_config_with_env(platform, home, script, &parent_env, std::env::consts::ARCH)
}

fn installer_config_with_env(
    platform: InstallPlatform,
    home: PathBuf,
    script: &Path,
    parent_env: &[(String, String)],
    host_arch: &str,
) -> Result<ProcessConfig, String> {
    let script = script.to_string_lossy().into_owned();
    let (argv, env) = if platform == InstallPlatform::Windows {
        let (shell, env) = windows_installer_env(&home, parent_env, host_arch)?;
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
        let shell = parent_env
            .iter()
            .find(|(k, _)| k == "SHELL")
            .map(|(_, v)| v.as_str());
        let mut env = crate::backend_bootstrap::trusted_codex_update_env(&home, None, shell);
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
    use std::time::Duration;

    use super::*;

    fn env_val<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn refuses_changed_bootstrap_bytes() {
        let approved = b"approved script";
        let digest = format!("{:x}", Sha256Hasher::digest(approved));
        assert!(require_digest(approved, &digest).is_ok());
        assert!(require_digest(b"changed script", &digest).is_err());
    }

    #[test]
    fn windows_installer_env_preserves_processor_arch_and_allowlist_without_leaking_secrets() {
        let parent = vec![
            ("SystemRoot".into(), r"C:\Windows".into()),
            ("PROCESSOR_ARCHITECTURE".into(), "AMD64".into()),
            (
                "LOCALAPPDATA".into(),
                r"C:\Users\david\AppData\Local".into(),
            ),
            ("APPDATA".into(), r"C:\Users\david\AppData\Roaming".into()),
            ("TEMP".into(), r"C:\Users\david\AppData\Local\Temp".into()),
            ("TMP".into(), r"C:\Users\david\AppData\Local\Temp".into()),
            ("SystemDrive".into(), "C:".into()),
            ("ComSpec".into(), r"C:\Windows\System32\cmd.exe".into()),
            ("PATHEXT".into(), ".COM;.EXE;.BAT;.CMD".into()),
            ("https_proxy".into(), "http://proxy.corp:8080".into()),
            (
                "PATH".into(),
                r"C:\untrusted\bin;C:\Windows\System32".into(),
            ),
            ("ANTHROPIC_API_KEY".into(), "sk-ant-secret".into()),
            ("GITHUB_TOKEN".into(), "ghp_secret".into()),
        ];
        let cfg = installer_config_with_env(
            InstallPlatform::Windows,
            PathBuf::from(r"C:\Users\david"),
            Path::new(r"C:\Users\david\AppData\Local\Temp\install.ps1"),
            &parent,
            "x86_64",
        )
        .expect("windows installer config");
        let CommandSpec::Argv(argv) = &cfg.command else {
            panic!("expected Argv command");
        };
        assert_eq!(
            argv[0],
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
        );
        let env = cfg.env.expect("explicit windows env");

        assert_eq!(env_val(&env, "PROCESSOR_ARCHITECTURE"), Some("AMD64"));
        assert_eq!(env_val(&env, "SystemRoot"), Some(r"C:\Windows"));
        assert_eq!(env_val(&env, "WINDIR"), Some(r"C:\Windows"));
        assert_eq!(env_val(&env, "USERPROFILE"), Some(r"C:\Users\david"));
        assert_eq!(
            env_val(&env, "LOCALAPPDATA"),
            Some(r"C:\Users\david\AppData\Local")
        );
        assert_eq!(
            env_val(&env, "APPDATA"),
            Some(r"C:\Users\david\AppData\Roaming")
        );
        assert_eq!(env_val(&env, "SystemDrive"), Some("C:"));
        assert_eq!(
            env_val(&env, "COMSPEC"),
            Some(r"C:\Windows\System32\cmd.exe")
        );
        assert_eq!(env_val(&env, "PATHEXT"), Some(".COM;.EXE;.BAT;.CMD"));
        assert_eq!(env_val(&env, "HTTPS_PROXY"), Some("http://proxy.corp:8080"));
        assert_eq!(
            env_val(&env, "PATH"),
            Some(r"C:\Windows\System32;C:\Windows\System32\WindowsPowerShell\v1.0;C:\Windows")
        );
        assert_eq!(env_val(&env, "ANTHROPIC_API_KEY"), None);
        assert_eq!(env_val(&env, "GITHUB_TOKEN"), None);
    }

    #[test]
    fn windows_installer_env_forwards_wow64_arch_and_derives_fallback_when_missing() {
        let wow64_parent = vec![
            ("SystemRoot".into(), r"C:\Windows\".into()),
            ("PROCESSOR_ARCHITECTURE".into(), "x86".into()),
            ("PROCESSOR_ARCHITEW6432".into(), "AMD64".into()),
        ];
        let wow64_cfg = installer_config_with_env(
            InstallPlatform::Windows,
            PathBuf::from(r"C:\Users\david"),
            Path::new(r"C:\Temp\install.ps1"),
            &wow64_parent,
            "x86_64",
        )
        .expect("wow64 config");
        let wow64_env = wow64_cfg.env.expect("wow64 env");
        assert_eq!(env_val(&wow64_env, "PROCESSOR_ARCHITECTURE"), Some("x86"));
        assert_eq!(env_val(&wow64_env, "PROCESSOR_ARCHITEW6432"), Some("AMD64"));
        assert_eq!(
            env_val(&wow64_env, "PATH"),
            Some(r"C:\Windows\System32;C:\Windows\System32\WindowsPowerShell\v1.0;C:\Windows")
        );

        let empty_arch_parent = vec![
            ("SystemRoot".into(), r"C:\Windows".into()),
            ("PROCESSOR_ARCHITECTURE".into(), "   ".into()),
        ];
        let fallback_x64 = installer_config_with_env(
            InstallPlatform::Windows,
            PathBuf::from(r"C:\Users\david"),
            Path::new(r"C:\Temp\install.ps1"),
            &empty_arch_parent,
            "x86_64",
        )
        .expect("fallback x64");
        assert_eq!(
            env_val(
                fallback_x64.env.as_deref().unwrap(),
                "PROCESSOR_ARCHITECTURE"
            ),
            Some("AMD64")
        );

        let fallback_arm = installer_config_with_env(
            InstallPlatform::Windows,
            PathBuf::from(r"C:\Users\david"),
            Path::new(r"C:\Temp\install.ps1"),
            &empty_arch_parent,
            "aarch64",
        )
        .expect("fallback arm64");
        assert_eq!(
            env_val(
                fallback_arm.env.as_deref().unwrap(),
                "PROCESSOR_ARCHITECTURE"
            ),
            Some("ARM64")
        );
    }

    #[test]
    fn windows_installer_env_rejects_missing_or_blank_system_root() {
        let missing = installer_config_with_env(
            InstallPlatform::Windows,
            PathBuf::from(r"C:\Users\david"),
            Path::new(r"C:\Temp\install.ps1"),
            &[("SystemRoot".into(), "  ".into())],
            "x86_64",
        );
        assert!(missing.is_err());
    }

    #[test]
    fn windows_powershell_sees_supported_cpu_arch_in_installer_env() {
        if !crate::platform::host::WINDOWS {
            return;
        }
        let home = TemporaryDirectory::new().expect("temp home");
        let script_dir = TemporaryDirectory::new().expect("temp script dir");
        let script = script_dir.path().join("check-arch.ps1");
        std::fs::write(
            &script,
            r#"$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
$arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
if ($arch -eq "AMD64" -or $arch -eq "ARM64") {
    Write-Output $arch
    exit 0
}
Write-Error "Fatal: Unsupported CPU architecture." -ErrorAction Continue
exit 1
"#,
        )
        .expect("write script");

        let cfg = installer_config(InstallPlatform::Windows, home.path().to_path_buf(), &script)
            .expect("windows installer config");
        let CommandSpec::Argv(argv) = cfg.command else {
            panic!("expected Argv command");
        };
        let out =
            crate::subprocess::capture_separate_with_env(argv, Duration::from_secs(30), cfg.env)
                .expect("spawn powershell");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.error.is_none(),
            "powershell timed out or errored: {:?}; stderr={stderr}",
            out.error
        );
        assert_eq!(
            out.exit, 0,
            "powershell failed: stdout={stdout} stderr={stderr}"
        );
        assert!(
            matches!(stdout.trim(), "AMD64" | "ARM64"),
            "unexpected arch output: {stdout:?}"
        );
    }
}
