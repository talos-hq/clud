//! Pure-Rust Mach-O header reader and macOS 11.0+ compatibility audit (#3529).
//!
//! Reads only the Mach-O header and load commands (`LC_BUILD_VERSION`,
//! `LC_VERSION_MIN_MACOSX`, and `LC_LOAD_*DYLIB`) in sub-millisecond time
//! without spawning external tools or loading full binaries into memory.
//! Used both as a runtime preflight on macOS (detecting native binaries whose
//! `minos` exceeds the host OS before `dyld` aborts with `SIGABRT`) and as a
//! staging/CI audit guaranteeing that every native binary in `claude_js_fallback`
//! targets macOS 11.0 or earlier and links only baseline macOS 11.0 libraries.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Parsed `(major, minor, patch)` macOS version tuple.
pub type OsVersion = (u32, u32, u32);

/// Minimum macOS version supported on Intel (`x86_64-apple-darwin`), matching
/// `clud`'s own `MACOSX_DEPLOYMENT_TARGET=10.15` and covering 2017 Intel Macs
/// on macOS 10.15 Catalina via `node-v20.19.0-darwin-x64` (`minos = 10.15.0`)
/// and bundled `vendor/ripgrep/x64-darwin/rg` (`minos = 10.12.0`).
pub const MACOS_10_15: OsVersion = (10, 15, 0);

/// Minimum macOS version supported on Apple Silicon (`aarch64-apple-darwin`,
/// macOS 11.0 Big Sur — every Apple Silicon Mac ever shipped) and by Node.js 22.
pub const MACOS_11_0: OsVersion = (11, 0, 0);

/// Minimum macOS version required by Bun-compiled native Claude Code and
/// `opencode-ai@1.19.5` (which link `_ubrk_clone` from `/usr/lib/libicucore.A.dylib`).
pub const MACOS_13_0: OsVersion = (13, 0, 0);

/// Minimum supported macOS deployment floor for `clud` and `claude_js_fallback`
/// on this architecture (`11.0.0` on Apple Silicon, `10.15.0` on Intel Macs).
pub const fn min_macos_floor(aarch64: bool) -> OsVersion {
    if aarch64 {
        MACOS_11_0
    } else {
        MACOS_10_15
    }
}

/// Strict baseline macOS 11.0 system dylibs allowed in `claude_js_fallback`
/// Mach-O executables (`bin/node` and `vendor/ripgrep/*/rg`).
/// Explicitly excludes `/usr/lib/libicucore.A.dylib` and any non-baseline frameworks.
pub const BASELINE_MACOS_11_DYLIBS: &[&str] = &[
    "/usr/lib/libSystem.B.dylib",
    "/usr/lib/libc++.1.dylib",
    "/usr/lib/libiconv.2.dylib",
    "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation",
    "/System/Library/Frameworks/Security.framework/Versions/A/Security",
];

const MH_MAGIC_64: u32 = 0xFEED_FACF;
const FAT_MAGIC: u32 = 0xCAFE_BABE;

const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const CPU_TYPE_ARM64: u32 = 0x0100_000C;

const LC_LOAD_DYLIB: u32 = 0x0000_000C;
const LC_REEXPORT_DYLIB: u32 = 0x8000_001F;
const LC_LOAD_WEAK_DYLIB: u32 = 0x8000_0018;
const LC_LOAD_UPWARD_DYLIB: u32 = 0x8000_0023;
const LC_LAZY_LOAD_DYLIB: u32 = 0x0000_0020;
const LC_VERSION_MIN_MACOSX: u32 = 0x0000_0024;
const LC_BUILD_VERSION: u32 = 0x0000_0032;

const MACHO64_HEADER_LEN: usize = 32;
const MAX_HEADER_READ: usize = 256 * 1024;

/// Extracted Mach-O deployment target and linked dynamic libraries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachoInfo {
    pub minos: Option<OsVersion>,
    pub sdk: Option<OsVersion>,
    pub dylibs: Vec<String>,
}

/// Format an [`OsVersion`] as `major.minor.patch`.
pub fn format_os_version(version: OsVersion) -> String {
    format!("{}.{}.{}", version.0, version.1, version.2)
}

