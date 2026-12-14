//! Windows half of `crate::platform::sudo_cache`. The Unix session leader
//! (descriptor passing, sudo tickets) does not exist here: Windows elevates
//! through UAC and an elevated broker (`platform::sudo_broker`,
//! `secret_prompt::sudo_windows`). What the two share is implemented: the
//! per-user record directory, private files, the grant clock, the local
//! clock for the picker's helper line and the policy file's trust check.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::sync::Deadline;

pub const SUPPORTED: bool = false;

pub struct Stream(std::fs::File);

impl Stream {
    pub(crate) fn set_read_deadline(&mut self, _deadline: Deadline) {}

    pub(crate) fn set_write_deadline(&mut self, _deadline: Deadline) {}
}

impl io::Read for Stream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes)
    }
}

impl io::Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub type Listener = ();
pub type StdioFds = ();

fn unsupported<T>() -> io::Result<T> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the sudo session cache is Unix-only",
    ))
}

pub fn spawn_leader(_argv: &[String]) -> io::Result<()> {
    unsupported()
}

/// `%LOCALAPPDATA%\clud\sudo`: grant records for `--status`/`--forget`.
pub fn socket_dir() -> io::Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set"))?;
    let dir = base.join("clud").join("sudo");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn bind(_path: &Path) -> io::Result<Listener> {
    unsupported()
}

pub fn connect(_path: &Path, _deadline: Deadline) -> io::Result<Stream> {
    unsupported()
}

pub fn accept(_listener: &Listener, _timeout: Duration) -> io::Result<Option<Stream>> {
    unsupported()
}

pub fn same_user(_stream: &Stream) -> bool {
    false
}

pub fn send_stdio(_stream: &Stream) -> io::Result<()> {
    unsupported()
}

pub fn recv_stdio(_stream: &Stream) -> io::Result<StdioFds> {
    unsupported()
}

pub struct Redirected;

/// Mirrors the Unix guard, which restores stdio on drop.
impl Drop for Redirected {
    fn drop(&mut self) {}
}

pub fn redirect_stdio(_fds: &StdioFds) -> io::Result<Redirected> {
    unsupported()
}

/// The wall clock, which keeps counting while the machine sleeps, so a
/// grant whose deadline passed during suspend has ended on wake. (Windows'
/// monotonic counters either stop in sleep or are not specified to count
/// it; a wall-clock step only moves a deadline by the step.)
pub fn suspend_aware_now() -> Duration {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
}

/// Whether the policy file at `path` can only have been written by an
/// administrator: owned by Administrators, SYSTEM or TrustedInstaller, and
/// no ACE lets anyone else write it.
pub fn root_owned(path: &Path) -> bool {
    file_sddl(path).is_some_and(|sddl| admin_only_sddl(&sddl))
}

fn file_sddl(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    if !path.is_file() {
        return None;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the path is terminated; the descriptor is freed below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            info,
            None,
            None,
            None,
            None,
            &mut descriptor,
        )
    };
    if status.0 != 0 {
        return None;
    }
    let mut text = PWSTR::null();
    // SAFETY: a valid descriptor; `text` is freed below.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            info,
            &mut text,
            None,
        )
    };
    // SAFETY: both were LocalAlloc'd by the calls above.
    let sddl = converted
        .ok()
        .and_then(|()| unsafe { text.to_string() }.ok());
    unsafe {
        LocalFree(Some(HLOCAL(descriptor.0)));
        if !text.is_null() {
            LocalFree(Some(HLOCAL(text.0.cast())));
        }
    }
    sddl
}

const ADMIN_SIDS: &[&str] = &[
    "BA",
    "SY",
    "S-1-5-32-544",
    "S-1-5-18",
    // NT SERVICE\TrustedInstaller
    "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464",
];

