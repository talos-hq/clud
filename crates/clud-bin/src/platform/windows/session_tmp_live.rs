//! Protected desktop-service recognition is unavailable on this host.

#[derive(Debug, Clone, Default)]
pub struct ScanContext;

impl ScanContext {
    pub fn capture() -> Self {
        Self
    }

    pub fn ptrace_scope_restricted(&self) -> bool {
        false
    }

    pub fn is_own_ancestor(&self, _pid: u32) -> bool {
        false
    }

    pub fn is_foreign_namespace(&self, _pid: u32) -> bool {
        false
    }
}

pub fn verified_desktop_service(_pid: u32) -> bool {
    false
}

pub fn task_has_exited(_pid: u32) -> bool {
    false
}
