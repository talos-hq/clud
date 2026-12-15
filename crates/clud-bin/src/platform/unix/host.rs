//! Compile-time facts about the host, as constants neutral code can branch on.

pub const WINDOWS: bool = false;
pub const UNIX: bool = true;
pub const LINUX: bool = cfg!(target_os = "linux");
pub const MACOS: bool = cfg!(target_os = "macos");
pub const AARCH64: bool = cfg!(target_arch = "aarch64");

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

/// Open file descriptors of this process (#3206), or `None` where there is no
/// cheap view of them (everything but Linux).
pub fn open_fd_count() -> Option<usize> {
    if !LINUX {
        return None;
    }
    std::fs::read_dir("/proc/self/fd").ok().map(Iterator::count)
}
