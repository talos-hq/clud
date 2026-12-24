//! Linux half of `crate::crash_report`: label the signal number a
//! `kernal_api::crash` spool record carries.

use crate::crash_report::{hex_addr, signal_name, NativeCrashMeta};

pub(crate) fn decode_fault(code: i64, addr: u64) -> NativeCrashMeta {
    let signo = i32::try_from(code).unwrap_or(0);
    NativeCrashMeta {
        signal_or_exception: Some(signal_name(signo).to_string()),
        signal_number: Some(signo),
        exception_code: None,
        faulting_address: hex_addr(addr as usize),
    }
}

/// The fault code and label this platform's record carries for a segfault,
/// for host-neutral tests of the record -> report conversion.
#[cfg(test)]
pub(crate) const SEGV_FAULT: (i64, &str) = (11, "SIGSEGV");