/// The trust rule on an SDDL string, separate so it can be tested anywhere.
fn admin_only_sddl(sddl: &str) -> bool {
    // `O:<owner>` runs up to the next `X:` section letter; SIDs hold no `:`.
    let Some(rest) = sddl.strip_prefix("O:") else {
        return false;
    };
    let owner = match rest.find(':') {
        Some(colon) if colon >= 1 => &rest[..colon - 1],
        _ => rest,
    };
    if !ADMIN_SIDS.contains(&owner) {
        return false;
    }
    sddl.split('(').skip(1).all(|ace| {
        let fields: Vec<&str> = ace.trim_end_matches(')').split(';').collect();
        let [kind, flags, rights, _, _, trustee, ..] = fields.as_slice() else {
            return true;
        };
        *kind != "A"
            || flags.contains("IO")
            || ADMIN_SIDS.contains(trustee)
            || !grants_write(rights)
    })
}

fn grants_write(rights: &str) -> bool {
    if let Some(hex) = rights.strip_prefix("0x") {
        // write data, append, write EA, write attributes, delete, WRITE_DAC,
        // WRITE_OWNER, GENERIC_ALL, GENERIC_WRITE
        const WRITE: u32 =
            0x2 | 0x4 | 0x10 | 0x100 | 0x1_0000 | 0x4_0000 | 0x8_0000 | 0x1000_0000 | 0x4000_0000;
        return u32::from_str_radix(hex, 16).map_or(true, |mask| mask & WRITE != 0);
    }
    rights.as_bytes().chunks(2).any(|pair| {
        matches!(
            pair,
            b"FA" | b"FW" | b"GA" | b"GW" | b"WD" | b"WO" | b"SD" | b"WP" | b"DC" | b"CC"
        )
    })
}

/// The local calendar day number, hour and minute of `time`.
pub fn local_clock(time: std::time::SystemTime) -> Option<(i64, u8, u8)> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // 100 ns intervals between 1601-01-01 and 1970-01-01.
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    let ticks = EPOCH_DIFF + u64::try_from(since.as_nanos() / 100).ok()?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: valid in and out pointers.
    unsafe {
        FileTimeToSystemTime(&file, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    let (year, month, day) = (
        i64::from(local.wYear),
        i64::from(local.wMonth),
        i64::from(local.wDay),
    );
    // Days from civil (proleptic Gregorian): only needs to be comparable.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((
        era * 146_097 + doe,
        u8::try_from(local.wHour).ok()?,
        u8::try_from(local.wMinute).ok()?,
    ))
}

/// Write `bytes` to a new owner-only file, replacing any old one.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::fs_private::write_private_atomic(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_file_trust_needs_an_admin_owner_and_no_user_write() {
        assert!(admin_only_sddl(
            "O:BAD:PAI(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)"
        ));
        assert!(admin_only_sddl("O:SYD:(A;;FA;;;SY)(A;;FR;;;AU)"));
        assert!(admin_only_sddl(
            "O:S-1-5-32-544D:(A;;FA;;;BA)(A;OICIIO;GA;;;CO)"
        ));
        // Owned by a user.
        assert!(!admin_only_sddl("O:S-1-5-21-1-2-3-1001D:(A;;FA;;;BA)"));
        // Users may write it.
        assert!(!admin_only_sddl("O:BAD:(A;;FA;;;BA)(A;;FW;;;BU)"));
        assert!(!admin_only_sddl("O:BAD:(A;;FA;;;BA)(A;;0x120116;;;AU)"));
        assert!(!admin_only_sddl(
            "O:BAD:(A;;FA;;;BA)(A;;FA;;;S-1-5-21-1-2-3-1001)"
        ));
        assert!(!admin_only_sddl("D:(A;;FA;;;BA)"));
    }

    #[test]
    fn local_clock_names_a_day_hour_and_minute() {
        let now = std::time::SystemTime::now();
        let (day, hour, minute) = local_clock(now).unwrap();
        let (later, _, _) = local_clock(now + Duration::from_secs(2 * 86_400)).unwrap();
        assert_eq!(later - day, 2);
        assert!(hour < 24 && minute < 60);
    }
}