/// Parse a dotted macOS product version string (`"12.7.6"`, `"13.0"`, `"15"`).
pub fn parse_os_version(raw: &str) -> Option<OsVersion> {
    let trimmed = raw.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = match parts.next() {
        Some(part) => part.parse::<u32>().ok()?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(part) => part.parse::<u32>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn decode_packed_version(packed: u32) -> OsVersion {
    (packed >> 16, (packed >> 8) & 0xFF, packed & 0xFF)
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes(slice.try_into().ok()?))
}

fn parse_thin_macho64(bytes: &[u8]) -> Option<MachoInfo> {
    if read_u32_le(bytes, 0)? != MH_MAGIC_64 {
        return None;
    }
    let ncmds = read_u32_le(bytes, 16)? as usize;
    let sizeofcmds = read_u32_le(bytes, 20)? as usize;
    let end = MACHO64_HEADER_LEN.checked_add(sizeofcmds)?.min(bytes.len());

    let mut off = MACHO64_HEADER_LEN;
    let mut minos = None;
    let mut sdk = None;
    let mut dylibs = Vec::new();

    for _ in 0..ncmds {
        if off.checked_add(8)? > end {
            break;
        }
        let cmd = read_u32_le(bytes, off)?;
        let cmdsize = read_u32_le(bytes, off + 4)? as usize;
        if cmdsize < 8 || off.checked_add(cmdsize)? > end {
            break;
        }
        match cmd {
            LC_BUILD_VERSION if cmdsize >= 20 => {
                minos = Some(decode_packed_version(read_u32_le(bytes, off + 12)?));
                sdk = Some(decode_packed_version(read_u32_le(bytes, off + 16)?));
            }
            LC_VERSION_MIN_MACOSX if cmdsize >= 16 => {
                minos = Some(decode_packed_version(read_u32_le(bytes, off + 8)?));
                sdk = Some(decode_packed_version(read_u32_le(bytes, off + 12)?));
            }
            LC_LOAD_DYLIB | LC_REEXPORT_DYLIB | LC_LOAD_WEAK_DYLIB | LC_LOAD_UPWARD_DYLIB
            | LC_LAZY_LOAD_DYLIB
                if cmdsize >= 24 =>
            {
                let name_off = read_u32_le(bytes, off + 8)? as usize;
                if (24..cmdsize).contains(&name_off) {
                    let raw = &bytes[off + name_off..off + cmdsize];
                    let nul = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                    let path = String::from_utf8_lossy(&raw[..nul]).into_owned();
                    if !path.is_empty() {
                        dylibs.push(path);
                    }
                }
            }
            _ => {}
        }
        off += cmdsize;
    }

    Some(MachoInfo { minos, sdk, dylibs })
}

fn fat_slice_offset(header: &[u8], prefer_arm64: bool) -> Option<u64> {
    let magic = read_u32_be(header, 0)?;
    if magic != FAT_MAGIC {
        return None;
    }
    let nfat = read_u32_be(header, 4)? as usize;
    let preferred_cpu = if prefer_arm64 {
        CPU_TYPE_ARM64
    } else {
        CPU_TYPE_X86_64
    };
    let mut fallback = None;
    for index in 0..nfat.min(32) {
        let base = 8 + index * 20;
        let cputype = read_u32_be(header, base)?;
        let offset = u64::from(read_u32_be(header, base + 8)?);
        if cputype == preferred_cpu {
            return Some(offset);
        }
        if fallback.is_none() && (cputype == CPU_TYPE_ARM64 || cputype == CPU_TYPE_X86_64) {
            fallback = Some(offset);
        }
    }
    fallback
}

/// Parse a 64-bit thin or universal/fat Mach-O byte slice.
pub fn parse_macho_bytes(bytes: &[u8], prefer_arm64: bool) -> Option<MachoInfo> {
    if bytes.len() < 8 {
        return None;
    }
    if read_u32_le(bytes, 0) == Some(MH_MAGIC_64) {
        return parse_thin_macho64(bytes);
    }
    if read_u32_be(bytes, 0) == Some(FAT_MAGIC) {
        let offset = usize::try_from(fat_slice_offset(bytes, prefer_arm64)?).ok()?;
        return parse_thin_macho64(bytes.get(offset..)?);
    }
    None
}

/// Inspect a Mach-O file on disk without reading the whole executable into RAM.
pub fn inspect_macho_file(path: &Path, prefer_arm64: bool) -> Option<MachoInfo> {
    let mut file = File::open(path).ok()?;
    let mut magic_buf = [0u8; 4];
    file.read_exact(&mut magic_buf).ok()?;
    let le = u32::from_le_bytes(magic_buf);
    let be = u32::from_be_bytes(magic_buf);

    let slice_offset = if le == MH_MAGIC_64 {
        0_u64
    } else if be == FAT_MAGIC {
        let mut fat_head = [0u8; 8 + 32 * 20];
        file.seek(SeekFrom::Start(0)).ok()?;
        let n = read_up_to(&mut file, &mut fat_head)?;
        fat_slice_offset(&fat_head[..n], prefer_arm64)?
    } else {
        return None;
    };

    file.seek(SeekFrom::Start(slice_offset)).ok()?;
    let mut thin_head = [0u8; MACHO64_HEADER_LEN];
    file.read_exact(&mut thin_head).ok()?;
    if read_u32_le(&thin_head, 0)? != MH_MAGIC_64 {
        return None;
    }
    let sizeofcmds = read_u32_le(&thin_head, 20)? as usize;
    let total = MACHO64_HEADER_LEN
        .checked_add(sizeofcmds)?
        .min(MAX_HEADER_READ);

    let mut buf = vec![0u8; total];
    buf[..MACHO64_HEADER_LEN].copy_from_slice(&thin_head);
    let read = if total > MACHO64_HEADER_LEN {
        read_up_to(&mut file, &mut buf[MACHO64_HEADER_LEN..])?
    } else {
        0
    };
    parse_thin_macho64(&buf[..MACHO64_HEADER_LEN + read])
}

fn read_up_to(file: &mut File, buf: &mut [u8]) -> Option<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(total)
}

