//! Per-build alias directories (DD-203), adapted from soldr's
//! `versioned_shims_dir` and `self_relocate` runtime tree.
//!
//! Every build of `clud` owns `~/.clud/state/versions/v<version>-<hash>/`:
//!
//! ```text
//! image/clud    the pinned executable: a hardlink or copy, never a symlink
//! shims/        interpreter aliases
//! rm-shim/      session aliases
//! helper-bin/   scanner aliases
//! last-used     Unix seconds of the last launch (the GC ledger)
//! .lease        shared-locked by every process using this directory
//! ```
//!
//! The hash covers the executable's bytes, so two dev builds of one version
//! never share a directory, while two installs of the same bytes do. Nothing
//! is ever relinked in place, so versions cannot clobber each other and a
//! session sees one build for its whole life.
//!
//! Aliases link to `image/clud`, not to the install path. A symlink to the
//! install path would silently start running the next version after an
//! upgrade; one into this directory cannot.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::file_lock::FileExt;
use kernal_api::hash::{Blake3Hasher, Sha256Hasher as Sha256};

use crate::alias_link::{self, Method};

/// Under the user's home: one directory per build.
pub const ROOT_SUBDIR: &str = ".clud/state/versions";
pub const INTERPRETER_LEAF: &str = "shims";
pub const SESSION_LEAF: &str = "rm-shim";
pub const HELPER_LEAF: &str = "helper-bin";

/// Prefix of a per-build service name.
pub const SERVICE_PREFIX: &str = "clud-";

const LOCK_FILE: &str = ".lock";
const GC_MARKER: &str = ".last-gc";
/// Renamed with the move to BLAKE3 (#3336) so a SHA-256 memo is never
/// read back as this build's hash.
const HASH_MEMO_DIR: &str = ".image-blake3";
const LEASE_FILE: &str = ".lease";
const LAST_USED: &str = "last-used";
const GC_PREFIX: &str = ".gc-";
/// Hex digits of the image hash kept in a directory name.
const HASH_CHARS: usize = 16;
/// soldr's `GC_INTERVAL_SECONDS`.
pub const GC_INTERVAL_SECONDS: u64 = 24 * 60 * 60;
/// soldr's `STALE_RUNTIME_SECONDS`.
pub const STALE_SECONDS: u64 = 48 * 60 * 60;

/// One build's directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionDir {
    pub root: PathBuf,
}

impl VersionDir {
    pub fn image(&self) -> PathBuf {
        self.root
            .join("image")
            .join(crate::shim_registry::file_name("clud"))
    }

    pub fn interpreter(&self) -> PathBuf {
        self.root.join(INTERPRETER_LEAF)
    }

    pub fn session(&self) -> PathBuf {
        self.root.join(SESSION_LEAF)
    }

    pub fn helper(&self) -> PathBuf {
        self.root.join(HELPER_LEAF)
    }
}

fn root_of(home: &Path) -> PathBuf {
    home.join(ROOT_SUBDIR)
}

/// BLAKE3, not SHA-256: this reads the whole executable (hundreds of MB for a
/// debug build) on the first launch under each home, and kernal-api's
/// SHA-256 is a portable scalar loop while its BLAKE3 uses SIMD. The scalar
/// path added seconds to every fresh-home launch (#3336).
fn hash_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Blake3Hasher::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Unmemoized build identity for `path`: prefers the ELF `.note.gnu.build-id`
/// note (`< 0.5 ms`, reads only the ELF header and `PT_NOTE`) and falls back
/// to full-file BLAKE3 for non-ELF binaries and synthetic test fixtures.
fn unmemoized_image_id(path: &Path) -> io::Result<String> {
    if let Some(build_id) = crate::build_id::read_elf_build_id(path) {
        return Ok(build_id);
    }
    hash_file(path)
}

