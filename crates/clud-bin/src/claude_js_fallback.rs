//! Pure-JS Node.js fallback for Claude Code when the native binary crashes on
//! unsupported CPU instruction sets (e.g. `SIGILL` exit 132 or `SIGABRT` exit
//! 134 on x86_64 hosts/VMs lacking x86-64-v2/SSE4.2/AVX/AVX2; #3039).
//!
//! Anthropic's native Claude Code binary (2.1.113+) requires modern x86_64
//! instruction set extensions, and `@anthropic-ai/claude-code@2.1.113+` on npm
//! wraps that same native binary. `@anthropic-ai/claude-code@2.1.112` is the
//! final pure-JavaScript (`cli.js`) release and runs cleanly on baseline
//! x86_64 CPUs under Node.js (verified under `qemu-x86_64 -cpu qemu64`).
//!
//! Because fresh Linux desktops rarely have Node.js/npm preinstalled, clud
//! installs a SHA-256 verified private Node.js runtime (`v22.23.5`) alongside
//! `@anthropic-ai/claude-code@2.1.112` under `~/.clud/harnesses/claude-js/`
//! without touching system Node or global npm state. Startup is slower than
//! the native binary, which is an intentional compatibility tradeoff.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use flate2::read::GzDecoder;
use kernal_api::hash::Sha256Hasher;
use running_process::ReadStatus;
use tar::{Archive, EntryType};

use crate::platform::host;
use crate::subprocess;
use crate::win_creation_flags::invisible_helper_creationflags;

/// Final pure-JS (`cli.js`) release of `@anthropic-ai/claude-code` on npm.
pub const CLAUDE_JS_PACKAGE: &str = "@anthropic-ai/claude-code";
pub const CLAUDE_JS_VERSION: &str = "2.1.112";

/// Pinned OpenCode npm package and version used for managed fallback installs.
pub const OPENCODE_PACKAGE: &str = "opencode-ai";
pub const OPENCODE_VERSION: &str = "1.19.5";

/// Explicit opt-in environment variable forcing clud's pinned pure-JS Claude
/// Code runtime (`node-v22.23.5` + `@anthropic-ai/claude-code@2.1.112`; #3529).
pub const FORCE_ENV: &str = "CLUD_CLAUDE_JS_FALLBACK";

/// Official baseline x86_64/arm64 Node.js LTS release (ships both `node` and
/// `npm`, verified to run cleanly on `qemu64` without SSE3/SSE4.2/AVX/AVX2
/// and compiled with macOS `minos = 11.0.0` on darwin-arm64 and darwin-x64).
pub const NODE_VERSION: &str = "22.23.5";

/// Official Node.js 20 LTS release for legacy 2017 Intel Macs on macOS 10.15
/// Catalina (`darwin-x64` Mach-O `minos = 10.15.0`, linking only
/// `CoreFoundation`, `libSystem.B.dylib`, and `libc++.1.dylib`; #3529).
pub const LEGACY_INTEL_MACOS_NODE_VERSION: &str = "20.19.0";
pub const LEGACY_INTEL_MACOS_NODE_SHA256: &str =
    "a8554af97d6491fdbdabe63d3a1cfb9571228d25a3ad9aed2df856facb131b20";

/// True when the operator explicitly requested the pinned pure-JS Claude Code
/// runtime via `CLUD_CLAUDE_JS_FALLBACK=1` (#3529).
pub fn force_requested() -> bool {
    std::env::var(FORCE_ENV).ok().is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// If `path` is a Mach-O native binary whose deployment target (`minos`)
/// exceeds `host_macos`, return an actionable compatibility diagnostic (#3529).
pub fn needs_macos_fallback(
    path: &Path,
    host_macos: Option<crate::macho_compat::OsVersion>,
    aarch64: bool,
) -> Option<String> {
    let host = host_macos?;
    let minos = crate::macho_compat::binary_exceeds_macos(path, host, aarch64)?;
    Some(format!(
        "native binary at {} requires macOS {} but this host is running macOS {}",
        path.display(),
        crate::macho_compat::format_os_version(minos),
        crate::macho_compat::format_os_version(host),
    ))
}

/// Actionable error when attempting to run or install `opencode-ai@1.19.5` on
/// macOS `< 13.0` (`opencode-darwin-{arm64,x64}@1.19.5` has `minos = 13.0.0`
/// and links `_ubrk_clone` from `/usr/lib/libicucore.A.dylib`; #3529).
pub fn opencode_macos_incompatibility(
    host_macos: Option<crate::macho_compat::OsVersion>,
) -> Option<String> {
    let host = host_macos?;
    if host >= crate::macho_compat::MACOS_13_0 {
        return None;
    }
    Some(format!(
        "OpenCode ({OPENCODE_PACKAGE}@{OPENCODE_VERSION}) requires macOS 13.0+ \
         (Mach-O minos 13.0.0 / _ubrk_clone in libicucore.A.dylib), but this host is \
         running macOS {}. Use Claude Code instead (e.g. `clud` or \
         `{FORCE_ENV}=1 clud`), which automatically uses clud's macOS 10.15+ (Intel) / \
         11.0+ (Apple Silicon) pure-JS fallback ({CLAUDE_JS_PACKAGE}@{CLAUDE_JS_VERSION} \
         on Node v{LEGACY_INTEL_MACOS_NODE_VERSION}/v{NODE_VERSION}).",
        crate::macho_compat::format_os_version(host),
    ))
}

/// Root of clud-managed OpenCode installations (used when global `npm` is absent).
pub fn managed_opencode_root(home: &Path) -> PathBuf {
    home.join(".clud").join("harnesses").join("opencode")
}

/// Versioned private prefix for the pinned OpenCode build.
pub fn managed_opencode_prefix(home: &Path) -> PathBuf {
    managed_opencode_root(home).join(OPENCODE_VERSION)
}

/// Wrapper executable inside the managed OpenCode prefix (`.../bin/opencode`).
pub fn managed_opencode_executable(home: &Path) -> PathBuf {
    managed_opencode_prefix(home).join("bin").join("opencode")
}

/// Find an already-installed managed OpenCode wrapper for this user.
pub fn discover_managed_opencode() -> Option<PathBuf> {
    if host::WINDOWS {
        return None;
    }
    let home = crate::home::user_home()?;
    discover_managed_opencode_in(&home)
}

pub fn discover_managed_opencode_in(home: &Path) -> Option<PathBuf> {
    let exe = managed_opencode_executable(home);
    exe.is_file().then_some(exe)
}

/// `--version` probes are not installs and keep a fixed cap. The Node.js
/// download and `npm install` have no total deadline, only stall detection
/// (DD-246).
const VERIFY_TIMEOUT: Duration = Duration::from_secs(60);
/// How often an `npm install` samples its directories for growth.
const GROWTH_SAMPLE: Duration = Duration::from_secs(2);

/// Pinned Node.js archive descriptor for the current POSIX host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeArchive {
    pub node_version: &'static str,
    pub platform_tag: &'static str,
    pub sha256: &'static str,
}

