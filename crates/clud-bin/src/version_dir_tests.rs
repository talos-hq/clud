use super::*;
use kernal_api::platform::fs::TemporaryDirectory;

const NOW: u64 = 10_000_000;

fn build(dir: &Path, name: &str, body: &[u8]) -> PathBuf {
    let path = dir.join(name).join(crate::shim_registry::file_name("clud"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, body).unwrap();
    path
}

fn old_build(root: &Path, name: &str, used: u64) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(dir.join(SESSION_LEAF)).unwrap();
    write_last_used(&dir, used).unwrap();
    dir
}

#[test]
fn handoff_checks_the_exact_pinned_build_without_reusing_a_hash_memo() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let version = env!("CARGO_PKG_VERSION");
    let source = build(tmp.path(), "a", b"build one");
    crate::platform::self_install::make_executable(&source).unwrap();
    let image = place(&home, &source).unwrap().image();
    let other = place(&home, &build(tmp.path(), "b", b"build two")).unwrap();
    assert_ne!(image, other.image());
    assert!(verified_image(&home, &image, version));
    assert!(!verified_image(&home, &source, version));
    assert!(!verified_image(&home, &image, "999.0.0"));
    assert!(!verified_image(&home, &image, "999.0.0+../../other"));
    fs::write(&image, b"new bytes").unwrap();
    assert!(!verified_image(&home, &image, version));
}

#[test]
fn two_builds_of_one_version_get_separate_directories() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let one = place(&home, &build(tmp.path(), "a", b"build one")).unwrap();
    let two = place(&home, &build(tmp.path(), "b", b"build two")).unwrap();
    assert_ne!(one, two);
    assert_eq!(fs::read(one.image()).unwrap(), b"build one");
    assert_eq!(fs::read(two.image()).unwrap(), b"build two");
}

#[test]
fn two_installs_of_the_same_bytes_share_a_directory() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let one = place(&home, &build(tmp.path(), "a", b"same")).unwrap();
    let two = place(&home, &build(tmp.path(), "b", b"same")).unwrap();
    assert_eq!(one, two);
}

#[test]
fn the_image_survives_the_install_being_replaced() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let clud = build(tmp.path(), "a", b"old");
    let dir = place(&home, &clud).unwrap();
    let names = vec!["rm".to_string()];
    install_aliases(&dir, &dir.session(), &names, &alias_link::DEFAULT_ORDER).unwrap();

    let staged = clud.with_extension("new");
    fs::write(&staged, b"new").unwrap();
    fs::rename(&staged, &clud).unwrap();

    assert_eq!(fs::read(dir.session().join("rm")).unwrap(), b"old");
}

#[test]
fn a_symlinked_alias_stays_pinned_to_its_build() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let clud = build(tmp.path(), "a", b"old");
    let dir = place(&home, &clud).unwrap();
    let names = vec!["rm".to_string()];
    // Symlinks need a privilege on Windows: only assert when one was made.
    if install_aliases(&dir, &dir.session(), &names, &[Method::Symlink]).is_err() {
        return;
    }
    let staged = clud.with_extension("new");
    fs::write(&staged, b"new").unwrap();
    fs::rename(&staged, &clud).unwrap();
    assert_eq!(fs::read(dir.session().join("rm")).unwrap(), b"old");
}

#[test]
fn a_copied_alias_is_a_complete_executable() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let dir = place(&home, &build(tmp.path(), "a", b"body")).unwrap();
    let names = vec!["rm".to_string()];
    install_aliases(&dir, &dir.session(), &names, &[Method::Copy]).unwrap();
    assert_eq!(fs::read(dir.session().join("rm")).unwrap(), b"body");
}

#[test]
fn the_directory_hash_is_the_blake3_of_the_image_bytes() {
    // SHA-256 here cost seconds per fresh-home launch (#3336).
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let clud = build(tmp.path(), "a", b"image bytes");
    let dir = locate(&home, &clud).unwrap();
    let expected = kernal_api::hash::blake3_bytes(b"image bytes").to_hex();
    assert_eq!(
        dir.root.file_name().unwrap().to_string_lossy(),
        dir_name(env!("CARGO_PKG_VERSION"), &expected)
    );
}

#[test]
fn a_rebuilt_binary_is_hashed_again_despite_the_memo() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let clud = build(tmp.path(), "a", b"first");
    let first = locate(&home, &clud).unwrap();
    fs::create_dir_all(home.join(ROOT_SUBDIR)).unwrap();
    assert_eq!(locate(&home, &clud).unwrap(), first);
    fs::write(&clud, b"second build").unwrap();
    assert_ne!(locate(&home, &clud).unwrap(), first);
}

