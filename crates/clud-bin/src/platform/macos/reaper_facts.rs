//! macOS producer for `crate::reaper_facts::collect_host_facts`.

use super::super::unix::reaper_facts::{fill_session_leaders, mark_posix_unavailable};
use crate::reaper_facts::{FactsSnapshot, Signal};

pub fn mark_unavailable(snapshot: &mut FactsSnapshot) {
    mark_posix_unavailable(snapshot);
    // `/proc` is the only interface here that answers these without
    // linking a platform-specific process-inspection library. On
    // macOS the honest answer is "cannot evaluate".
    snapshot.unavailable.insert(Signal::TokenOwner);
    snapshot.unavailable.insert(Signal::ListeningEndpoint);
}

pub fn fill(candidates: &[u32], snapshot: &mut FactsSnapshot) {
    mark_unavailable(snapshot);
    fill_session_leaders(candidates, snapshot);
}