impl NodeArchive {
    pub fn url(self) -> String {
        format!(
            "https://nodejs.org/dist/v{}/node-v{}-{}.tar.gz",
            self.node_version, self.node_version, self.platform_tag
        )
    }

    /// Maximum Mach-O `minos` guaranteed by this Node archive on macOS.
    pub fn macos_minos_floor(self) -> crate::macho_compat::OsVersion {
        if self.node_version == LEGACY_INTEL_MACOS_NODE_VERSION {
            crate::macho_compat::MACOS_10_15
        } else {
            crate::macho_compat::MACOS_11_0
        }
    }
}

/// Official Node.js `v22.23.5` tarball descriptor for `(linux, macos, aarch64)`.
pub fn node_archive_for(linux: bool, macos: bool, aarch64: bool) -> Option<NodeArchive> {
    match (linux, macos, aarch64) {
        (true, false, false) => Some(NodeArchive {
            node_version: NODE_VERSION,
            platform_tag: "linux-x64",
            sha256: "c54118104acc524633b5abe106bbf44a53126ec8b4e5fa105cb92b5d7de8a1a1",
        }),
        (true, false, true) => Some(NodeArchive {
            node_version: NODE_VERSION,
            platform_tag: "linux-arm64",
            sha256: "8bd3dc69eee8f3f226315a80d7d1d4faccf217a4c8fae500168ac2e38f3bdba3",
        }),
        (false, true, false) => Some(NodeArchive {
            node_version: NODE_VERSION,
            platform_tag: "darwin-x64",
            sha256: "c53383238206b9ae4db23c5d8a63645e2e753bec8ab51a49cc81939aa64e9422",
        }),
        (false, true, true) => Some(NodeArchive {
            node_version: NODE_VERSION,
            platform_tag: "darwin-arm64",
            sha256: "e7131995759b61a0170b646010d2ad35a5d37b4cb0d471f3e8317eac6f742f3d",
        }),
        _ => None,
    }
}

/// Select the pinned Node.js archive for `(linux, macos, aarch64)` taking
/// `host_macos` into account: on Intel Macs running macOS 10.15 Catalina
/// (e.g. 2017 Intel Macs), selects `node-v20.19.0-darwin-x64` (`minos = 10.15.0`)
/// instead of `node-v22.23.5-darwin-x64` (`minos = 11.0.0`; #3529).
pub fn node_archive_for_macos(
    linux: bool,
    macos: bool,
    aarch64: bool,
    host_macos: Option<crate::macho_compat::OsVersion>,
) -> Option<NodeArchive> {
    if macos
        && !aarch64
        && host_macos.is_some_and(|v| {
            v >= crate::macho_compat::MACOS_10_15 && v < crate::macho_compat::MACOS_11_0
        })
    {
        return Some(NodeArchive {
            node_version: LEGACY_INTEL_MACOS_NODE_VERSION,
            platform_tag: "darwin-x64",
            sha256: LEGACY_INTEL_MACOS_NODE_SHA256,
        });
    }
    node_archive_for(linux, macos, aarch64)
}

/// Result of a completed Node.js pure-JS fallback installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsFallbackInstall {
    pub prefix: PathBuf,
    pub binary: PathBuf,
    pub link: Option<PathBuf>,
}

/// Root of every managed pure-JS Claude Code installation.
pub fn managed_root(home: &Path) -> PathBuf {
    home.join(".clud").join("harnesses").join("claude-js")
}

/// Versioned private prefix for the pinned pure-JS Claude Code build.
pub fn managed_prefix(home: &Path) -> PathBuf {
    managed_root(home).join(CLAUDE_JS_VERSION)
}

/// Wrapper executable inside the managed prefix (`.../bin/claude`).
pub fn managed_executable(home: &Path) -> PathBuf {
    managed_prefix(home).join("bin").join("claude")
}

/// Find an already-installed pure-JS fallback wrapper for this user.
pub fn discover() -> Option<PathBuf> {
    if host::WINDOWS {
        return None;
    }
    let home = crate::home::user_home()?;
    discover_in(&home)
}

pub fn discover_in(home: &Path) -> Option<PathBuf> {
    let exe = managed_executable(home);
    exe.is_file().then_some(exe)
}

/// Node.js majors that can run the pure-JS `@anthropic-ai/claude-code`
/// release. Node.js 25 removed `SlowBuffer` (DEP0030), which the bundled
/// `safe-buffer` / `buffer-equal-constant-time` still reference, crashing
/// claude-code at startup with `TypeError: Cannot read properties of
/// undefined (reading 'prototype')` (#3306). Node.js below 18 lacks APIs
/// Claude Code requires.
pub const MIN_SUPPORTED_NODE_MAJOR: u32 = 18;
pub const MAX_SUPPORTED_NODE_MAJOR: u32 = 24;