#[test]
fn find_image_for_version_prefers_most_recently_used_matching_build() {
    let tmp = TemporaryDirectory::new().unwrap();
    let root = tmp.path();
    let exe_name = crate::shim_registry::file_name("clud");

    let older = root.join("v2.8.71-aaaa0001");
    fs::create_dir_all(older.join("image")).unwrap();
    fs::write(older.join("image").join(&exe_name), b"older").unwrap();
    write_last_used(&older, 100).unwrap();

    let newer = root.join("v2.8.71-bbbb0002");
    fs::create_dir_all(newer.join("image")).unwrap();
    fs::write(newer.join("image").join(&exe_name), b"newer").unwrap();
    write_last_used(&newer, 200).unwrap();

    let other_version = root.join("v2.8.72-cccc0003");
    fs::create_dir_all(other_version.join("image")).unwrap();
    fs::write(other_version.join("image").join(&exe_name), b"other").unwrap();
    write_last_used(&other_version, 300).unwrap();

    assert_eq!(
        find_image_for_version(root, "2.8.71"),
        Some(newer.join("image").join(&exe_name))
    );
    assert_eq!(find_image_for_version(root, "2.8.99"), None);
}

#[test]
fn sweep_removes_only_a_stale_unleased_build() {
    let tmp = TemporaryDirectory::new().unwrap();
    let root = tmp.path();
    let current = old_build(root, "v1-current", 0);
    let stale = old_build(root, "v1-stale", 0);
    let fresh = old_build(root, "v1-fresh", NOW - 1);
    let leased = old_build(root, "v1-leased", 0);
    let lease = open_lock_file(&leased.join(LEASE_FILE)).unwrap();
    FileExt::lock_shared_until(
        &lease,
        crate::sync::Deadline::after(std::time::Duration::from_secs(2)),
    )
    .unwrap();

    let summary = sweep(root, &current, NOW, STALE_SECONDS).unwrap();

    assert_eq!(
        summary,
        GcSummary {
            removed: 1,
            leased: 1,
            fresh: 1
        }
    );
    assert!(!stale.exists());
    assert!(current.exists() && fresh.exists() && leased.exists());
    drop(lease);
}

#[test]
fn a_dead_process_releases_its_lease() {
    let tmp = TemporaryDirectory::new().unwrap();
    let root = tmp.path();
    let dir = old_build(root, "v1-old", 0);
    let lease = open_lock_file(&dir.join(LEASE_FILE)).unwrap();
    FileExt::lock_shared_until(
        &lease,
        crate::sync::Deadline::after(std::time::Duration::from_secs(2)),
    )
    .unwrap();
    assert!(is_leased(&dir));
    drop(lease);
    assert!(!is_leased(&dir));
}

#[test]
fn a_build_with_no_ledger_is_stamped_not_removed() {
    let tmp = TemporaryDirectory::new().unwrap();
    let root = tmp.path();
    let dir = root.join("v1-unstamped");
    fs::create_dir_all(&dir).unwrap();
    let summary = sweep(root, Path::new("/none"), NOW, STALE_SECONDS).unwrap();
    assert_eq!(summary.fresh, 1);
    assert_eq!(read_last_used(&dir), Some(NOW));
}

#[test]
fn sweep_collects_an_interrupted_delete_and_ignores_other_entries() {
    let tmp = TemporaryDirectory::new().unwrap();
    let root = tmp.path();
    let interrupted = root.join(".gc-v1-old-7");
    fs::create_dir_all(&interrupted).unwrap();
    let memo = root.join(HASH_MEMO_DIR);
    fs::create_dir_all(&memo).unwrap();
    sweep(root, Path::new("/none"), NOW, STALE_SECONDS).unwrap();
    assert!(!interrupted.exists());
    assert!(memo.exists());
}

#[test]
fn the_sweep_runs_at_most_once_per_interval() {
    let tmp = TemporaryDirectory::new().unwrap();
    let root = tmp.path();
    assert!(sweep_if_due(root, Path::new("/none"), NOW)
        .unwrap()
        .is_some());
    assert!(sweep_if_due(root, Path::new("/none"), NOW + 1)
        .unwrap()
        .is_none());
    assert!(
        sweep_if_due(root, Path::new("/none"), NOW + GC_INTERVAL_SECONDS)
            .unwrap()
            .is_some()
    );
}

#[test]
fn every_builds_alias_dirs_are_listed_and_recognized() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path();
    let root = home.join(ROOT_SUBDIR);
    fs::create_dir_all(&root).unwrap();
    let one = old_build(&root, "v1-one", NOW).join(SESSION_LEAF);
    let two = old_build(&root, "v2-two", NOW).join(SESSION_LEAF);
    assert_eq!(alias_dirs_named(home, SESSION_LEAF), vec![one.clone(), two]);
    assert!(is_alias_dir_named(home, &one, SESSION_LEAF));
    assert!(!is_alias_dir_named(home, &one, HELPER_LEAF));
    assert!(!is_alias_dir_named(
        home,
        Path::new("/elsewhere/v1/rm-shim"),
        SESSION_LEAF
    ));
}

