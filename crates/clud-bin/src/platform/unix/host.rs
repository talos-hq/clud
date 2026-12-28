//! Shared POSIX host helpers used by `linux::host` and `macos::host`.

/// Short human-readable name of the controlling terminal on stdin (for example
/// `"pts/18"` on Linux or `"ttys003"` on macOS), stripped of any leading
/// `"/dev/"`. Returns `None` when stdin is not a TTY or `ttyname_r` fails.
pub fn stdin_tty_name() -> Option<String> {
    // SAFETY: `isatty` takes an integer file descriptor with no memory preconditions.
    if unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return None;
    }
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid writable storage of `buf.len()` bytes and `ttyname_r`
    // writes a NUL-terminated path into it on success (`0`).
    let rc = unsafe {
        libc::ttyname_r(
            libc::STDIN_FILENO,
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
        )
    };
    if rc != 0 {
        return None;
    }
    let nul = buf.iter().position(|&b| b == 0)?;
    let raw = std::str::from_utf8(&buf[..nul]).ok()?;
    let trimmed = raw.strip_prefix("/dev/").unwrap_or(raw).trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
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