/// If `path` is a Mach-O executable whose `minos` exceeds `host_version`,
/// return `Some(minos)`. Non-Mach-O files (e.g. `#!` scripts) return `None`.
pub fn binary_exceeds_macos(
    path: &Path,
    host_version: OsVersion,
    prefer_arm64: bool,
) -> Option<OsVersion> {
    let info = inspect_macho_file(path, prefer_arm64)?;
    let minos = info.minos?;
    (minos > host_version).then_some(minos)
}

/// Audit a single Mach-O binary against `max_minos` and baseline macOS system
/// dylib rules.
pub fn audit_macos_binary(path: &Path, info: &MachoInfo, max_minos: OsVersion) -> Vec<String> {
    let mut violations = Vec::new();
    match info.minos {
        Some(minos) if minos > max_minos => violations.push(format!(
            "{}: Mach-O minos {} exceeds macOS {} floor",
            path.display(),
            format_os_version(minos),
            format_os_version(max_minos),
        )),
        None => violations.push(format!(
            "{}: missing Mach-O LC_BUILD_VERSION / LC_VERSION_MIN_MACOSX minos",
            path.display()
        )),
        Some(_) => {}
    }
    for dylib in &info.dylibs {
        if !BASELINE_MACOS_11_DYLIBS.contains(&dylib.as_str()) {
            violations.push(format!(
                "{}: links non-baseline macOS dylib {dylib}",
                path.display()
            ));
        }
    }
    violations
}

/// Walk `root` and audit every Mach-O binary inside it against `max_minos`
/// (`MACOS_10_15` on Intel Catalina or `MACOS_11_0` on macOS 11+ / arm64) and
/// baseline macOS system dylibs only.
pub fn audit_macos_tree(
    root: &Path,
    max_minos: OsVersion,
    prefer_arm64: bool,
) -> Result<Vec<PathBuf>, Vec<String>> {
    let mut audited = Vec::new();
    let mut violations = Vec::new();
    audit_dir_recursive(root, max_minos, prefer_arm64, &mut audited, &mut violations);
    if violations.is_empty() {
        Ok(audited)
    } else {
        Err(violations)
    }
}

/// Walk `root` and audit every Mach-O binary inside it for strict macOS 11.0
/// compatibility (`minos <= 11.0.0` and baseline macOS 11.0 system dylibs only).
pub fn audit_macos_11_tree(root: &Path, prefer_arm64: bool) -> Result<Vec<PathBuf>, Vec<String>> {
    audit_macos_tree(root, MACOS_11_0, prefer_arm64)
}

fn audit_dir_recursive(
    dir: &Path,
    max_minos: OsVersion,
    prefer_arm64: bool,
    audited: &mut Vec<PathBuf>,
    violations: &mut Vec<String>,
) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            violations.push(format!(
                "cannot read audit directory {}: {err}",
                dir.display()
            ));
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            audit_dir_recursive(&path, max_minos, prefer_arm64, audited, violations);
        } else if meta.is_file() {
            if let Some(info) = inspect_macho_file(&path, prefer_arm64) {
                audited.push(path.clone());
                violations.extend(audit_macos_binary(&path, &info, max_minos));
            }
        }
    }
}

#[cfg(test)]
#[path = "macho_compat_tests.rs"]
mod tests;