/// Whether `path` is a Node.js-script `claude` whose interpreter cannot run
/// it, so clud should engage its private Node.js fallback instead (#3306).
/// Native binaries and clud's own `/bin/sh` wrapper return `false`.
pub fn needs_node_fallback(path: &Path) -> bool {
    if host::WINDOWS {
        return false;
    }
    let Some(interpreter) = node_interpreter_for(path) else {
        return false;
    };
    let version = crate::backend_bootstrap::run_captured_command_with_deadline(
        vec![
            interpreter.to_string_lossy().into_owned(),
            "--version".to_string(),
        ],
        Duration::from_secs(10),
    );
    let Ok((0, output)) = version else {
        return false;
    };
    parse_node_major(&output).is_some_and(|major| !node_major_supported(major))
}

/// The `node` binary a `#!` script names, resolved from its shebang line.
fn node_interpreter_for(script: &Path) -> Option<PathBuf> {
    let mut file = File::open(script).ok()?;
    let mut buf = [0u8; 256];
    let read = file.read(&mut buf).ok()?;
    let head = String::from_utf8_lossy(&buf[..read]);
    let interpreter = node_shebang_interpreter(head.lines().next()?)?;
    if interpreter.contains('/') {
        let path = PathBuf::from(&interpreter);
        path.is_file().then_some(path)
    } else {
        which::which(&interpreter).ok()
    }
}

fn node_shebang_interpreter(first_line: &str) -> Option<String> {
    let rest = first_line.strip_prefix("#!")?.trim();
    let mut parts = rest.split_whitespace();
    let first = parts.next()?;
    let base = Path::new(first).file_name()?.to_string_lossy();
    if base == "env" {
        let candidate = parts.find(|part| !part.starts_with('-'))?;
        let name = Path::new(candidate).file_name()?.to_string_lossy();
        return name.starts_with("node").then(|| candidate.to_string());
    }
    base.starts_with("node").then(|| first.to_string())
}

fn parse_node_major(output: &str) -> Option<u32> {
    output.lines().find_map(|line| {
        let version = line.trim().strip_prefix('v')?;
        version.split('.').next()?.parse().ok()
    })
}

fn node_major_supported(major: u32) -> bool {
    (MIN_SUPPORTED_NODE_MAJOR..=MAX_SUPPORTED_NODE_MAJOR).contains(&major)
}

/// Yellow warning printed when engaging the Node.js compatibility fallback.
pub fn engaged_warning(diagnostic: &str, prefix: &Path) -> String {
    engaged_warning_for_node(diagnostic, prefix, NODE_VERSION)
}

/// Yellow warning printed when engaging the Node.js compatibility fallback with
/// an explicit Node.js version (e.g. `LEGACY_INTEL_MACOS_NODE_VERSION` on
/// macOS 10.15 Catalina Intel hosts; #3529).
pub fn engaged_warning_for_node(diagnostic: &str, prefix: &Path, node_version: &str) -> String {
    format!(
        "\x1b[33m[clud] WARNING: {diagnostic}. Falling back to a private Node.js \
         (v{node_version}) + pure-JS {CLAUDE_JS_PACKAGE}@{CLAUDE_JS_VERSION} install at {} \
         (slower startup, compatible with older CPUs and macOS 10.15+/11+)\x1b[0m",
        prefix.display()
    )
}

/// Yellow notice printed after the Node.js compatibility fallback succeeds.
pub fn installed_warning(done: &JsFallbackInstall) -> String {
    let location = match &done.link {
        Some(link) => format!("{} (linked from {})", done.binary.display(), link.display()),
        None => done.binary.display().to_string(),
    };
    format!(
        "\x1b[33m[clud] WARNING: Claude Code {CLAUDE_JS_VERSION} (Node.js compatibility build) \
         is installed at {location}; startup is slower than the native binary\x1b[0m"
    )
}

/// Build the argv that runs the private `node` on the private `npm-cli.js` to
/// install the pure-JS Claude Code package without native optional addons.
pub fn npm_install_argv(node_bin: &Path, npm_cli: &Path, app_dir: &Path) -> Vec<String> {
    vec![
        node_bin.to_string_lossy().into_owned(),
        npm_cli.to_string_lossy().into_owned(),
        "install".to_string(),
        "--prefix".to_string(),
        app_dir.to_string_lossy().into_owned(),
        "--omit=optional".to_string(),
        "--no-fund".to_string(),
        "--no-audit".to_string(),
        "--no-save".to_string(),
        "--loglevel=error".to_string(),
        // npm's own fetch timeout bounds a whole tarball; clud watches for
        // stalls instead (DD-246).
        "--fetch-timeout=0".to_string(),
        format!("{CLAUDE_JS_PACKAGE}@{CLAUDE_JS_VERSION}"),
    ]
}

/// POSIX single-quote escaping for shell wrapper paths.
fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Build the POSIX wrapper script that execs the private Node runtime on the
/// installed `cli.js`. Uses final absolute paths so symlinks from
/// `~/.local/bin/claude` always resolve reliably.
pub fn wrapper_script(node_bin: &Path, cli_js: &Path) -> String {
    format!(
        "#!/bin/sh\nexec {} {} \"$@\"\n",
        shell_single_quote(&node_bin.to_string_lossy()),
        shell_single_quote(&cli_js.to_string_lossy()),
    )
}

/// Remove the optional voice-only `vendor/audio-capture` addon (`minos = 11.7.1`)
/// from the staged pure-JS Claude Code tree so every remaining Mach-O binary in
/// the fallback prefix (`bin/node`, `vendor/ripgrep/*/rg`) satisfies strict
/// macOS 11.0 compatibility (#3529).
pub fn prune_optional_darwin_audio_addon(app_dir: &Path) {
    let audio_dir = app_dir
        .join("node_modules")
        .join("@anthropic-ai")
        .join("claude-code")
        .join("vendor")
        .join("audio-capture");
    let _ = fs::remove_dir_all(audio_dir);
}

/// Path to the platform's bundled ripgrep binary inside `@anthropic-ai/claude-code`.
pub fn bundled_ripgrep_in(
    app_dir: &Path,
    macos: bool,
    linux: bool,
    aarch64: bool,
) -> Option<PathBuf> {
    let subdir = match (macos, linux, aarch64) {
        (true, false, true) => "arm64-darwin",
        (true, false, false) => "x64-darwin",
        (false, true, true) => "arm64-linux",
        (false, true, false) => "x64-linux",
        _ => return None,
    };
    Some(
        app_dir
            .join("node_modules")
            .join("@anthropic-ai")
            .join("claude-code")
            .join("vendor")
            .join("ripgrep")
            .join(subdir)
            .join("rg"),
    )
}

