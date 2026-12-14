//! Unix half of the `clud sudo` session cache (#3108): the private socket,
//! same-user peer check and stdio handoff. Policy lives in
//! `secret_prompt::sudo_cache`; this file only names host APIs.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;

use super::local_socket::{normalize_timeout, LocalSocket};
use crate::sync::Deadline;
use std::path::{Path, PathBuf};
use std::process::Command; // running-process: command-builder
use std::time::Duration;

/// Whether this host can run the cache at all.
pub const SUPPORTED: bool = true;

pub type Stream = LocalSocket;
const REQUEST_BUDGET: Duration = Duration::from_secs(2);
pub type Listener = UnixListener;
pub type StdioFds = [OwnedFd; 3];

/// Start the leader detached (own session, no inherited descriptors, the
/// reaper's daemon marker) so it outlives the `clud sudo` that started it.
pub fn spawn_leader(argv: &[String]) -> io::Result<()> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| io::Error::other("empty leader argv"))?;
    let mut command = Command::new(program); // running-process: command-builder
    command.args(args);
    command.env_remove(running_process::ORIGINATOR_ENV_VAR);
    running_process::spawn_daemon_breaking_away_with_env_policy(
        &mut command,
        running_process::EnvironmentPolicy::Inherit,
    )
    .map(|_daemon| ())
}

/// The per-user directory holding cache sockets, created `0700`.
pub fn socket_dir() -> io::Result<PathBuf> {
    let base = match std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
    {
        Some(dir) => dir,
        None => crate::home::user_home()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))?
            .join(".clud")
            .join("run"),
    };
    let dir = base.join("clud-sudo");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let meta = std::fs::symlink_metadata(&dir)?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !meta.is_dir() || std::os::unix::fs::MetadataExt::uid(&meta) != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "sudo cache directory is not a directory owned by this user",
        ));
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Bind the leader's socket, replacing a stale one.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if path.exists() {
        match connect(path, Deadline::after(REQUEST_BUDGET)) {
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                std::fs::remove_file(path)?;
            }
            Ok(_) | Err(_) => {}
        }
    }
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub fn connect(path: &Path, deadline: Deadline) -> io::Result<Stream> {
    LocalSocket::connect(path, deadline)
}

/// Wait up to `timeout` for a connection. `Ok(None)` on timeout.
pub fn accept(listener: &UnixListener, timeout: Duration) -> io::Result<Option<Stream>> {
    let mut poll = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: one valid pollfd for the duration of the call.
    let ready = unsafe { libc::poll(&mut poll, 1, millis) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok(None)
        } else {
            Err(error)
        };
    }
    if ready == 0 {
        return Ok(None);
    }
    match listener.accept() {
        Ok((stream, _)) => {
            stream.set_nonblocking(false)?;
            Ok(Some(LocalSocket::new(
                stream,
                Deadline::after(REQUEST_BUDGET),
            )))
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

/// True when the peer runs as this process's user.
pub fn same_user(stream: &Stream) -> bool {
    peer_uid(stream).is_ok_and(|uid| {
        // SAFETY: getuid has no preconditions.
        uid == unsafe { libc::getuid() }
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(stream: &Stream) -> io::Result<libc::uid_t> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>())
        .map_err(|_| io::Error::other("ucred size"))?;
    // SAFETY: cred and len are valid for writes of the sizes passed.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::addr_of_mut!(cred).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        Ok(cred.uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peer_uid(stream: &Stream) -> io::Result<libc::uid_t> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: uid and gid are valid out-pointers.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0 {
        Ok(uid)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Send this process's stdin, stdout and stderr with one marker byte.
pub fn send_stdio(stream: &Stream) -> io::Result<()> {
    send_fds(stream, &[0, 1, 2])
}

fn send_fds(stream: &Stream, fds: &[RawFd; 3]) -> io::Result<()> {
    let payload = *b"F";
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let data_len = std::mem::size_of_val(fds);
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(u32::try_from(data_len).unwrap_or(0)) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: zeroed msghdr is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // SAFETY: control is sized by CMSG_SPACE, so the first header and its
    // data fit; the fds are copied in by value.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&msg);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(u32::try_from(data_len).unwrap_or(0)) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(header).cast(), fds.len());
    }
    stream.prepare_write()?;
    // SAFETY: msg points at live buffers for the duration of the call.
    if unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) } < 0 {
        return Err(normalize_timeout(io::Error::last_os_error()));
    }
    Ok(())
}

/// Receive the three descriptors [`send_stdio`] sent.
pub fn recv_stdio(stream: &Stream) -> io::Result<StdioFds> {
    let mut payload = [0u8; 1];
    let mut iov = libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: payload.len(),
    };
    let data_len = std::mem::size_of::<[RawFd; 3]>();
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE(u32::try_from(data_len).unwrap_or(0)) } as usize;
    let mut control = vec![0u8; space];
    // SAFETY: zeroed msghdr is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    stream.prepare_read()?;
    // SAFETY: msg points at live buffers for the duration of the call.
    let read = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, 0) };
    if read < 0 {
        return Err(normalize_timeout(io::Error::last_os_error()));
    }
    if read != 1 || payload[0] != b'F' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no stdio handoff",
        ));
    }
    // SAFETY: the kernel filled `control`; CMSG_FIRSTHDR checks the length.
    let header = unsafe { libc::CMSG_FIRSTHDR(&msg) };
    if header.is_null() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "no descriptors"));
    }
    // SAFETY: header is non-null and inside `control`.
    let (level, kind, len) = unsafe {
        (
            (*header).cmsg_level,
            (*header).cmsg_type,
            (*header).cmsg_len as usize,
        )
    };
    // SAFETY: CMSG_LEN is a pure size computation.
    let expected = unsafe { libc::CMSG_LEN(u32::try_from(data_len).unwrap_or(0)) } as usize;
    if level != libc::SOL_SOCKET || kind != libc::SCM_RIGHTS || len != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected control message",
        ));
    }
    let mut fds: [RawFd; 3] = [-1; 3];
    // SAFETY: the header carries exactly three descriptors (checked above).
    unsafe {
        std::ptr::copy_nonoverlapping(libc::CMSG_DATA(header).cast::<RawFd>(), fds.as_mut_ptr(), 3);
    }
    // SAFETY: SCM_RIGHTS installed these descriptors in this process; each is
    // owned exactly once from here.
    Ok(fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }))
}