// Wiring: the callers of this module.

#[test]
fn session_aliases_of_two_builds_never_clobber_each_other() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let one = build(tmp.path(), "a", b"build one");
    let two = build(tmp.path(), "b", b"build two");
    let dir_one = crate::shim_install::install_rm_at(&home, &one).unwrap();
    let dir_two = crate::shim_install::install_rm_at(&home, &two).unwrap();
    assert_ne!(dir_one, dir_two);
    let rm = crate::shim_registry::file_name("rm");
    assert_eq!(fs::read(dir_one.join(&rm)).unwrap(), b"build one");
    assert_eq!(fs::read(dir_two.join(&rm)).unwrap(), b"build two");
    assert!(
        !home.join(crate::shim_registry::SESSION_SUBDIR).exists(),
        "a launch must not write the legacy shared dir"
    );
}

#[test]
fn interpreter_aliases_live_in_the_build_directory() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let clud = build(tmp.path(), "a", b"body");
    crate::shim_install::extract_shims_at(&home, &clud).unwrap();
    let dir = locate(&home, &clud).unwrap();
    let python = crate::shim_registry::file_name("python");
    assert_eq!(fs::read(dir.interpreter().join(python)).unwrap(), b"body");
    assert!(!home.join(crate::shim_registry::INTERPRETER_SUBDIR).exists());
}

#[test]
fn another_builds_alias_is_never_the_real_program() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let old = build(tmp.path(), "old", b"old build");
    let new = build(tmp.path(), "new", b"new build");
    let old_dir = crate::shim_install::install_rm_at(&home, &old).unwrap();
    let dirs = crate::shim_registry::shim_dirs(&new, None, Some(&home));
    let old_gh = old_dir.join(crate::shim_registry::file_name("gh"));
    assert!(
        !crate::shim_registry::valid_target(&old_gh, &new, &dirs),
        "{old_gh:?} is an alias from an older build, not gh"
    );
}

#[test]
fn another_builds_alias_is_not_a_real_program_for_clud_spawns() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let old = build(tmp.path(), "old", b"old build");
    let old_dir = crate::shim_install::install_rm_at(&home, &old).unwrap();
    let old_git = old_dir.join(crate::shim_registry::file_name("git"));
    let var = |key: &str| {
        (key == crate::shim_registry::GIT_TARGET_KEY).then(|| old_git.clone().into_os_string())
    };
    assert_eq!(
        crate::shim_registry::real_program_with("git", &var, Some(&home)),
        None
    );
}

#[test]
fn a_session_mismatch_is_reported() {
    let tmp = TemporaryDirectory::new().unwrap();
    let active = tmp.path().join("v2-new/rm-shim");
    let session = tmp.path().join("v1-old/rm-shim");
    fs::create_dir_all(&active).unwrap();
    fs::create_dir_all(&session).unwrap();
    assert!(crate::doctor::session_mismatch(Some(&session), &active).is_some());
    assert!(crate::doctor::session_mismatch(Some(&active), &active).is_none());
    assert!(crate::doctor::session_mismatch(None, &active).is_none());
}

#[test]
fn a_daemon_runs_from_the_pinned_image_and_survives_the_upgrade() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let clud = build(tmp.path(), "a", b"old");
    let image = pinned_executable(&home, &clud).unwrap();
    assert_ne!(image, clud);
    assert!(image.starts_with(home.join(ROOT_SUBDIR)));
    fs::write(clud.with_extension("new"), b"new").unwrap();
    fs::rename(clud.with_extension("new"), &clud).unwrap();
    assert_eq!(fs::read(&image).unwrap(), b"old");
    // Started from the image, a daemon resolves to the same image.
    assert_eq!(pinned_executable(&home, &image).unwrap(), image);
}

#[test]
fn a_test_harness_is_never_pinned() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let exe = tmp.path().join("clud-3f9a1c");
    fs::write(&exe, b"x").unwrap();
    assert_eq!(pinned_executable(&home, &exe).unwrap(), exe);
    assert!(!home.exists());
}

#[test]
fn a_service_name_obeys_the_frozen_rule() {
    let dir = VersionDir {
        root: PathBuf::from("/h/v2.8.58-0123456789abcdef"),
    };
    assert_eq!(
        service_name(&dir).as_deref(),
        Some("clud-v2-8-58-0123456789abcdef")
    );
}