/// The image's identity: prefers the ELF `.note.gnu.build-id` note when present
/// (`< 0.5 ms`, no full-binary scan) and falls back to BLAKE3 memoized by path,
/// size, and mtime so a launch reads a large non-ELF binary only once per build
/// (soldr#2521 memoizes the same way).
fn image_hash(root: &Path, source: &Path) -> io::Result<String> {
    if let Some(build_id) = crate::build_id::read_elf_build_id(source) {
        return Ok(build_id);
    }
    let meta = fs::metadata(source)?;
    let modified = meta
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let stamp = format!("{} {modified}", meta.len());
    let mut key = Sha256::new();
    key.update(source.to_string_lossy().as_bytes());
    let key: String = key
        .finalize()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let memo = root.join(HASH_MEMO_DIR).join(key);
    if let Ok(body) = fs::read_to_string(&memo) {
        if let Some((seen, hash)) = body.rsplit_once(' ') {
            if seen == stamp {
                return Ok(hash.to_string());
            }
        }
    }
    let hash = hash_file(source)?;
    // Best effort: without the memo the next launch hashes again.
    // Only under a root that exists: asking must not create one.
    if let Some(parent) = memo.parent().filter(|_| root.is_dir()) {
        let _ = fs::create_dir_all(parent);
        let staged = memo.with_extension(format!("{}.tmp", std::process::id()));
        if fs::write(&staged, format!("{stamp} {hash}")).is_ok()
            && fs::rename(&staged, &memo).is_err()
        {
            let _ = fs::remove_file(&staged);
        }
    }
    Ok(hash)
}

fn dir_name(version: &str, hash: &str) -> String {
    format!("v{version}-{}", &hash[..HASH_CHARS.min(hash.len())])
}

/// Verify the exact live image, without trusting a memo or selecting a sibling
/// build by release number. Pinned images may have many hard-linked aliases.
pub(crate) fn verified_image(home: &Path, image: &Path, version: &str) -> bool {
    use crate::platform::self_install as host;

    let root = root_of(home);
    if !image.starts_with(&root)
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
    {
        return false;
    }
    for path in image.ancestors().take_while(|p| p.starts_with(home)) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if meta.is_symlink() || host::is_reparse_point(&meta) || !host::user_controlled_dir(&meta) {
            return false;
        }
        // Windows has no execute bit. The exact image path below requires clud.exe.
        if path == image
            && (!meta.is_file()
                || (!crate::platform::host::WINDOWS
                    && !crate::platform::grind_scripts::is_executable(&meta)))
        {
            return false;
        }
    }
    let Ok(hash) = unmemoized_image_id(image) else {
        return false;
    };
    let expected = VersionDir {
        root: root.join(dir_name(version, &hash)),
    };
    expected.image() == image
}

