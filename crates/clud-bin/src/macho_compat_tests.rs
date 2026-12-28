use super::*;
use kernal_api::platform::fs::TemporaryDirectory;

fn encode_version(major: u32, minor: u32, patch: u32) -> u32 {
    (major << 16) | ((minor & 0xFF) << 8) | (patch & 0xFF)
}

/// Construct a minimal valid 64-bit thin Mach-O binary containing an
/// `LC_BUILD_VERSION` command and one `LC_LOAD_DYLIB` per entry in `dylibs`.
fn synthetic_macho64(minos: Option<OsVersion>, dylibs: &[&str]) -> Vec<u8> {
    let mut cmds = Vec::new();
    let mut ncmds = 0u32;

    if let Some((maj, min, pat)) = minos {
        ncmds += 1;
        cmds.extend_from_slice(&LC_BUILD_VERSION.to_le_bytes());
        cmds.extend_from_slice(&24u32.to_le_bytes());
        cmds.extend_from_slice(&1u32.to_le_bytes()); // PLATFORM_MACOS
        cmds.extend_from_slice(&encode_version(maj, min, pat).to_le_bytes());
        cmds.extend_from_slice(&encode_version(15, 0, 0).to_le_bytes());
        cmds.extend_from_slice(&0u32.to_le_bytes()); // ntools
    }

    for dylib in dylibs {
        ncmds += 1;
        let name_bytes = dylib.as_bytes();
        let raw_len = 24 + name_bytes.len() + 1;
        let cmdsize = (raw_len + 7) & !7; // 8-byte alignment
        cmds.extend_from_slice(&LC_LOAD_DYLIB.to_le_bytes());
        cmds.extend_from_slice(&(cmdsize as u32).to_le_bytes());
        cmds.extend_from_slice(&24u32.to_le_bytes()); // name offset
        cmds.extend_from_slice(&0u32.to_le_bytes()); // timestamp
        cmds.extend_from_slice(&0u32.to_le_bytes()); // current_version
        cmds.extend_from_slice(&0u32.to_le_bytes()); // compatibility_version
        cmds.extend_from_slice(name_bytes);
        cmds.resize(cmds.len() + (cmdsize - 24 - name_bytes.len()), 0);
    }

    let mut out = Vec::with_capacity(MACHO64_HEADER_LEN + cmds.len());
    out.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
    out.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
    out.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
    out.extend_from_slice(&ncmds.to_le_bytes());
    out.extend_from_slice(&(cmds.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // flags
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    out.extend_from_slice(&cmds);
    out
}

fn synthetic_fat_macho(arm64: &[u8], x86_64: &[u8]) -> Vec<u8> {
    let header_len = 8 + 2 * 20;
    let arm_off = 64usize;
    let x64_off = arm_off + arm64.len() + 16;
    let mut out = vec![0u8; x64_off + x86_64.len()];
    out[0..4].copy_from_slice(&FAT_MAGIC.to_be_bytes());
    out[4..8].copy_from_slice(&2u32.to_be_bytes());

    // Slice 0: x86_64
    out[8..12].copy_from_slice(&CPU_TYPE_X86_64.to_be_bytes());
    out[16..20].copy_from_slice(&(x64_off as u32).to_be_bytes());
    out[20..24].copy_from_slice(&(x86_64.len() as u32).to_be_bytes());

    // Slice 1: arm64
    out[28..32].copy_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
    out[36..40].copy_from_slice(&(arm_off as u32).to_be_bytes());
    out[40..44].copy_from_slice(&(arm64.len() as u32).to_be_bytes());

    assert!(header_len <= arm_off);
    out[arm_off..arm_off + arm64.len()].copy_from_slice(arm64);
    out[x64_off..x64_off + x86_64.len()].copy_from_slice(x86_64);
    out
}

#[test]
fn issue_3529_parse_os_version_handles_short_and_full_versions() {
    assert_eq!(parse_os_version("12.7.6\n"), Some((12, 7, 6)));
    assert_eq!(parse_os_version("13.0"), Some((13, 0, 0)));
    assert_eq!(parse_os_version("11"), Some((11, 0, 0)));
    assert_eq!(parse_os_version("15.4.1\0"), Some((15, 4, 1)));
    assert_eq!(parse_os_version(""), None);
    assert_eq!(parse_os_version("12.7.6.1"), None);
    assert_eq!(parse_os_version("bogus"), None);
}

#[test]
fn issue_3529_parses_thin_and_fat_macho_minos_and_dylibs() {
    let arm_bin = synthetic_macho64(
        Some((13, 0, 0)),
        &["/usr/lib/libicucore.A.dylib", "/usr/lib/libSystem.B.dylib"],
    );
    let x64_bin = synthetic_macho64(
        Some((11, 0, 0)),
        &["/usr/lib/libc++.1.dylib", "/usr/lib/libSystem.B.dylib"],
    );

    let parsed = parse_macho_bytes(&arm_bin, true).expect("thin macho64");
    assert_eq!(parsed.minos, Some((13, 0, 0)));
    assert_eq!(
        parsed.dylibs,
        vec![
            "/usr/lib/libicucore.A.dylib".to_string(),
            "/usr/lib/libSystem.B.dylib".to_string()
        ]
    );

    let fat = synthetic_fat_macho(&arm_bin, &x64_bin);
    let fat_arm = parse_macho_bytes(&fat, true).expect("fat arm64 slice");
    assert_eq!(fat_arm.minos, Some((13, 0, 0)));
    let fat_x64 = parse_macho_bytes(&fat, false).expect("fat x86_64 slice");
    assert_eq!(fat_x64.minos, Some((11, 0, 0)));
}

#[test]
fn issue_3529_binary_exceeds_macos_flags_minos_13_on_macos_12_and_ignores_scripts() {
    let dir = TemporaryDirectory::new().unwrap();
    let claude = dir.path().join("claude");
    let native = synthetic_macho64(
        Some((13, 0, 0)),
        &["/usr/lib/libicucore.A.dylib", "/usr/lib/libSystem.B.dylib"],
    );
    fs::write(&claude, &native).unwrap();

    assert_eq!(
        binary_exceeds_macos(&claude, (12, 7, 6), true),
        Some((13, 0, 0))
    );
    assert_eq!(binary_exceeds_macos(&claude, (13, 0, 0), true), None);
    assert_eq!(binary_exceeds_macos(&claude, (14, 5, 0), true), None);

    // Shell wrapper scripts are not Mach-O and must never be flagged.
    let script = dir.path().join("wrapper");
    fs::write(&script, "#!/bin/sh\nexec node cli.js \"$@\"\n").unwrap();
    assert_eq!(binary_exceeds_macos(&script, (11, 0, 0), true), None);
}

#[test]
fn issue_3529_audit_macos_11_tree_accepts_baseline_and_rejects_libicucore_or_minos_13() {
    let clean = TemporaryDirectory::new().unwrap();
    fs::create_dir_all(clean.path().join("node/bin")).unwrap();
    fs::create_dir_all(clean.path().join("app/vendor/ripgrep/arm64-darwin")).unwrap();
    fs::write(
        clean.path().join("node/bin/node"),
        synthetic_macho64(
            Some((11, 0, 0)),
            &[
                "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation",
                "/System/Library/Frameworks/Security.framework/Versions/A/Security",
                "/usr/lib/libc++.1.dylib",
                "/usr/lib/libSystem.B.dylib",
            ],
        ),
    )
    .unwrap();
    fs::write(
        clean.path().join("app/vendor/ripgrep/arm64-darwin/rg"),
        synthetic_macho64(
            Some((11, 0, 0)),
            &["/usr/lib/libiconv.2.dylib", "/usr/lib/libSystem.B.dylib"],
        ),
    )
    .unwrap();
    fs::write(clean.path().join("app/cli.js"), "console.log('hi');\n").unwrap();

    let audited = audit_macos_11_tree(clean.path(), true).expect("clean tree must pass");
    assert_eq!(audited.len(), 2);

    // Adding a binary with minos 11.7.1 or linking libicucore must fail the audit.
    let bad = TemporaryDirectory::new().unwrap();
    fs::write(
        bad.path().join("bad-bun"),
        synthetic_macho64(
            Some((13, 0, 0)),
            &["/usr/lib/libicucore.A.dylib", "/usr/lib/libSystem.B.dylib"],
        ),
    )
    .unwrap();
    let errs = audit_macos_11_tree(bad.path(), true).expect_err("must reject bad binary");
    assert!(
        errs.iter().any(|e| e.contains("13.0.0")),
        "missing minos violation: {errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("libicucore.A.dylib")),
        "missing dylib violation: {errs:?}"
    );
}

#[test]
fn issue_3529_intel_2017_catalina_floor_accepts_10_15_and_rejects_11_0() {
    assert_eq!(min_macos_floor(true), MACOS_11_0);
    assert_eq!(min_macos_floor(false), MACOS_10_15);

    let catalina = TemporaryDirectory::new().unwrap();
    fs::write(
        catalina.path().join("node"),
        synthetic_macho64(
            Some((10, 15, 0)),
            &[
                "/System/Library/Frameworks/CoreFoundation.framework/Versions/A/CoreFoundation",
                "/usr/lib/libSystem.B.dylib",
                "/usr/lib/libc++.1.dylib",
            ],
        ),
    )
    .unwrap();
    fs::write(
        catalina.path().join("rg"),
        synthetic_macho64(
            Some((10, 12, 0)),
            &["/usr/lib/libiconv.2.dylib", "/usr/lib/libSystem.B.dylib"],
        ),
    )
    .unwrap();
    let ok = audit_macos_tree(catalina.path(), MACOS_10_15, false).expect("10.15 tree passes");
    assert_eq!(ok.len(), 2);

    fs::write(
        catalina.path().join("too-new"),
        synthetic_macho64(Some((11, 0, 0)), &["/usr/lib/libSystem.B.dylib"]),
    )
    .unwrap();
    let errs = audit_macos_tree(catalina.path(), MACOS_10_15, false)
        .expect_err("11.0.0 must fail 10.15.0 Catalina floor");
    assert!(errs.iter().any(|e| e.contains("11.0.0")), "{errs:?}");
}

#[test]
fn issue_3529_truncated_macho_and_missing_audit_root_are_rejected() {
    let dir = TemporaryDirectory::new().unwrap();
    let full = synthetic_macho64(
        Some((13, 0, 0)),
        &["/usr/lib/libicucore.A.dylib", "/usr/lib/libSystem.B.dylib"],
    );
    // Truncate midway through LC_BUILD_VERSION so trailing zero padding cannot
    // masquerade as minos = 0.0.0.
    let truncated_path = dir.path().join("truncated");
    fs::write(&truncated_path, &full[..MACHO64_HEADER_LEN + 10]).unwrap();
    let info = inspect_macho_file(&truncated_path, true).expect("header parses");
    assert_eq!(
        info.minos, None,
        "truncated LC_BUILD_VERSION must not synthesize minos 0.0.0"
    );
    let errs = audit_macos_11_tree(dir.path(), true).expect_err("truncated Mach-O must fail audit");
    assert!(
        errs.iter().any(|e| e.contains("missing Mach-O")),
        "{errs:?}"
    );

    // Missing audit root must return Err, not Ok(vec![]).
    let missing = dir.path().join("does-not-exist");
    assert!(audit_macos_11_tree(&missing, true).is_err());
}
