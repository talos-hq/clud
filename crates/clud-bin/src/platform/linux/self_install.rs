//! Linux half of `crate::self_install::transaction`: glibc 2.17+ eligibility.

use crate::self_install::catalog::{Arch, GnuEligibility};

pub use super::super::unix::self_install::*;

/// Whether this Linux host can run the GNU build: a non-NixOS host with the
/// standard loader and glibc 2.17+.
#[cfg(target_env = "gnu")]
pub fn gnu_eligibility(arch: Arch) -> GnuEligibility {
    use std::ffi::CStr;
    let nixos = std::fs::read_to_string("/etc/os-release")
        .ok()
        .is_some_and(|text| {
            text.lines()
                .any(|line| line.trim_matches('"') == "ID=nixos" || line == "ID=\"nixos\"")
        });
    if nixos {
        return GnuEligibility::Unverified;
    }
    let loader = match arch {
        Arch::X86_64 => "/lib64/ld-linux-x86-64.so.2",
        Arch::Aarch64 => "/lib/ld-linux-aarch64.so.1",
    };
    if !std::path::Path::new(loader).exists() {
        return GnuEligibility::Unverified;
    }
    // SAFETY: glibc returns a process-lifetime NUL-terminated version string.
    let version = unsafe { CStr::from_ptr(libc::gnu_get_libc_version()) }.to_string_lossy();
    let mut parts = version
        .split('.')
        .take(2)
        .filter_map(|part| part.parse::<u64>().ok());
    match (parts.next(), parts.next()) {
        (Some(major), Some(minor)) if (major, minor) >= (2, 17) => GnuEligibility::VerifiedGlibc217,
        _ => GnuEligibility::Unverified,
    }
}

#[cfg(target_env = "musl")]
pub fn gnu_eligibility(arch: Arch) -> GnuEligibility {
    let nixos = std::fs::read_to_string("/etc/os-release")
        .ok()
        .is_some_and(|text| {
            text.lines()
                .any(|line| line.trim_matches('"') == "ID=nixos" || line == "ID=\"nixos\"")
        });
    if nixos {
        return GnuEligibility::Unverified;
    }
    let loader = match arch {
        Arch::X86_64 => "/lib64/ld-linux-x86-64.so.2",
        Arch::Aarch64 => "/lib/ld-linux-aarch64.so.1",
    };
    if !std::path::Path::new(loader).exists() {
        return GnuEligibility::Unverified;
    }
    let Ok(process) = crate::subprocess::ManagedSubprocess::start_inheriting_env(
        vec!["/usr/bin/getconf".into(), "GNU_LIBC_VERSION".into()],
        None,
        true,
        None,
    ) else {
        return GnuEligibility::Unverified;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut output = Vec::new();
    loop {
        if std::time::Instant::now() >= deadline || output.len() > 64 {
            let _ = process.kill();
            return GnuEligibility::Unverified;
        }
        match process.read_stdout(Some(std::time::Duration::from_millis(50))) {
            running_process::ReadStatus::Line(line) => output.extend_from_slice(&line),
            running_process::ReadStatus::Timeout => {
                let _ = process.poll();
            }
            running_process::ReadStatus::Eof => break,
        }
    }
    if process.wait(Some(std::time::Duration::from_secs(1))) != Ok(0) {
        return GnuEligibility::Unverified;
    }
    let Ok(text) = std::str::from_utf8(&output) else {
        return GnuEligibility::Unverified;
    };
    let Some(version) = text.trim().strip_prefix("glibc ") else {
        return GnuEligibility::Unverified;
    };
    let Some((major, minor)) = version.split_once('.') else {
        return GnuEligibility::Unverified;
    };
    match (major.parse::<u64>(), minor.parse::<u64>()) {
        (Ok(major), Ok(minor)) if (major, minor) >= (2, 17) => GnuEligibility::VerifiedGlibc217,
        _ => GnuEligibility::Unverified,
    }
}