/// The directory `source` belongs in. Creates nothing beyond the hash memo,
/// so `clud doctor` and a dry run can ask without installing.
pub fn locate(home: &Path, source: &Path) -> io::Result<VersionDir> {
    let root = root_of(home);
    let hash = image_hash(&root, source)?;
    Ok(VersionDir {
        root: root.join(dir_name(env!("CARGO_PKG_VERSION"), &hash)),
    })
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn write_last_used(dir: &Path, now: u64) -> io::Result<()> {
    let staged = dir.join(format!(".{LAST_USED}.{}.tmp", std::process::id()));
    fs::write(&staged, now.to_string())?;
    fs::rename(&staged, dir.join(LAST_USED))
}

fn read_last_used(dir: &Path) -> Option<u64> {
    fs::read_to_string(dir.join(LAST_USED))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

/// Hold a shared lock on `dir`'s lease for this process's life. The kernel
/// drops it when the process dies, however it dies, so unlike a recorded PID
/// it cannot go stale or be fooled by PID reuse. Rust opens files
/// close-on-exec, so a child does not inherit it.
fn hold_lease(dir: &Path) -> io::Result<()> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, File>>> = OnceLock::new();
    let mut held = HELD
        .get_or_init(Mutex::default)
        .lock_for(
            crate::sync::Deadline::after(std::time::Duration::from_secs(3)),
            std::time::Duration::from_secs(3),
        )
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?;
    if !held.contains_key(dir) {
        let file = open_lock_file(&dir.join(LEASE_FILE))?;
        FileExt::lock_shared_until(
            &file,
            crate::sync::Deadline::after(std::time::Duration::from_secs(2)),
        )?;
        held.insert(dir.to_path_buf(), file);
    }
    Ok(())
}

/// Recognize `source` when it is already a pinned `image/clud` under `root`
/// for `version`, so a daemon launched from its pinned image does not re-hash
/// or re-copy itself when registering its build directory.
fn already_pinned_dir(root: &Path, source: &Path, version: &str) -> Option<VersionDir> {
    let root_canon = fs::canonicalize(root).ok()?;
    let source_canon = fs::canonicalize(source).ok()?;
    let expected_exe = crate::shim_registry::file_name("clud");
    if source_canon.file_name().and_then(|n| n.to_str()) != Some(expected_exe.as_str()) {
        return None;
    }
    let image_dir = source_canon.parent()?;
    if image_dir.file_name().and_then(|n| n.to_str()) != Some("image") {
        return None;
    }
    let dir_root = image_dir.parent()?;
    if dir_root.parent()? != root_canon {
        return None;
    }
    let name = dir_root.file_name()?.to_str()?;
    let prefix = format!("v{version}-");
    let suffix = name.strip_prefix(&prefix)?;
    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    Some(VersionDir {
        root: root.join(name),
    })
}

/// Create (or reuse) `source`'s directory, pin its image, stamp the ledger,
/// take a lease and run the periodic GC. All of it under the root lock, so a
/// sweep can never remove a directory between its lookup and its lease.
pub fn place(home: &Path, source: &Path) -> io::Result<VersionDir> {
    let root = root_of(home);
    fs::create_dir_all(&root)?;
    let lock = open_lock_file(&root.join(LOCK_FILE))?;
    FileExt::lock_exclusive_until(
        &lock,
        crate::sync::Deadline::after(std::time::Duration::from_secs(15)),
    )?;
    let (dir, already_pinned) = match already_pinned_dir(&root, source, env!("CARGO_PKG_VERSION")) {
        Some(dir) => (dir, true),
        None => (locate(home, source)?, false),
    };
    if !already_pinned {
        fs::create_dir_all(dir.image().parent().unwrap_or(&dir.root))?;
        // Never a symlink: the image must survive the install being replaced.
        alias_link::install_alias_with(source, &dir.image(), &[Method::Hardlink, Method::Copy])?;
    }
    let now = now_seconds();
    write_last_used(&dir.root, now)?;
    hold_lease(&dir.root)?;
    let _ = sweep_if_due(&root, &dir.root, now);
    Ok(dir)
}

/// The executable to start a long-lived `clud` process from: this build's
/// pinned image, so a daemon and its workers never run from a path an upgrade
/// replaces (soldr's route placement, DD-204). Anything but `clud` itself, a
/// test harness for one, runs as it is.
pub fn pinned_executable(home: &Path, exe: &Path) -> io::Result<PathBuf> {
    if !exe
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("clud"))
    {
        return Ok(exe.to_path_buf());
    }
    Ok(place(home, exe)?.image())
}

/// The name this build registers under with the running-process broker: one
/// per build, so versions never overwrite each other's definition. Valid under
/// the frozen `[a-z0-9-]{1,64}` rule.
pub fn service_name(dir: &VersionDir) -> Option<String> {
    let name = dir.root.file_name()?.to_str()?;
    let name = format!("{SERVICE_PREFIX}{}", name.replace(['.', '+', '_'], "-"));
    let valid = name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    valid.then_some(name)
}

