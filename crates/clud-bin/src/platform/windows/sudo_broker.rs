//! Windows host half of `clud sudo` (#3121 section 6.2): the token checks,
//! UAC through `ShellExecuteExW("runas")`, the elevated broker's named pipe
//! and the peer checks on both ends of it. Policy and the conversation live
//! in `secret_prompt::sudo_windows`; this file only names host APIs.

use std::ffi::{c_void, OsStr};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::Command; // running-process: command-builder
use std::sync::mpsc;
use std::time::Duration;

use windows::core::{HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_CANCELLED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenElevationType, TokenElevationTypeDefault, TokenUser,
    PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::EventLog::{
    DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_INFORMATION_TYPE,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// Whether this host elevates through a broker at all.
pub const SUPPORTED: bool = true;

/// What a client may do on the broker's pipe: read, write, query and wait.
/// Deliberately not `FILE_APPEND_DATA` (= `FILE_CREATE_PIPE_INSTANCE`), so a
/// same-user process cannot add a rogue instance of the broker's pipe.
const CLIENT_RIGHTS: u32 = 0x0000_0001 // FILE_READ_DATA
    | 0x0000_0002 // FILE_WRITE_DATA
    | 0x0000_0080 // FILE_READ_ATTRIBUTES
    | 0x0000_0100 // FILE_WRITE_ATTRIBUTES
    | 0x0002_0000 // READ_CONTROL
    | 0x0010_0000; // SYNCHRONIZE

/// What the client opens the pipe with (a subset of `CLIENT_RIGHTS`).
const CLIENT_OPEN: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0080 | 0x0010_0000;

const BUFFER: u32 = 64 * 1024;

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: this wrapper owns the handle.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

fn token() -> Option<Owned> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle needs no closing; `token` is a valid out-pointer.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    Some(Owned(token))
}

fn token_value<T: Default>(class: windows::Win32::Security::TOKEN_INFORMATION_CLASS) -> Option<T> {
    let token = token()?;
    let mut value = T::default();
    let mut len = 0u32;
    // SAFETY: the buffer is a `T` of the size passed.
    unsafe {
        GetTokenInformation(
            token.0,
            class,
            Some(std::ptr::addr_of_mut!(value).cast::<c_void>()),
            u32::try_from(std::mem::size_of::<T>()).ok()?,
            &mut len,
        )
    }
    .ok()?;
    Some(value)
}

/// This process already holds an elevated token (or UAC is off for an
/// administrator): commands run directly and nothing is shown.
pub fn is_elevated() -> bool {
    token_value::<TOKEN_ELEVATION>(TokenElevation).is_some_and(|value| value.TokenIsElevated != 0)
}

/// UAC will ask for a *different* (administrator) account's credentials:
/// a standard user, whose token has no linked elevated token.
pub fn elevates_as_other_account() -> bool {
    !is_elevated()
        && token_value::<TOKEN_ELEVATION_TYPE>(TokenElevationType)
            .is_some_and(|kind| kind == TokenElevationTypeDefault)
}

/// This process's user SID as a string (`S-1-5-21-...`).
pub fn user_sid() -> io::Result<String> {
    let token = token().ok_or_else(io::Error::last_os_error)?;
    let mut len = 0u32;
    // SAFETY: a size query with no buffer.
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut len) };
    let mut buffer = vec![0u64; (len as usize).div_ceil(8).max(1)];
    // SAFETY: the buffer is at least `len` bytes and 8-byte aligned.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            len,
            &mut len,
        )
    }
    .map_err(io::Error::other)?;
    // SAFETY: GetTokenInformation filled a TOKEN_USER at the buffer's start.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut text = PWSTR::null();
    // SAFETY: the SID points into `buffer`, which is alive; `text` is freed below.
    unsafe { ConvertSidToStringSidW(user.User.Sid, &mut text) }.map_err(io::Error::other)?;
    // SAFETY: ConvertSidToStringSidW returned a terminated string.
    let sid = unsafe { text.to_string() }.map_err(io::Error::other);
    // SAFETY: the string was allocated with LocalAlloc.
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    sid
}

/// How starting the elevated helper went.
#[derive(Debug, PartialEq, Eq)]
pub enum Elevation {
    Started,
    /// The user answered No at the UAC prompt.
    Declined,
    /// Windows refused (policy, missing file, ...).
    Refused(String),
}