/// Install private Node.js + `@anthropic-ai/claude-code@2.1.112` into
/// `<home>/.clud/harnesses/claude-js/2.1.112` and link `~/.local/bin/claude`.
pub fn install(home: &Path) -> Result<JsFallbackInstall, String> {
    let host_macos = host::macos_version();
    if host::MACOS {
        let floor = crate::macho_compat::min_macos_floor(host::AARCH64);
        if let Some(ver) = host_macos {
            if ver < floor {
                return Err(format!(
                    "macOS {} is below the {} minimum required by clud's Node.js compatibility fallback",
                    crate::macho_compat::format_os_version(ver),
                    crate::macho_compat::format_os_version(floor),
                ));
            }
        }
    }
    let archive = node_archive_for_macos(host::LINUX, host::MACOS, host::AARCH64, host_macos)
        .ok_or_else(|| {
            "private Node.js fallback is only supported on Linux and macOS".to_string()
        })?;
    let prefix = managed_prefix(home);
    let binary = managed_executable(home);
    if binary.is_file() {
        verify_executable(&binary)?;
        let link = link_into_local_bin(&binary, home);
        return Ok(JsFallbackInstall {
            prefix,
            binary,
            link,
        });
    }

    let root = managed_root(home);
    fs::create_dir_all(&root).map_err(|e| format!("cannot create {}: {e}", root.display()))?;
    let staging = root.join(format!(
        "{CLAUDE_JS_VERSION}.staging-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&staging);
    let staged = stage_install(archive, &staging, &prefix).and_then(|()| {
        crate::self_install::transaction::rename_when_released(&staging, &prefix).map_err(|e| {
            format!(
                "cannot move fallback install into {}: {e}",
                prefix.display()
            )
        })
    });
    if staged.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    staged?;
    verify_executable(&binary)?;
    let link = link_into_local_bin(&binary, home);
    Ok(JsFallbackInstall {
        prefix,
        binary,
        link,
    })
}

fn stage_install(archive: NodeArchive, staging: &Path, final_prefix: &Path) -> Result<(), String> {
    fs::create_dir_all(staging).map_err(|e| format!("cannot create {}: {e}", staging.display()))?;
    let tarball = staging.join("node.tar.gz");
    download_verified_tarball(&archive.url(), archive.sha256, &tarball)?;

    let staged_node = staging.join("node");
    extract_strip_first(&tarball, &staged_node)?;
    let _ = fs::remove_file(&tarball);

    let staged_node_bin = staged_node.join("bin").join("node");
    let staged_npm_cli = staged_node
        .join("lib")
        .join("node_modules")
        .join("npm")
        .join("bin")
        .join("npm-cli.js");
    if !staged_node_bin.is_file() || !staged_npm_cli.is_file() {
        return Err("extracted Node.js archive is missing bin/node or npm-cli.js".to_string());
    }

    let staged_app = staging.join("app");
    let npm_cache = staging.join("npm-cache");
    fs::create_dir_all(&staged_app)
        .map_err(|e| format!("cannot create {}: {e}", staged_app.display()))?;
    install_npm_package(&staged_node_bin, &staged_npm_cli, &staged_app, &npm_cache)?;
    let _ = fs::remove_dir_all(&npm_cache);
    prune_optional_darwin_audio_addon(&staged_app);

    let staged_cli_js = cli_js_in(&staged_app);
    if !staged_cli_js.is_file() {
        return Err(format!(
            "npm install finished but {} is missing",
            staged_cli_js.display()
        ));
    }
    if host::MACOS {
        let floor = archive.macos_minos_floor();
        if let Err(violations) =
            crate::macho_compat::audit_macos_tree(staging, floor, host::AARCH64)
        {
            return Err(format!(
                "staged macOS fallback failed macOS {} binary compatibility audit: {}",
                crate::macho_compat::format_os_version(floor),
                violations.join("; ")
            ));
        }
    }
    verify_staged_cli(&staged_node_bin, &staged_cli_js)?;
    verify_staged_ripgrep(&staged_app)?;

    let final_node_bin = final_prefix.join("node").join("bin").join("node");
    let final_cli_js = cli_js_in(&final_prefix.join("app"));
    write_wrapper(
        &staging.join("bin").join("claude"),
        &final_node_bin,
        &final_cli_js,
    )
}

fn verify_staged_ripgrep(staged_app: &Path) -> Result<(), String> {
    let Some(rg) = bundled_ripgrep_in(staged_app, host::MACOS, host::LINUX, host::AARCH64) else {
        return Ok(());
    };
    if !rg.is_file() {
        return Ok(());
    }
    let _ = crate::platform::shim_fs::set_mode(&rg, 0o755);
    let argv = vec![rg.to_string_lossy().into_owned(), "--version".to_string()];
    let (code, output) = run_captured_bounded(argv, None, Bound::Total(VERIFY_TIMEOUT))?;
    if code != 0 {
        return Err(format!(
            "bundled ripgrep ({}) --version exited with {code}: {}",
            rg.display(),
            tail(&output)
        ));
    }
    Ok(())
}

/// Install `opencode-ai@1.19.5` using a private SHA-256-verified Node.js
/// runtime into `<home>/.clud/harnesses/opencode/1.19.5` and link
/// `~/.local/bin/opencode` when global `npm` is absent (#3529).
pub fn install_opencode_managed(home: &Path) -> Result<PathBuf, String> {
    if let Some(err) = opencode_macos_incompatibility(host::macos_version()) {
        return Err(err);
    }
    let archive = node_archive_for(host::LINUX, host::MACOS, host::AARCH64).ok_or_else(|| {
        "managed OpenCode install is only supported on Linux and macOS".to_string()
    })?;
    let prefix = managed_opencode_prefix(home);
    let binary = managed_opencode_executable(home);
    if binary.is_file() {
        verify_opencode_executable(&binary, None)?;
        let _ = link_named_into_local_bin(&binary, home, "opencode");
        return Ok(binary);
    }
    let root = managed_opencode_root(home);
    fs::create_dir_all(&root).map_err(|e| format!("cannot create {}: {e}", root.display()))?;
    let staging = root.join(format!("{OPENCODE_VERSION}.staging-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    let staged = stage_opencode_install(archive, &staging, &prefix).and_then(|()| {
        crate::self_install::transaction::rename_when_released(&staging, &prefix).map_err(|e| {
            format!(
                "cannot move managed OpenCode install into {}: {e}",
                prefix.display()
            )
        })
    });
    if staged.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    staged?;
    let _ = link_named_into_local_bin(&binary, home, "opencode");
    Ok(binary)
}

fn stage_opencode_install(
    archive: NodeArchive,
    staging: &Path,
    final_prefix: &Path,
) -> Result<(), String> {
    fs::create_dir_all(staging).map_err(|e| format!("cannot create {}: {e}", staging.display()))?;
    let tarball = staging.join("node.tar.gz");
    download_verified_tarball(&archive.url(), archive.sha256, &tarball)?;
    let staged_node = staging.join("node");
    extract_strip_first(&tarball, &staged_node)?;
    let _ = fs::remove_file(&tarball);

    let staged_node_bin = staged_node.join("bin").join("node");
    let staged_npm_cli = staged_node
        .join("lib")
        .join("node_modules")
        .join("npm")
        .join("bin")
        .join("npm-cli.js");
    if !staged_node_bin.is_file() || !staged_npm_cli.is_file() {
        return Err("extracted Node.js archive is missing bin/node or npm-cli.js".to_string());
    }

    let staged_app = staging.join("app");
    let npm_cache = staging.join("npm-cache");
    fs::create_dir_all(&staged_app)
        .map_err(|e| format!("cannot create {}: {e}", staged_app.display()))?;
    let argv = vec![
        staged_node_bin.to_string_lossy().into_owned(),
        staged_npm_cli.to_string_lossy().into_owned(),
        "install".to_string(),
        "--prefix".to_string(),
        staged_app.to_string_lossy().into_owned(),
        "--no-fund".to_string(),
        "--no-audit".to_string(),
        "--no-save".to_string(),
        "--loglevel=error".to_string(),
        "--fetch-timeout=0".to_string(),
        format!("{OPENCODE_PACKAGE}@{OPENCODE_VERSION}"),
    ];
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k != "npm_config_cache" && k != "NPM_CONFIG_CACHE")
        .collect();
    env.push((
        "npm_config_cache".to_string(),
        npm_cache.to_string_lossy().into_owned(),
    ));
    let grows = [npm_cache.as_path(), staged_app.as_path()];
    let (code, output) = run_captured_bounded(argv, Some(env), Bound::Stall(&grows))?;
    let _ = fs::remove_dir_all(&npm_cache);
    if code != 0 {
        return Err(format!(
            "managed OpenCode npm install exited with {code}: {}",
            tail(&output)
        ));
    }

    let staged_entry = staged_app
        .join("node_modules")
        .join("opencode-ai")
        .join("bin")
        .join("opencode");
    if !staged_entry.is_file() {
        return Err(format!(
            "npm install finished but {} is missing",
            staged_entry.display()
        ));
    }
    let staged_node_dir = staged_node.join("bin");
    verify_opencode_executable(&staged_entry, Some(&staged_node_dir))?;
    let final_node_dir = final_prefix.join("node").join("bin");
    let final_entry = final_prefix
        .join("app")
        .join("node_modules")
        .join("opencode-ai")
        .join("bin")
        .join("opencode");
    let wrapper = format!(
        "#!/bin/sh\nPATH={}:\"$PATH\" exec {} \"$@\"\n",
        shell_single_quote(&final_node_dir.to_string_lossy()),
        shell_single_quote(&final_entry.to_string_lossy()),
    );
    let wrapper_path = staging.join("bin").join("opencode");
    if let Some(parent) = wrapper_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    fs::write(&wrapper_path, wrapper)
        .map_err(|e| format!("cannot write {}: {e}", wrapper_path.display()))?;
    crate::platform::shim_fs::set_mode(&wrapper_path, 0o755)
        .map_err(|e| format!("cannot mark {} executable: {e}", wrapper_path.display()))
}

fn verify_opencode_executable(binary: &Path, prepend_path: Option<&Path>) -> Result<(), String> {
    let argv = vec![
        binary.to_string_lossy().into_owned(),
        "--version".to_string(),
    ];
    let env = prepend_path.map(|dir| {
        let existing = std::env::var("PATH").unwrap_or_default();
        let path_val = if existing.is_empty() {
            dir.to_string_lossy().into_owned()
        } else {
            format!("{}:{existing}", dir.display())
        };
        let mut vars: Vec<(String, String)> =
            std::env::vars().filter(|(k, _)| k != "PATH").collect();
        vars.push(("PATH".to_string(), path_val));
        vars
    });
    let (code, output) = run_captured_bounded(argv, env, Bound::Total(VERIFY_TIMEOUT))?;
    if code != 0 {
        return Err(format!(
            "managed opencode --version exited with {code}: {}",
            tail(&output)
        ));
    }
    Ok(())
}

fn cli_js_in(app_dir: &Path) -> PathBuf {
    app_dir
        .join("node_modules")
        .join("@anthropic-ai")
        .join("claude-code")
        .join("cli.js")
}

fn write_wrapper(path: &Path, node_bin: &Path, cli_js: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    fs::write(path, wrapper_script(node_bin, cli_js))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    crate::platform::shim_fs::set_mode(path, 0o755)
        .map_err(|e| format!("cannot mark {} executable: {e}", path.display()))
}

fn download_verified_tarball(url: &str, expected_sha256: &str, dest: &Path) -> Result<(), String> {
    let response = crate::install_stall::agent(5)
        .get(url)
        .call()
        .map_err(|e| format!("cannot download {url}: {e}"))?;
    let total = response
        .header("Content-Length")
        .and_then(|value| value.parse().ok());
    let mut reader = crate::install_stall::StallReader::new(response.into_reader(), url)
        .show_progress("Node.js download", total);
    let mut out =
        File::create(dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|e| format!("error reading {url}: {e}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        out.write_all(&buf[..read])
            .map_err(|e| format!("error writing {}: {e}", dest.display()))?;
    }
    out.flush()
        .map_err(|e| format!("error flushing {}: {e}", dest.display()))?;
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected_sha256 {
        return Err(format!(
            "SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
        ));
    }
    Ok(())
}

/// Extract a `.tar.gz` archive stripping the first path component and refusing
/// any entry that attempts path traversal outside `dest_dir`.
pub fn extract_strip_first(archive_path: &Path, dest_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("cannot create {}: {e}", dest_dir.display()))?;
    let file = File::open(archive_path)
        .map_err(|e| format!("cannot open {}: {e}", archive_path.display()))?;
    let mut archive = Archive::new(GzDecoder::new(file));
    let entries = archive
        .entries()
        .map_err(|e| format!("cannot read archive {}: {e}", archive_path.display()))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("corrupt tar entry: {e}"))?;
        let raw_path = entry
            .path()
            .map_err(|e| format!("invalid tar entry path: {e}"))?
            .into_owned();
        let Some(rel) = strip_first_safe(&raw_path)? else {
            continue;
        };
        let target = dest_dir.join(&rel);
        unpack_entry(&mut entry, &target)?;
    }
    Ok(())
}

