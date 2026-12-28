//! Shared POSIX CPU-feature probe and arch facts used by `linux::host` and `macos::host`.

pub use super::super::{HostArch, HostOs};

/// Compile-time host CPU architecture.
#[must_use]
pub const fn host_arch() -> HostArch {
    #[cfg(target_arch = "x86_64")]
    {
        HostArch::X86_64
    }
    #[cfg(target_arch = "aarch64")]
    {
        HostArch::Aarch64
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        HostArch::Other(std::env::consts::ARCH)
    }
}

/// x86_64 instruction set features commonly required by precompiled native
/// runtimes (x86-64-v2/Bun baseline plus AVX/AVX2) that are absent on this
/// CPU. Always empty off x86_64.
pub fn missing_x86_features() -> Vec<&'static str> {
    #[cfg(target_arch = "x86_64")]
    {
        let mut missing = Vec::new();
        if !std::arch::is_x86_feature_detected!("sse3") {
            missing.push("sse3");
        }
        if !std::arch::is_x86_feature_detected!("ssse3") {
            missing.push("ssse3");
        }
        if !std::arch::is_x86_feature_detected!("sse4.1") {
            missing.push("sse4.1");
        }
        if !std::arch::is_x86_feature_detected!("sse4.2") {
            missing.push("sse4.2");
        }
        if !std::arch::is_x86_feature_detected!("popcnt") {
            missing.push("popcnt");
        }
        if !std::arch::is_x86_feature_detected!("avx") {
            missing.push("avx");
        }
        if !std::arch::is_x86_feature_detected!("avx2") {
            missing.push("avx2");
        }
        missing
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        Vec::new()
    }
}