/// Start `exe args...` elevated through UAC (`runas`), or plainly when
/// `elevate` is false (tests). Returns once the UAC prompt was answered.
pub fn start(exe: &Path, args: &[String], elevate: bool) -> Elevation {
    if !elevate {
        return start_detached(exe, args);
    }
    let file = wide(exe.as_os_str());
    let params = wide(OsStr::new(&join_command_line(args)));
    let verb = wide(OsStr::new(if elevate { "runas" } else { "open" }));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>()).unwrap_or(0),
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: every string outlives the call and `info` is fully initialized.
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => {
            drop(Owned(info.hProcess));
            Elevation::Started
        }
        Err(error) if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Elevation::Declined,
        Err(error) => Elevation::Refused(error.message()),
    }
}

/// The unelevated start, detached the way the Unix leader is.
///
/// A `runas` broker is created by the AppInfo service, outside any Job
/// Object of its caller. A plain `ShellExecuteExW("open")` child inherits
/// the caller's job instead, so under a kill-on-close job (running-process,
/// which the test suite launches every clud through) the broker died with
/// the first `clud sudo` and a "1 hour" grant never served a second command.
/// Breakaway keeps the unelevated broker's lifetime the same as the elevated one's.
fn start_detached(exe: &Path, args: &[String]) -> Elevation {
    let mut command = Command::new(exe); // running-process: command-builder
    command.args(args);
    // As on Unix: the session pid travels in the spec, not in the tag.
    command.env_remove(running_process::ORIGINATOR_ENV_VAR);
    match running_process::spawn_daemon_breaking_away_with_env_policy(
        &mut command,
        running_process::EnvironmentPolicy::Inherit,
    ) {
        Ok(_daemon) => Elevation::Started,
        Err(error) => Elevation::Refused(error.to_string()),
    }
}

/// Quote `args` for `CommandLineToArgvW` / the CRT.
pub fn join_command_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from('"');
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                out.push('"');
                slashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', slashes));
                out.push(c);
                slashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

pub use super::super::WindowsPipeName;

/// Wide-encoded `\\.\pipe\<name>` from a validated [`WindowsPipeName`].
fn pipe_path(name: &WindowsPipeName) -> Vec<u16> {
    wide(OsStr::new(&name.pipe_path()))
}

fn valid_sid(sid: &str) -> bool {
    sid.starts_with("S-1-")
        && sid
            .chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == 'S')
}

struct Descriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is a LocalAlloc'd, self-relative block that is only
// read after creation, by whichever single thread owns this value.
unsafe impl Send for Descriptor {}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(Some(HLOCAL(self.0 .0))) };
    }
}

/// The pipe's DACL: SYSTEM and Administrators (the elevated broker, whoever
/// signed in at UAC) own it; the calling user may only read and write. A
/// broker that is not elevated (tests only) also needs its own SID to add
/// instances.
fn pipe_descriptor(client_sid: &str) -> io::Result<Descriptor> {
    if !valid_sid(client_sid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bad client SID",
        ));
    }
    let mut sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x{CLIENT_RIGHTS:x};;;{client_sid})");
    if !is_elevated() {
        let own = user_sid()?;
        sddl.push_str(&format!("(A;;GA;;;{own})"));
    }
    let text = wide(OsStr::new(&sddl));
    let mut raw = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `text` is terminated and `raw` is a valid out-pointer.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(text.as_ptr()),
            SDDL_REVISION_1,
            &mut raw,
            None,
        )
    }
    .map_err(io::Error::other)?;
    Ok(Descriptor(raw))
}

fn create_instance(name: &[u16], descriptor: &Descriptor, first: bool) -> io::Result<File> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: descriptor.0 .0,
        bInheritHandle: false.into(),
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        // Fail rather than join a pipe someone else created first.
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `name` is terminated; `attributes` and its descriptor outlive the call.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            BUFFER,
            BUFFER,
            0,
            Some(&attributes),
        )
    };
    if handle.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh pipe handle this function owns.
    Ok(unsafe { File::from_raw_handle(handle.0 as RawHandle) })
}

/// The broker's listening side: a thread keeps one instance waiting.
pub struct Listener {
    incoming: mpsc::Receiver<File>,
}