fn strip_first_safe(path: &Path) -> Result<Option<PathBuf>, String> {
    let mut components = path.components();
    match components.next() {
        None => return Ok(None),
        Some(Component::Normal(_)) => {}
        Some(other) => {
            return Err(format!(
                "refusing unsafe tar path component {:?} in {}",
                other,
                path.display()
            ));
        }
    }
    let mut rel = PathBuf::new();
    for component in components {
        match component {
            Component::Normal(part) => rel.push(part),
            Component::CurDir => {}
            other => {
                return Err(format!(
                    "refusing unsafe tar path component {:?} in {}",
                    other,
                    path.display()
                ));
            }
        }
    }
    Ok((!rel.as_os_str().is_empty()).then_some(rel))
}

fn unpack_entry<R: Read>(entry: &mut tar::Entry<'_, R>, target: &Path) -> Result<(), String> {
    let kind = entry.header().entry_type();
    if kind == EntryType::Directory {
        fs::create_dir_all(target)
            .map_err(|e| format!("cannot create {}: {e}", target.display()))?;
        return Ok(());
    }
    if kind == EntryType::Regular {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        let mut out =
            File::create(target).map_err(|e| format!("cannot create {}: {e}", target.display()))?;
        io::copy(entry, &mut out)
            .map_err(|e| format!("cannot extract {}: {e}", target.display()))?;
        if let Ok(mode) = entry.header().mode() {
            if mode & 0o111 != 0 {
                let _ = crate::platform::shim_fs::set_mode(target, 0o755);
            }
        }
    }
    Ok(())
}