/// Construct a minimal valid 64-bit little-endian ELF file carrying one
/// `PT_NOTE` segment with a `GNU` `NT_GNU_BUILD_ID` note plus trailing bytes.
fn minimal_elf_with_build_id(build_id: &[u8], trailing: &[u8]) -> Vec<u8> {
    let mut note = Vec::new();
    note.extend(4u32.to_le_bytes()); // n_namesz = "GNU\0"
    note.extend((build_id.len() as u32).to_le_bytes()); // n_descsz
    note.extend(3u32.to_le_bytes()); // NT_GNU_BUILD_ID
    note.extend(b"GNU\0");
    note.extend(build_id);
    while note.len() % 4 != 0 {
        note.push(0);
    }

    let ehdr_size = 64u64;
    let phdr_size = 56u64;
    let note_offset = ehdr_size + phdr_size;
    let note_size = note.len() as u64;

    let mut elf = vec![0u8; (ehdr_size + phdr_size) as usize];
    elf[..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2; // ELFCLASS64
    elf[5] = 1; // ELFDATA2LSB
    elf[6] = 1; // EV_CURRENT
    elf[0x20..0x28].copy_from_slice(&ehdr_size.to_le_bytes()); // e_phoff
    elf[0x36..0x38].copy_from_slice(&(phdr_size as u16).to_le_bytes()); // e_phentsize
    elf[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

    let ph = ehdr_size as usize;
    elf[ph..ph + 4].copy_from_slice(&4u32.to_le_bytes()); // PT_NOTE
    elf[ph + 8..ph + 16].copy_from_slice(&note_offset.to_le_bytes()); // p_offset
    elf[ph + 32..ph + 40].copy_from_slice(&note_size.to_le_bytes()); // p_filesz
    elf.extend_from_slice(&note);
    elf.extend_from_slice(trailing);
    elf
}

#[test]
fn elf_build_id_drives_locate_place_and_verified_image_without_full_body_hash() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let version = env!("CARGO_PKG_VERSION");
    let build_id = [
        0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 0xba, 0xbe, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd,
        0xef,
    ];
    let elf_bytes = minimal_elf_with_build_id(&build_id, b"initial body payload");
    let source = build(tmp.path(), "elf", &elf_bytes);
    crate::platform::self_install::make_executable(&source).unwrap();

    let dir = locate(&home, &source).unwrap();
    assert_eq!(
        dir.root.file_name().unwrap().to_string_lossy(),
        dir_name(version, "deadbeefcafebabe0123456789abcdef")
    );
    // Trailing payload changes do not change the ELF build-id directory, proving
    // locate() read PT_NOTE rather than hashing the full binary body.
    let updated_body = minimal_elf_with_build_id(&build_id, b"different trailing bytes");
    let source_same_id = build(tmp.path(), "elf2", &updated_body);
    assert_eq!(locate(&home, &source_same_id).unwrap(), dir);

    let placed = place(&home, &source).unwrap();
    assert_eq!(placed, dir);
    assert!(verified_image(&home, &placed.image(), version));

    // Replacing the pinned image with a different ELF build-id or non-ELF bytes
    // invalidates verified_image().
    let other_id = minimal_elf_with_build_id(&[0x11; 16], b"other");
    fs::write(placed.image(), &other_id).unwrap();
    assert!(!verified_image(&home, &placed.image(), version));

    fs::write(placed.image(), b"plain non-elf bytes").unwrap();
    assert!(!verified_image(&home, &placed.image(), version));
}

#[test]
fn place_short_circuits_when_source_is_already_the_pinned_image() {
    let tmp = TemporaryDirectory::new().unwrap();
    let home = tmp.path().join("home");
    let source = build(tmp.path(), "a", b"non-elf pinned body");
    let dir = place(&home, &source).unwrap();
    let image = dir.image();

    // Remove the BLAKE3 memo dir; any call to locate() would recreate it.
    let memo_dir = home.join(ROOT_SUBDIR).join(HASH_MEMO_DIR);
    let _ = fs::remove_dir_all(&memo_dir);
    let before_id = crate::platform::file_identity::file_identity(&image);

    let again = place(&home, &image).unwrap();
    assert_eq!(again, dir);
    assert!(
        !memo_dir.exists(),
        "place() on an already-pinned image must not re-hash or recreate the memo"
    );
    assert_eq!(
        crate::platform::file_identity::file_identity(&image),
        before_id,
        "place() on an already-pinned image must not re-copy the executable"
    );

    // A pinned image from a different release version must NOT short-circuit.
    let old_image = home
        .join(ROOT_SUBDIR)
        .join("v0.0.1-0123456789abcdef")
        .join("image")
        .join(crate::shim_registry::file_name("clud"));
    fs::create_dir_all(old_image.parent().unwrap()).unwrap();
    fs::write(&old_image, b"other release body").unwrap();
    let migrated = place(&home, &old_image).unwrap();
    assert_ne!(migrated.image(), old_image);
    assert!(migrated
        .root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(&format!("v{}-", env!("CARGO_PKG_VERSION"))));
}