/// Create the broker's pipe, admitting `client_sid` for read and write.
pub fn listen(name: &str, client_sid: &str) -> io::Result<Listener> {
    let pipe = WindowsPipeName::parse(name)?;
    let path = pipe_path(&pipe);
    let descriptor = pipe_descriptor(client_sid)?;
    let first = create_instance(&path, &descriptor, true)?;
    let (tx, incoming) = mpsc::channel();
    std::thread::spawn(move || {
        let mut pending = first;
        loop {
            let handle = HANDLE(pending.as_raw_handle());
            // SAFETY: a valid, not yet connected pipe instance.
            let connected = match unsafe { ConnectNamedPipe(handle, None) } {
                Ok(()) => true,
                Err(error) => error.code() == HRESULT::from_win32(ERROR_PIPE_CONNECTED.0),
            };
            let Ok(next) = create_instance(&path, &descriptor, false) else {
                return;
            };
            if connected && tx.send(pending).is_err() {
                return;
            }
            pending = next;
        }
    });
    Ok(Listener { incoming })
}

/// The next client, or `None` after `timeout`.
pub fn accept(listener: &Listener, timeout: Duration) -> io::Result<Option<File>> {
    match listener.incoming.recv_timeout(timeout) {
        Ok(stream) => Ok(Some(stream)),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
    }
}

/// Open the broker's pipe as a client, without letting it impersonate us.
pub fn connect(name: &str) -> io::Result<File> {
    let pipe = WindowsPipeName::parse(name)?;
    let path = pipe.pipe_path();
    for _ in 0..20 {
        let opened = std::fs::OpenOptions::new()
            .access_mode(CLIENT_OPEN)
            // SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS
            .security_qos_flags(0)
            .open(&path);
        match opened {
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            other => return other,
        }
    }
    Err(io::ErrorKind::WouldBlock.into())
}

/// The process on the other end of a broker-side pipe.
pub fn client_pid(stream: &File) -> Option<u32> {
    let mut pid = 0u32;
    // SAFETY: a connected server-side pipe handle and a valid out-pointer.
    unsafe { GetNamedPipeClientProcessId(HANDLE(stream.as_raw_handle()), &mut pid) }.ok()?;
    Some(pid)
}

/// The process serving a client-side pipe.
pub fn server_pid(stream: &File) -> Option<u32> {
    let mut pid = 0u32;
    // SAFETY: a connected client-side pipe handle and a valid out-pointer.
    unsafe { GetNamedPipeServerProcessId(HANDLE(stream.as_raw_handle()), &mut pid) }.ok()?;
    Some(pid)
}

/// The full image path of `pid`.
pub fn process_image(pid: u32) -> Option<PathBuf> {
    // SAFETY: plain call; the handle is owned below.
    let process =
        Owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut buffer = vec![0u16; 32_768];
    let mut len = u32::try_from(buffer.len()).ok()?;
    // SAFETY: the buffer holds `len` UTF-16 units.
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()?;
    buffer.truncate(len as usize);
    Some(PathBuf::from(String::from_utf16_lossy(&buffer)))
}

/// Whether `ancestor` is `pid` or one of its ancestors (PID reuse makes this
/// a cost to abuse, not a boundary; spec 6.3).
pub fn is_descendant(pid: u32, ancestor: u32) -> bool {
    // SAFETY: plain call; the handle is owned below.
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return false;
    };
    let snapshot = Owned(snapshot);
    let mut parents = std::collections::HashMap::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `entry` has its size set; the snapshot is valid.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) }.is_ok();
    while more {
        parents.insert(entry.th32ProcessID, entry.th32ParentProcessID);
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) }.is_ok();
    }
    let mut current = pid;
    for _ in 0..64 {
        if current == ancestor {
            return true;
        }
        match parents.get(&current) {
            Some(&parent) if parent != 0 && parent != current => current = parent,
            _ => return false,
        }
    }
    false
}

/// Record one privileged command in the Application event log (spec 6.3).
pub fn log_event(message: &str) {
    let source = wide(OsStr::new("clud"));
    // SAFETY: the name is terminated.
    let Ok(log) = (unsafe { RegisterEventSourceW(PCWSTR::null(), PCWSTR(source.as_ptr())) }) else {
        return;
    };
    let text = wide(OsStr::new(message));
    let strings = [PCWSTR(text.as_ptr())];
    // SAFETY: one terminated string; the source handle is valid.
    unsafe {
        let _ = ReportEventW(
            log,
            EVENTLOG_INFORMATION_TYPE,
            0,
            1000,
            None,
            0,
            Some(&strings),
            None,
        );
        let _ = DeregisterEventSource(log);
    }
}