/// This process's stdio, saved while a request's descriptors stand in.
pub struct Redirected {
    saved: [OwnedFd; 3],
}

/// Point fds 0, 1 and 2 at `fds` until the guard is restored.
pub fn redirect_stdio(fds: &StdioFds) -> io::Result<Redirected> {
    let mut saved = Vec::with_capacity(3);
    for target in 0..3 {
        // SAFETY: dup of a standard descriptor; the result is owned below.
        let copy = unsafe { libc::dup(target) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `copy` is a fresh descriptor this process owns.
        saved.push(unsafe { OwnedFd::from_raw_fd(copy) });
    }
    let saved: [OwnedFd; 3] = saved
        .try_into()
        .map_err(|_| io::Error::other("stdio save"))?;
    for (target, fd) in fds.iter().enumerate() {
        let target = RawFd::try_from(target).unwrap_or(0);
        // SAFETY: both descriptors are open; dup2 replaces `target` atomically.
        if unsafe { libc::dup2(fd.as_raw_fd(), target) } < 0 {
            let error = io::Error::last_os_error();
            restore(&saved);
            return Err(error);
        }
    }
    Ok(Redirected { saved })
}

impl Drop for Redirected {
    fn drop(&mut self) {
        restore(&self.saved);
    }
}

fn restore(saved: &[OwnedFd; 3]) {
    for (target, fd) in saved.iter().enumerate() {
        let target = RawFd::try_from(target).unwrap_or(0);
        // SAFETY: both descriptors are open.
        unsafe { libc::dup2(fd.as_raw_fd(), target) };
    }
}

/// Now on a clock that keeps counting through suspend (`CLOCK_BOOTTIME` on
/// Linux; on macOS `CLOCK_MONOTONIC` already includes sleep), so a laptop
/// that sleeps through a grant's deadline wakes with the grant gone.
pub fn suspend_aware_now() -> Duration {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid out-pointer for the call.
    if unsafe { libc::clock_gettime(CLOCK, &mut now) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(
        u64::try_from(now.tv_sec).unwrap_or(0),
        u32::try_from(now.tv_nsec).unwrap_or(0),
    )
}

/// Whether `path` is owned by root and writable by root only, so the
/// agent's own user cannot have written it.
pub fn root_owned(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.uid() == 0 && meta.mode() & 0o022 == 0)
}

/// The local calendar day number, hour and minute of `time`.
pub fn local_clock(time: std::time::SystemTime) -> Option<(i64, u8, u8)> {
    let secs = time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let stamp = libc::time_t::try_from(secs).ok()?;
    // SAFETY: an all-zero tm is a valid out-value for localtime_r.
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the duration of the call.
    if unsafe { libc::localtime_r(&stamp, &mut local) }.is_null() {
        return None;
    }
    // A day count that only needs to be comparable: days before the local
    // year (proleptic Gregorian) plus the day of the year.
    let year = i64::from(local.tm_year) + 1899;
    let day = 365 * year + year / 4 - year / 100 + year / 400 + i64::from(local.tm_yday);
    Some((
        day,
        u8::try_from(local.tm_hour).ok()?,
        u8::try_from(local.tm_min).ok()?,
    ))
}

/// Write `bytes` to a new owner-only (`0600`) file, replacing any old one.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    io::Write::write_all(&mut file, bytes)
}