fn install_npm_package(
    node_bin: &Path,
    npm_cli: &Path,
    app_dir: &Path,
    cache_dir: &Path,
) -> Result<(), String> {
    let argv = npm_install_argv(node_bin, npm_cli, app_dir);
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k != "npm_config_cache" && k != "NPM_CONFIG_CACHE")
        .collect();
    env.push((
        "npm_config_cache".to_string(),
        cache_dir.to_string_lossy().into_owned(),
    ));
    // npm prints nothing while it downloads, so growth of its cache and the
    // install tree is the progress signal.
    let grows = [cache_dir, app_dir];
    let (code, output) = run_captured_bounded(argv, Some(env), Bound::Stall(&grows))?;
    if code != 0 {
        return Err(format!("npm install exited with {code}: {}", tail(&output)));
    }
    Ok(())
}

fn verify_staged_cli(node_bin: &Path, cli_js: &Path) -> Result<(), String> {
    let argv = vec![
        node_bin.to_string_lossy().into_owned(),
        cli_js.to_string_lossy().into_owned(),
        "--version".to_string(),
    ];
    verify_version_command(argv)
}

fn verify_executable(binary: &Path) -> Result<(), String> {
    let argv = vec![
        binary.to_string_lossy().into_owned(),
        "--version".to_string(),
    ];
    verify_version_command(argv)
}

fn verify_version_command(argv: Vec<String>) -> Result<(), String> {
    let (code, output) = run_captured_bounded(argv, None, Bound::Total(VERIFY_TIMEOUT))?;
    if code != 0 {
        return Err(format!(
            "claude --version exited with {code}: {}",
            tail(&output)
        ));
    }
    if !output.contains(CLAUDE_JS_VERSION) {
        return Err(format!(
            "claude --version reported {:?}, expected {CLAUDE_JS_VERSION}",
            output.trim()
        ));
    }
    Ok(())
}

/// Best-effort symlink at `<home>/.local/bin/claude` when absent or dangling.
fn link_into_local_bin(binary: &Path, home: &Path) -> Option<PathBuf> {
    link_named_into_local_bin(binary, home, "claude")
}

/// Best-effort symlink at `<home>/.local/bin/<name>` when absent or dangling.
fn link_named_into_local_bin(binary: &Path, home: &Path, name: &str) -> Option<PathBuf> {
    let bin_dir = home.join(".local").join("bin");
    fs::create_dir_all(&bin_dir).ok()?;
    let link = bin_dir.join(name);
    if link.symlink_metadata().is_ok() {
        if link.is_file() {
            return None;
        }
        fs::remove_file(&link).ok()?;
    }
    crate::platform::alias_link::symlink(binary, &link).ok()?;
    Some(link)
}

fn tail(output: &str) -> String {
    let lines: Vec<&str> = output.lines().rev().take(8).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

/// How a captured child is bounded.
enum Bound<'a> {
    /// A probe: a fixed wall-clock cap.
    Total(Duration),
    /// An install: fail only when neither output nor growth of these
    /// directories is seen for the install stall window.
    Stall(&'a [&'a Path]),
}

