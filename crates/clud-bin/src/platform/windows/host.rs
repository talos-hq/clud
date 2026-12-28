//! Compile-time facts about the host, as constants neutral code can branch on.

pub const WINDOWS: bool = true;
pub const UNIX: bool = false;
pub const LINUX: bool = false;
pub const MACOS: bool = false;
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

/// Open handles of this process (#3206): no cheap view on Windows.
pub fn open_fd_count() -> Option<usize> {
    None
}

/// Short terminal device name for stdin; Windows consoles do not expose POSIX
/// `/dev/pts/*` paths.
pub fn stdin_tty_name() -> Option<String> {
    None
}