/// Install `names` in `alias_dir` as aliases of the pinned image. A failure
/// keeps an alias that already exists: on Windows a running one is locked.
pub fn install_aliases(
    dir: &VersionDir,
    alias_dir: &Path,
    names: &[String],
    order: &[Method],
) -> io::Result<()> {
    fs::create_dir_all(alias_dir)?;
    let image = dir.image();
    for name in names {
        let target = alias_dir.join(name);
        if let Err(error) = alias_link::install_alias_with(&image, &target, order) {
            if !target.is_file() {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// Locate the pinned `image/clud` executable for `version` under `versions_root`
/// (`~/.clud/state/versions`), preferring the most recently used build when
/// multiple hashes exist for the same release string.
pub fn find_image_for_version(versions_root: &Path, version: &str) -> Option<PathBuf> {
    let prefix = format!("v{version}-");
    let entries = fs::read_dir(versions_root).ok()?;
    let mut best: Option<(u64, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(&prefix) || !path.is_dir() {
            continue;
        }
        let image = VersionDir { root: path.clone() }.image();
        if !image.is_file() {
            continue;
        }
        let used = read_last_used(&path).unwrap_or(0);
        let replace = match &best {
            None => true,
            Some((best_used, best_name, _)) => (used, &name) > (*best_used, best_name),
        };
        if replace {
            best = Some((used, name, image));
        }
    }
    best.map(|(_, _, image)| image)
}

/// Every existing `<build>/<leaf>` under `home`, whichever build owns it. A
/// session's PATH can hold another build's aliases, and those must never be
/// mistaken for the real `gh` or `git`.
pub fn alias_dirs_named(home: &Path, leaf: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root_of(home)) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path().join(leaf))
        .filter(|dir| dir.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// Whether `dir` is a `<build>/<leaf>` directory under `home`.
pub fn is_alias_dir_named(home: &Path, dir: &Path, leaf: &str) -> bool {
    dir.file_name().is_some_and(|name| name == leaf)
        && dir
            .parent()
            .and_then(Path::parent)
            .is_some_and(|parent| parent == root_of(home))
}

/// What one GC pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcSummary {
    pub removed: usize,
    pub leased: usize,
    pub fresh: usize,
}

fn sweep_if_due(root: &Path, current: &Path, now: u64) -> io::Result<Option<GcSummary>> {
    let marker = root.join(GC_MARKER);
    let last = fs::read_to_string(&marker)
        .ok()
        .and_then(|body| body.trim().parse::<u64>().ok());
    if last.is_some_and(|last| now.saturating_sub(last) < GC_INTERVAL_SECONDS) {
        return Ok(None);
    }
    fs::write(&marker, now.to_string())?;
    sweep(root, current, now, STALE_SECONDS).map(Some)
}

/// Whether a process holds `dir`'s lease. An unreadable lease counts as held:
/// every doubt spares.
fn is_leased(dir: &Path) -> bool {
    let Ok(file) = open_lock_file(&dir.join(LEASE_FILE)) else {
        return true;
    };
    !matches!(FileExt::try_lock_exclusive(&file), Ok(true))
}

/// Remove every build other than `current` whose ledger is older than
/// `stale_seconds` and whose lease nobody holds. The caller holds the root
/// lock, and leases are only taken under it.
///
/// A directory is renamed before it is deleted, so a failed delete can never
/// leave a half-empty build that still looks usable. On Windows the rename
/// itself fails while one of its files runs, which spares it. A missing
/// ledger is written, not trusted to an mtime (soldr#1495).
fn sweep(root: &Path, current: &Path, now: u64, stale_seconds: u64) -> io::Result<GcSummary> {
    let mut summary = GcSummary::default();
    for entry in fs::read_dir(root)?.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(GC_PREFIX) {
            let _ = fs::remove_dir_all(&path);
            continue;
        }
        if !name.starts_with('v') || !path.is_dir() || path == current {
            continue;
        }
        let Some(used) = read_last_used(&path) else {
            let _ = write_last_used(&path, now);
            summary.fresh += 1;
            continue;
        };
        if now.saturating_sub(used) < stale_seconds {
            summary.fresh += 1;
            continue;
        }
        if is_leased(&path) {
            summary.leased += 1;
            continue;
        }
        let doomed = root.join(format!("{GC_PREFIX}{name}-{}", std::process::id()));
        if fs::rename(&path, &doomed).is_ok() {
            let _ = fs::remove_dir_all(&doomed);
            summary.removed += 1;
        }
    }
    Ok(summary)
}

#[cfg(test)]
#[path = "version_dir_tests.rs"]
mod tests;

#[cfg(test)]
mod fast_path_tests {
    use super::*;
    use kernal_api::platform::fs::TemporaryDirectory;

    fn build_fixture(dir: &Path, name: &str, body: &[u8]) -> PathBuf {
        let path = dir.join(name).join(crate::shim_registry::file_name("clud"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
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
        while !note.len().is_multiple_of(4) {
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
            0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe, 0xba, 0xbe, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ];
        let elf_bytes = minimal_elf_with_build_id(&build_id, b"initial body payload");
        let source = build_fixture(tmp.path(), "elf", &elf_bytes);
        crate::platform::self_install::make_executable(&source).unwrap();

        let dir = locate(&home, &source).unwrap();
        assert_eq!(
            dir.root.file_name().unwrap().to_string_lossy(),
            dir_name(version, "deadbeefcafebabe0123456789abcdef")
        );
        // Trailing payload changes do not change the ELF build-id directory, proving
        // locate() read PT_NOTE rather than hashing the full binary body.
        let updated_body = minimal_elf_with_build_id(&build_id, b"different trailing bytes");
        let source_same_id = build_fixture(tmp.path(), "elf2", &updated_body);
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
        let source = build_fixture(tmp.path(), "a", b"non-elf pinned body");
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
}