/// Progress tracking for one captured child.
struct Guard<'a> {
    bound: Bound<'a>,
    started: std::time::Instant,
    watch: crate::install_stall::StallWatch,
    grown: u64,
    sampled: std::time::Instant,
}

impl<'a> Guard<'a> {
    fn new(bound: Bound<'a>) -> Self {
        let now = std::time::Instant::now();
        let window = crate::install_stall::stall_window();
        Self {
            bound,
            started: now,
            watch: crate::install_stall::StallWatch::new(window, now),
            grown: 0,
            sampled: now,
        }
    }

    fn output(&mut self) {
        self.watch.progressed(std::time::Instant::now());
    }

    /// `Err` once the bound is exceeded.
    fn check(&mut self) -> Result<(), String> {
        let now = std::time::Instant::now();
        match self.bound {
            Bound::Total(limit) if now.duration_since(self.started) >= limit => {
                Err(format!("timed out after {}s", limit.as_secs()))
            }
            Bound::Total(_) => Ok(()),
            Bound::Stall(dirs) => {
                if now.duration_since(self.sampled) >= GROWTH_SAMPLE {
                    self.sampled = now;
                    let size = dirs
                        .iter()
                        .map(|d| crate::install_stall::tree_bytes(d))
                        .sum();
                    if size != self.grown {
                        self.grown = size;
                        self.watch.progressed(now);
                    }
                }
                if self.watch.stalled(now) {
                    Err(crate::install_stall::stall_error(
                        "npm install",
                        self.watch.window(),
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }
}

fn run_captured_bounded(
    argv: Vec<String>,
    env: Option<Vec<(String, String)>>,
    bound: Bound<'_>,
) -> Result<(i32, String), String> {
    let process = match env {
        Some(vars) => subprocess::ManagedSubprocess::start(
            argv,
            None,
            vars,
            true,
            invisible_helper_creationflags(),
        ),
        None => subprocess::ManagedSubprocess::start_inheriting_env(
            argv,
            None,
            true,
            invisible_helper_creationflags(),
        ),
    }
    .map_err(|err| format!("failed to start command: {err}"))?;

    let mut guard = Guard::new(bound);
    let mut buf = Vec::<u8>::new();
    loop {
        if let Err(error) = guard.check() {
            let _ = process.kill();
            return Err(error);
        }
        match process.read_stdout(Some(Duration::from_millis(100))) {
            ReadStatus::Line(line) => {
                guard.output();
                buf.extend_from_slice(&line);
            }
            ReadStatus::Timeout => {
                let _ = process.poll();
            }
            ReadStatus::Eof => break,
        }
    }
    let exit_code = process
        .wait(Some(Duration::from_secs(30)))
        .map_err(|err| format!("failed to wait for command: {err}"))?;
    Ok((exit_code, String::from_utf8_lossy(&buf).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    #[test]
    fn node_archive_covers_supported_posix_platforms_and_rejects_windows() {
        for (linux, macos, aarch64, tag) in [
            (true, false, false, "linux-x64"),
            (true, false, true, "linux-arm64"),
            (false, true, false, "darwin-x64"),
            (false, true, true, "darwin-arm64"),
        ] {
            let archive = node_archive_for(linux, macos, aarch64).expect(tag);
            assert_eq!(archive.platform_tag, tag);
            assert_eq!(archive.sha256.len(), 64);
            assert!(archive.url().contains(NODE_VERSION));
            assert!(archive.url().ends_with(&format!("{tag}.tar.gz")));
        }
        assert!(node_archive_for(false, false, false).is_none());
    }

    #[test]
    fn npm_install_argv_pins_pure_js_claude_and_omits_optional_native_addons() {
        let argv = npm_install_argv(
            Path::new("/p/node/bin/node"),
            Path::new("/p/node/lib/node_modules/npm/bin/npm-cli.js"),
            Path::new("/p/app"),
        );
        assert_eq!(argv[0], "/p/node/bin/node");
        assert!(argv.contains(&"--omit=optional".to_string()));
        assert!(argv.contains(&format!("{CLAUDE_JS_PACKAGE}@{CLAUDE_JS_VERSION}")));
    }

    #[test]
    fn wrapper_script_quotes_paths_with_spaces_and_apostrophes() {
        let script = wrapper_script(
            Path::new("/home/o'reilly/my node/bin/node"),
            Path::new("/home/o'reilly/app/cli.js"),
        );
        assert!(script.starts_with("#!/bin/sh\nexec "));
        assert!(script.contains("'\\''"));
        assert!(script.ends_with("\"$@\"\n"));
    }

    #[test]
    fn strip_first_safe_rejects_traversal_and_absolute_paths() {
        assert_eq!(
            strip_first_safe(Path::new("node-v22/bin/node")).unwrap(),
            Some(PathBuf::from("bin/node"))
        );
        assert_eq!(strip_first_safe(Path::new("node-v22")).unwrap(), None);
        assert!(strip_first_safe(Path::new("node-v22/../../etc/passwd")).is_err());
        assert!(strip_first_safe(Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn extract_strip_first_unpacks_nested_files_and_executable_bits() {
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let archive_path = dir.path().join("sample.tar.gz");
        {
            let file = File::create(&archive_path).unwrap();
            let encoder = GzEncoder::new(file, Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let payload = b"#!/bin/sh\necho ok\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    "node-v22.23.5-linux-x64/bin/node",
                    &payload[..],
                )
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        let dest = dir.path().join("out");
        extract_strip_first(&archive_path, &dest).unwrap();
        let extracted = dest.join("bin").join("node");
        assert_eq!(fs::read(&extracted).unwrap(), b"#!/bin/sh\necho ok\n");
    }

    #[test]
    fn warnings_are_yellow_and_name_cpu_cause_and_version() {
        let engaged = engaged_warning(
            "missing avx2",
            Path::new("/home/u/.clud/harnesses/claude-js/2.1.112"),
        );
        assert!(engaged.starts_with("\x1b[33m") && engaged.ends_with("\x1b[0m"));
        assert!(engaged.contains("missing avx2"));
        assert!(engaged.contains(CLAUDE_JS_VERSION));
        assert!(engaged.contains(NODE_VERSION));

        let legacy = engaged_warning_for_node(
            "macOS 10.15.7",
            Path::new("/Users/u/.clud/harnesses/claude-js/2.1.112"),
            LEGACY_INTEL_MACOS_NODE_VERSION,
        );
        assert!(legacy.contains(LEGACY_INTEL_MACOS_NODE_VERSION));
        assert!(legacy.contains("macOS 10.15.7"));

        let installed = installed_warning(&JsFallbackInstall {
            prefix: PathBuf::from("/p"),
            binary: PathBuf::from("/p/bin/claude"),
            link: Some(PathBuf::from("/home/u/.local/bin/claude")),
        });
        assert!(installed.starts_with("\x1b[33m") && installed.ends_with("\x1b[0m"));
        assert!(installed.contains("/p/bin/claude"));
        assert!(installed.contains("/home/u/.local/bin/claude"));
    }

    #[test]
    fn discover_in_finds_installed_wrapper_and_returns_none_when_absent() {
        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        assert_eq!(discover_in(home.path()), None);
        let exe = managed_executable(home.path());
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        assert_eq!(discover_in(home.path()), Some(exe));
    }

    #[test]
    fn node_shebang_interpreter_extracts_node_and_ignores_other_shebangs() {
        assert_eq!(
            node_shebang_interpreter("#!/usr/bin/env node"),
            Some("node".to_string())
        );
        assert_eq!(
            node_shebang_interpreter("#!/usr/bin/env -S node --no-warnings"),
            Some("node".to_string())
        );
        assert_eq!(
            node_shebang_interpreter("#!/opt/homebrew/bin/node"),
            Some("/opt/homebrew/bin/node".to_string())
        );
        assert_eq!(node_shebang_interpreter("#!/bin/sh"), None);
        assert_eq!(node_shebang_interpreter("#!/usr/bin/env bash"), None);
        assert_eq!(node_shebang_interpreter("\x7fELF binary"), None);
    }

    #[test]
    fn node_25_is_incompatible_and_18_through_24_are_supported() {
        assert_eq!(parse_node_major("v25.0.0\n"), Some(25));
        assert_eq!(parse_node_major("v18.20.8\n"), Some(18));
        assert_eq!(parse_node_major("garbage"), None);
        assert!(!node_major_supported(25));
        assert!(!node_major_supported(17));
        for major in 18..=24 {
            assert!(node_major_supported(major), "v{major} should be supported");
        }
    }

    #[test]
    fn claude_script_under_node_25_needs_the_private_node_fallback() {
        if host::WINDOWS {
            return;
        }
        let dir = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let make_node = |name: &str, version: &str| {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\necho v{version}\n")).unwrap();
            crate::platform::shim_fs::set_mode(&path, 0o755).unwrap();
            path
        };
        let node25 = make_node("node25", "25.0.0");
        let node24 = make_node("node24", "24.10.0");
        let script = |name: &str, interpreter: &Path| {
            let path = dir.path().join(name);
            fs::write(
                &path,
                format!("#!{}\nconsole.log('x')\n", interpreter.display()),
            )
            .unwrap();
            path
        };
        assert!(needs_node_fallback(&script("claude-25", &node25)));
        assert!(!needs_node_fallback(&script("claude-24", &node24)));
        // A native binary (no Node shebang) is never redirected.
        let native = dir.path().join("claude-native");
        fs::write(&native, b"\x7fELFnot-a-script").unwrap();
        assert!(!needs_node_fallback(&native));
    }

    #[test]
    fn issue_3529_prune_optional_darwin_audio_addon_preserves_ripgrep() {
        let app = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let vendor = app
            .path()
            .join("node_modules/@anthropic-ai/claude-code/vendor");
        let audio = vendor.join("audio-capture/arm64-darwin/audio-capture.node");
        let rg = vendor.join("ripgrep/arm64-darwin/rg");
        fs::create_dir_all(audio.parent().unwrap()).unwrap();
        fs::create_dir_all(rg.parent().unwrap()).unwrap();
        fs::write(&audio, b"fake").unwrap();
        fs::write(&rg, b"fake").unwrap();

        prune_optional_darwin_audio_addon(app.path());
        assert!(!audio.exists(), "audio-capture addon must be pruned");
        assert!(rg.is_file(), "bundled ripgrep must be preserved");
        assert_eq!(bundled_ripgrep_in(app.path(), true, false, true), Some(rg));
    }

    #[test]
    fn issue_3529_opencode_macos_incompatibility_and_managed_discovery() {
        assert!(opencode_macos_incompatibility(Some((12, 7, 6))).is_some());
        assert!(opencode_macos_incompatibility(Some((11, 0, 0))).is_some());
        assert_eq!(opencode_macos_incompatibility(Some((13, 0, 0))), None);
        assert_eq!(opencode_macos_incompatibility(None), None);

        let home = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        assert_eq!(discover_managed_opencode_in(home.path()), None);
        let exe = managed_opencode_executable(home.path());
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        assert_eq!(discover_managed_opencode_in(home.path()), Some(exe));
    }

    #[test]
    fn issue_3529_intel_catalina_selects_node_20_19_0_archive_with_10_15_floor() {
        let catalina = node_archive_for_macos(false, true, false, Some((10, 15, 7)))
            .expect("intel catalina archive");
        assert_eq!(catalina.node_version, LEGACY_INTEL_MACOS_NODE_VERSION);
        assert_eq!(catalina.platform_tag, "darwin-x64");
        assert_eq!(
            catalina.macos_minos_floor(),
            crate::macho_compat::MACOS_10_15
        );
        assert!(catalina
            .url()
            .contains("v20.19.0/node-v20.19.0-darwin-x64.tar.gz"));

        // Intel Big Sur+ and Apple Silicon continue using Node 22.23.5 (minos 11.0).
        let big_sur_intel = node_archive_for_macos(false, true, false, Some((11, 7, 10))).unwrap();
        assert_eq!(big_sur_intel.node_version, NODE_VERSION);
        let arm64 = node_archive_for_macos(false, true, true, Some((11, 0, 0))).unwrap();
        assert_eq!(arm64.node_version, NODE_VERSION);
    }
}
